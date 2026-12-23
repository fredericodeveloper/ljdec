//! LuaJIT bytecode reader.
//!
//! Reads a LuaJIT bytecode file into an in-memory representation: a header, a
//! flat list of prototypes (each owning its instructions, upvalues, constants,
//! number constants and debug info), with a link from a child prototype to its
//! parent prototype.

use crate::progress::Progress;
use crate::util::byte_to_string;

pub const BC_VERSION_1: u8 = 1;
pub const BC_VERSION_2: u8 = 2;
const BC_HEADER: [u8; 3] = [0x1B, b'L', b'J'];
const BC_F_BE: u8 = 0x01;
const BC_F_STRIP: u8 = 0x02;
const BC_F_FFI: u8 = 0x04;
pub const BC_F_FR2: u8 = 0x08;
const BC_PROTO_CHILD: u8 = 0x01;
pub const BC_PROTO_VARARG: u8 = 0x02;
const BC_PROTO_FFI: u8 = 0x04;
pub const BC_UV_LOCAL: u16 = 0x8000;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
#[repr(u8)]
#[allow(non_camel_case_types)] // mirrors the LuaJIT VM constant-tag names
pub enum BC_KTAB {
    #[default]
    Nil,
    False,
    True,
    Int,
    Num,
    Str,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
#[repr(u8)]
#[allow(non_camel_case_types)]
pub enum BC_KGC {
    #[default]
    Child,
    Tab,
    I64,
    U64,
    Complex,
    Str,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
#[repr(u8)]
#[allow(non_camel_case_types)]
pub enum BC_KNUM {
    #[default]
    Int,
    Num,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
#[repr(u8)]
#[allow(non_camel_case_types)]
pub enum BC_VAR {
    #[default]
    End,
    ForIdx,
    ForStop,
    ForStep,
    ForGen,
    ForState,
    ForCtl,
    Str,
}

#[derive(Debug, Clone, Default)]
pub struct TableConstant {
    pub ty: BC_KTAB,
    /// Valid when `ty == BC_KTAB::Int`.
    pub integer: u32,
    /// Raw double bits. Valid when `ty == BC_KTAB::Num`.
    pub number: u64,
    pub string: String,
}

#[derive(Debug, Clone, Default)]
pub struct TableNode {
    pub key: TableConstant,
    pub value: TableConstant,
}

#[derive(Debug, Clone, Default)]
pub struct Constant {
    pub ty: BC_KGC,
    /// Index of the child prototype in `Bytecode::prototypes`.
    pub child: Option<usize>,
    pub array: Vec<TableConstant>,
    pub table: Vec<TableNode>,
    pub cdata: u64,
    pub string: String,
}

#[derive(Debug, Clone, Default)]
pub struct NumberConstant {
    pub ty: BC_KNUM,
    /// Valid when `ty == BC_KNUM::Int`.
    pub integer: u32,
    /// Raw double bits. Valid when `ty == BC_KNUM::Num`.
    pub number: u64,
}

#[derive(Debug, Clone, Default)]
pub struct VariableInfo {
    pub ty: BC_VAR,
    pub name: String,
    pub is_parameter: bool,
    pub scope_begin: u32,
    pub scope_end: u32,
}

#[derive(Debug, Clone)]
pub struct Prototype {
    pub header: PrototypeHeader,
    pub instructions: Vec<Instruction>,
    pub upvalues: Vec<u16>,
    pub constants: Vec<Constant>,
    pub number_constants: Vec<NumberConstant>,
    pub line_map: Vec<u32>,
    pub upvalue_names: Vec<String>,
    pub variable_infos: Vec<VariableInfo>,
    /// Number of bytes this prototype consumed from the file buffer.
    pub prototype_size: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PrototypeHeader {
    pub flags: u8,
    pub parameters: u8,
    pub framesize: u8,
    pub has_debug_info: bool,
    pub first_line: u32,
    pub line_count: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Instruction {
    pub ty: BC_OP,
    pub a: u8,
    pub b: u8,
    pub c: u8,
    pub d: u16,
}

#[derive(Debug, Clone, Default)]
pub struct BytecodeHeader {
    pub version: u8,
    pub flags: u8,
    pub chunkname: String,
}

/// A fully parsed LuaJIT bytecode file.
pub struct Bytecode {
    pub file_path: String,
    pub header: BytecodeHeader,
    /// Index of the main prototype, or `None` if none could be linked.
    pub main: Option<usize>,
    pub prototypes_total_size: u64,
    pub prototypes: Vec<Prototype>,
}

const MIN_FILE_SIZE: u64 = 18;

/// Maps raw bytes to a `String` with one char per byte (Latin-1 range).
///
/// The C++ original stores bytecode strings as raw `std::string` bytes.
/// This mapping preserves every byte losslessly so the Lua writer can
/// re-emit the exact original byte sequence (including invalid UTF-8).
fn bytes_to_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

/// Parses LuaJIT bytecode from an in-memory buffer.
///
/// The executable front-end is responsible for reading the file; `file_path`
/// is only used for error messages and is stored on the [`Bytecode`].
///
/// `progress` is used to report overall parsing progress (0 → total).
pub fn parse(
    data: &[u8],
    file_path: &str,
    progress: &mut dyn Progress,
) -> Result<Bytecode, crate::error::Error> {
    crate::assert!(
        (data.len() as u64) >= MIN_FILE_SIZE,
        "File is too small or empty",
        file_path,
        ("parse", file!(), line!())
    );

    let buf = data;

    progress.start();

    let mut bytecode = Bytecode {
        file_path: file_path.to_string(),
        header: BytecodeHeader::default(),
        main: None,
        prototypes_total_size: 0,
        prototypes: Vec::new(),
    };

    let mut cursor = ReaderCursor::new(0, &buf, file_path);

    // --- read header (5 bytes: magic, version, flags) ---
    let hdr = cursor.read_bytes(5);
    crate::assert!(
        hdr[0] == BC_HEADER[0] && hdr[1] == BC_HEADER[1] && hdr[2] == BC_HEADER[2],
        format!("Invalid header:\nExpected bytes {} {} {}, got {} {} {}\n\nFile does not contain valid LuaJIT bytecode", byte_to_string(BC_HEADER[0]), byte_to_string(BC_HEADER[1]), byte_to_string(BC_HEADER[2]), byte_to_string(hdr[0]), byte_to_string(hdr[1]), byte_to_string(hdr[2])),
        file_path,
        ("read", file!(), line!())
    );

    bytecode.header.version = hdr[3];
    crate::assert!(
        bytecode.header.version == BC_VERSION_1 || bytecode.header.version == BC_VERSION_2,
        format!("Invalid bytecode version ({})", byte_to_string(hdr[3])),
        file_path,
        ("read", file!(), line!())
    );
    bytecode.header.flags = hdr[4];
    // C++: assert(!(header.flags & ~(BC_F_BE | BC_F_STRIP | BC_F_FFI | FR2)))
    // (FR2 is only a known flag on bytecode version 2.)
    let known_flags = BC_F_BE
        | BC_F_STRIP
        | BC_F_FFI
        | if bytecode.header.version == BC_VERSION_2 {
            BC_F_FR2
        } else {
            0
        };
    crate::assert!(
        (bytecode.header.flags & !known_flags) == 0,
        format!("Invalid flags ({})", byte_to_string(hdr[4])),
        file_path,
        ("read", file!(), line!())
    );
    // C++: assert(!(header.flags & BC_F_BE))
    crate::assert!(
        bytecode.header.flags & BC_F_BE == 0,
        "Big endian support not implemented",
        file_path,
        ("read", file!(), line!())
    );

    if bytecode.header.flags & BC_F_STRIP == 0 {
        let len = cursor.read_uleb128() as usize;
        bytecode.header.chunkname = bytes_to_string(&cursor.read_bytes(len));
    }

    bytecode.prototypes_total_size = (buf.len() as u64) - (cursor.pos() as u64);

    // --- read prototypes ---
    // Child prototypes are always read before their parent, so we track the
    // stack of "unlinked" prototypes (read but not yet attached to a parent).
    let mut unlinked: Vec<usize> = Vec::new();
    let mut prototypes: Vec<Prototype> = Vec::new();

    loop {
        let byte_count = cursor.read_uleb128();
        if byte_count == 0 {
            break;
        }

        let (proto, new_pos) = cursor.read_prototype(
            bytecode.header.version,
            bytecode.header.flags,
            &mut unlinked,
            file_path,
        );
        prototypes.push(proto);
        unlinked.push(prototypes.len() - 1);

        let done = (bytecode.prototypes_total_size) - (buf.len() as u64 - new_pos as u64) - 1;
        progress.update(done as f64, bytecode.prototypes_total_size as f64);
    }

    crate::assert!(
        unlinked.len() == 1,
        "Failed to link main prototype",
        file_path,
        ("read", file!(), line!())
    );
    let main_idx = unlinked.pop().unwrap();
    let main = &prototypes[main_idx];
    crate::assert!(
        (main.header.flags & BC_PROTO_VARARG) != 0
            && main.header.parameters == 0
            && main.upvalues.is_empty(),
        "Main prototype has invalid header",
        file_path,
        ("read", file!(), line!())
    );

    progress.end();

    Ok(Bytecode {
        file_path: file_path.to_string(),
        header: bytecode.header,
        main: Some(main_idx),
        prototypes_total_size: bytecode.prototypes_total_size,
        prototypes,
    })
}

/// A byte cursor over an immutable buffer, mirroring the sequential reads of
/// the C++ original (`get_next_byte`, `get_uleb128`, `get_string`, ...).
struct ReaderCursor<'a> {
    buf: &'a [u8],
    pos: u64,
    #[allow(dead_code)] // retained to mirror the C++ reader's file_path member
    file_path: &'a str,
}

impl<'a> ReaderCursor<'a> {
    fn new(pos: u64, buf: &'a [u8], file_path: &'a str) -> Self {
        Self {
            buf,
            pos,
            file_path,
        }
    }

    fn pos(&self) -> u64 {
        self.pos
    }

    fn read_byte(&mut self) -> u8 {
        std::assert!(self.pos < self.buf.len() as u64, "Read would exceed end of buffer");
        let b = self.buf[self.pos as usize];
        self.pos += 1;
        b
    }

    fn read_bytes(&mut self, count: usize) -> Vec<u8> {
        let mut out = vec![0u8; count];
        out.copy_from_slice(&self.buf[self.pos as usize..(self.pos as usize + count)]);
        self.pos += count as u64;
        out
    }

    fn read_uleb128(&mut self) -> u32 {
        let mut uleb128 = self.read_byte() as u32;

        if uleb128 >= 0x80 {
            uleb128 &= 0x7F;
            let mut bit_shift = 0;
            loop {
                bit_shift += 7;
                let byte = self.read_byte();
                uleb128 |= (byte as u32 & 0x7F) << bit_shift;
                if byte < 0x80 {
                    break;
                }
            }
        }

        uleb128
    }

    /// Reads a 33-bit value: the high bit of the first byte is a type tag
    /// (already consumed by the caller), the low 6 bits are the start of the
    /// ULEB128.
    fn read_uleb128_33(&mut self) -> u32 {
        // The caller read the leading byte and passed us the shifted value.
        // We implement it by reading the first byte here and shifting.
        let first = self.read_byte() as u32 >> 1;
        if first < 0x40 {
            return first;
        }
        let mut uleb128_33 = first & 0x3F;
        let mut bit_shift: i32 = -1;
        loop {
            bit_shift += 7;
            let byte = self.read_byte();
            uleb128_33 |= (byte as u32 & 0x7F) << bit_shift;
            if byte < 0x80 {
                break;
            }
        }
        uleb128_33
    }

    fn read_string(&mut self) -> String {
        let mut out = String::new();
        let mut b = self.read_byte();
        while b != 0 {
            out.push(b as char);
            b = self.read_byte();
        }
        out
    }

    fn read_table_constant(&mut self) -> TableConstant {
        let ty = self.read_uleb128();
        let mut tc = TableConstant::default();
        match ty {
            t if t == BC_KTAB::Nil as u32 => tc.ty = BC_KTAB::Nil,
            t if t == BC_KTAB::False as u32 => tc.ty = BC_KTAB::False,
            t if t == BC_KTAB::True as u32 => tc.ty = BC_KTAB::True,
            t if t == BC_KTAB::Int as u32 => {
                tc.ty = BC_KTAB::Int;
                tc.integer = self.read_uleb128();
            }
            t if t == BC_KTAB::Num as u32 => {
                tc.ty = BC_KTAB::Num;
                tc.number = self.read_uleb128() as u64;
                tc.number |= (self.read_uleb128() as u64) << 32;
            }
            _ => {
                tc.ty = BC_KTAB::Str;
                let len = (ty - (BC_KGC::Str as u32)) as usize;
                let bytes = self.read_bytes(len);
                tc.string = bytes_to_string(&bytes);
            }
        }
        tc
    }

    /// Parses a single prototype. Returns the prototype and the new cursor
    /// position.
    fn read_prototype(
        &mut self,
        version: u8,
        header_flags: u8,
        unlinked: &mut Vec<usize>,
        file_path: &str,
    ) -> (Prototype, u64) {
        let start = self.pos;
        let mut proto = Prototype {
            header: PrototypeHeader::default(),
            instructions: Vec::new(),
            upvalues: Vec::new(),
            constants: Vec::new(),
            number_constants: Vec::new(),
            line_map: Vec::new(),
            upvalue_names: Vec::new(),
            variable_infos: Vec::new(),
            prototype_size: 0,
        };

        // --- header ---
        proto.header.flags = self.read_byte();
        crate::error::assert(
            !(proto.header.flags & !(BC_PROTO_CHILD | BC_PROTO_VARARG | BC_PROTO_FFI)) == 0,
            format!("Prototype has invalid flags ({})", byte_to_string(proto.header.flags)),
            file_path,
            ("read_prototype", file!(), line!())
        ).ok();
        proto.header.parameters = self.read_byte();
        proto.header.framesize = self.read_byte();
        let upvalue_count = self.read_byte() as usize;
        let constant_count = self.read_uleb128() as usize;
        let number_constant_count = self.read_uleb128() as usize;
        let instruction_count = self.read_uleb128() as usize;
        crate::error::assert(
            instruction_count != 0,
            "Prototype has no instructions",
            file_path,
            ("read_prototype", file!(), line!())
        ).ok();

        proto.upvalues.resize_with(upvalue_count, || 0);
        proto
            .constants
            .resize_with(constant_count, || Constant::default());
        proto.number_constants
            .resize_with(number_constant_count, || NumberConstant::default());
        proto.instructions.resize_with(instruction_count, || Instruction {
            ty: BC_OP::Invalid,
            a: 0,
            b: 0,
            c: 0,
            d: 0,
        });

        if header_flags & BC_F_STRIP != 0 || self.read_uleb128() == 0 {
            // no debug info
        } else {
            proto.header.has_debug_info = true;
            proto.header.first_line = self.read_uleb128();
            proto.header.line_count = self.read_uleb128();
        }

        // --- instructions ---
        for instruction in proto.instructions.iter_mut() {
            let raw = self.read_byte();
            let op_type = get_op_type(raw, version);
            crate::error::assert(
                op_type != BC_OP::Invalid,
                format!("Prototype has invalid instruction ({})", byte_to_string(raw)),
                file_path,
                ("read_prototype", file!(), line!())
            ).ok();
            match op_type {
                BC_OP::IsType | BC_OP::IsNum | BC_OP::TGetR | BC_OP::TSetR | BC_OP::JForI
                | BC_OP::IForL | BC_OP::JForL | BC_OP::IIterL | BC_OP::JIterL | BC_OP::ILoop
                | BC_OP::JLoop | BC_OP::FuncF | BC_OP::IFuncF | BC_OP::JFuncF | BC_OP::FuncV
                | BC_OP::IFuncV | BC_OP::JFuncV | BC_OP::FuncC | BC_OP::FuncCW => {
                    crate::error::assert(
                        false,
                        format!("Prototype has unsupported instruction ({})", byte_to_string(raw)),
                        file_path,
                        ("read_prototype", file!(), line!())
                    ).unwrap()
                }
                _ => {}
            }

            instruction.ty = op_type;
            instruction.a = self.read_byte();

            if is_op_abc_format(op_type) {
                instruction.c = self.read_byte();
                instruction.b = self.read_byte();
            } else {
                instruction.d = self.read_byte() as u16;
                instruction.d |= (self.read_byte() as u16) << 8;
            }
        }

        // --- upvalues ---
        for uv in proto.upvalues.iter_mut() {
            *uv = self.read_byte() as u16;
            *uv |= (self.read_byte() as u16) << 8;
        }

        // --- constants ---
        for constant in proto.constants.iter_mut() {
            let ty = self.read_uleb128();
            match ty {
                t if t == BC_KGC::Child as u32 => {
                    constant.ty = BC_KGC::Child;
                    crate::error::assert(!unlinked.is_empty(), "Failed to link child prototype", file_path, ("read_prototype", file!(), line!())).ok();
                    constant.child = Some(unlinked.pop().unwrap());
                }
                t if t == BC_KGC::Tab as u32 => {
                    constant.ty = BC_KGC::Tab;
                    let array_len = self.read_uleb128() as usize;
                    let table_len = self.read_uleb128() as usize;
                    constant.array.reserve(array_len);
                    for _ in 0..array_len {
                        constant.array.push(self.read_table_constant());
                    }
                    constant.table.reserve(table_len);
                    for _ in 0..table_len {
                        let key = self.read_table_constant();
                        let value = self.read_table_constant();
                        constant.table.push(TableNode { key, value });
                    }
                }
                t if t == BC_KGC::Complex as u32 => {
                    crate::error::assert(
                        self.read_uleb128() == 0 && self.read_uleb128() == 0,
                        "Prototype has invalid cdata constant",
                        file_path,
                        ("read_prototype", file!(), line!())
                    ).ok();
                    constant.ty = BC_KGC::Complex;
                    constant.cdata = self.read_uleb128() as u64;
                    constant.cdata |= (self.read_uleb128() as u64) << 32;
                }
                t if t == BC_KGC::I64 as u32 => {
                    constant.ty = BC_KGC::I64;
                    constant.cdata = self.read_uleb128() as u64;
                    constant.cdata |= (self.read_uleb128() as u64) << 32;
                }
                t if t == BC_KGC::U64 as u32 => {
                    constant.ty = BC_KGC::U64;
                    constant.cdata = self.read_uleb128() as u64;
                    constant.cdata |= (self.read_uleb128() as u64) << 32;
                }
                _ => {
                    constant.ty = BC_KGC::Str;
                    let len = (ty - (BC_KGC::Str as u32)) as usize;
                    let bytes = self.read_bytes(len);
                    constant.string = bytes_to_string(&bytes);
                }
            }
        }

        // --- number constants ---
        for nc in proto.number_constants.iter_mut() {
            // We need to peek at the next byte's low bit without consuming it.
            // The original reads it as part of get_uleb128_33.
            let type_byte = self.buf[self.pos as usize];
            if type_byte & 0x01 != 0 {
                nc.ty = BC_KNUM::Num;
                nc.number = self.read_uleb128_33() as u64;
                nc.number |= (self.read_uleb128() as u64) << 32;
            } else {
                nc.ty = BC_KNUM::Int;
                nc.integer = self.read_uleb128_33();
            }
        }

        // --- debug info ---
        if proto.header.has_debug_info {
            proto.line_map.resize_with(proto.instructions.len(), || 0);
            if proto.header.line_count < 256 {
                for entry in proto.line_map.iter_mut() {
                    *entry = self.read_byte() as u32;
                }
            } else if proto.header.line_count < 65536 {
                for entry in proto.line_map.iter_mut() {
                    *entry = self.read_byte() as u32;
                    *entry |= (self.read_byte() as u32) << 8;
                }
            } else {
                for entry in proto.line_map.iter_mut() {
                    *entry = self.read_byte() as u32;
                    *entry |= (self.read_byte() as u32) << 8;
                    *entry |= (self.read_byte() as u32) << 16;
                    *entry |= (self.read_byte() as u32) << 24;
                }
            }

            proto.upvalue_names.reserve(proto.upvalues.len());
            for _ in &proto.upvalues {
                proto.upvalue_names.push(self.read_string());
            }

            let mut scope_offset: u32 = 0;
            let mut parameter_count: u32 = 0;
            loop {
                let byte = self.read_byte();
                if byte == 0 {
                    break;
                }

                let mut info = VariableInfo::default();
                if (byte as u32) >= (BC_VAR::Str as u32) {
                    info.ty = BC_VAR::Str;
                    info.name.push(byte as char);
                    let mut extra = String::new();
                    let mut b = self.read_byte();
                    while b != 0 {
                        extra.push(b as char);
                        b = self.read_byte();
                    }
                    info.name.push_str(&extra);
                } else {
                    // Safe transmute: byte is one of the 8 BC_VAR discriminants.
                    info.ty = match byte {
                        0 => BC_VAR::End,
                        1 => BC_VAR::ForIdx,
                        2 => BC_VAR::ForStop,
                        3 => BC_VAR::ForStep,
                        4 => BC_VAR::ForGen,
                        5 => BC_VAR::ForState,
                        6 => BC_VAR::ForCtl,
                        _ => BC_VAR::Str,
                    };
                }

                scope_offset += self.read_uleb128();
                crate::error::assert(scope_offset != 1, "Prototype variable has invalid scope", file_path, ("read_prototype", file!(), line!())).ok();

                if scope_offset == 0 {
                    info.is_parameter = true;
                    parameter_count += 1;
                    info.scope_end = self.read_uleb128() - 2;
                } else {
                    info.scope_begin = scope_offset - 2;
                    info.scope_end = info.scope_begin + self.read_uleb128();
                }

                proto.variable_infos.push(info);
            }

            crate::error::assert(
                parameter_count == proto.header.parameters as u32,
                "Prototype parameter count does not\nmatch with debug info",
                file_path,
                ("read_prototype", file!(), line!())
            ).ok();
        }

        proto.prototype_size = (self.pos - start) as u32;
        (proto, self.pos)
    }
}

pub mod instructions;
pub use instructions::{get_op_type, is_op_abc_format, BC_OP, BC_OP_JMP_BIAS};
