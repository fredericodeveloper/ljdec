//! LuaJIT instruction (opcode) definitions.
//!
//! LuaJIT encodes instructions with an opcode plus `a`, and either `b`/`c`
//! ("ABC" format) or a 16-bit `d` ("AD" format). LuaJIT 2.x added several new
//! opcodes that shift the numeric values of older ones, so `get_op_type`
//! remaps raw opcode bytes from v1 to the canonical enum.

pub const BC_OP_JMP_BIAS: u16 = 0x8000;

/// Canonical opcode set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
#[allow(non_camel_case_types)] // mirrors the LuaJIT VM opcode macro names
pub enum BC_OP {
    // comparisons
    IsLt,
    IsGe,
    IsLe,
    IsGt,
    IsEqV,
    IsNeV,
    IsEqS,
    IsNeS,
    IsEqN,
    IsNeN,
    IsEqP,
    IsNeP,
    IsTc,
    IsFc,
    IsT,
    IsF,
    IsType,
    IsNum,
    // simple ops
    Mov,
    Not,
    Unm,
    Len,
    // arithmetic (VN, NV, VV variants)
    AddVn,
    SubVn,
    MulVn,
    DivVn,
    ModVn,
    AddNv,
    SubNv,
    MulNv,
    DivNv,
    ModNv,
    AddVv,
    SubVv,
    MulVv,
    DivVv,
    ModVv,
    Pow,
    Cat,
    // constants
    KStr,
    KCdata,
    KShort,
    KNum,
    KPri,
    KNil,
    // upvalues
    Uget,
    UsetV,
    UsetS,
    UsetN,
    UsetP,
    UcLo,
    // function / table creation
    FNew,
    TNew,
    TDup,
    // global get/set
    GGet,
    GSet,
    // table get/set
    TGetV,
    TGetS,
    TGetB,
    TGetR,
    TSetV,
    TSetS,
    TSetB,
    TSetM,
    TSetR,
    // calls
    CallM,
    Call,
    CallMt,
    CallT,
    // iteration
    IterC,
    IterN,
    Varg,
    IsNext,
    // returns
    RetM,
    Ret,
    Ret0,
    Ret1,
    // loops
    ForI,
    JForI,
    ForL,
    IForL,
    JForL,
    IterL,
    IIterL,
    JIterL,
    Loop,
    ILoop,
    JLoop,
    Jmp,
    // closures (unsupported)
    FuncF,
    IFuncF,
    JFuncF,
    FuncV,
    IFuncV,
    JFuncV,
    FuncC,
    FuncCW,
    /// Sentinel: an invalid / out-of-range opcode.
    Invalid,
}

/// Maps a raw opcode byte to the canonical [`BC_OP`], accounting for the
/// LuaJIT v1 → v2 opcode renumbering.
pub fn get_op_type(byte: u8, version: u8) -> BC_OP {
    let canonical = if version == crate::bytecode::BC_VERSION_1 && byte >= (BC_OP::IsType as u8) {
        let tgetr = BC_OP::TGetR as u8;
        let tsetr = BC_OP::TSetR as u8;
        if byte >= tgetr - 2 {
            if byte >= tsetr - 3 {
                byte + 4
            } else {
                byte + 3
            }
        } else {
            byte + 2
        }
    } else {
        byte
    };

    // Out-of-range -> Invalid (matches `BC_OP_INVALID`).
    if canonical >= (BC_OP::Invalid as u8) {
        return BC_OP::Invalid;
    }

    // Safe: canonical is a valid discriminant of `BC_OP`.
    unsafe { std::mem::transmute(canonical) }
}

/// Returns whether the given opcode uses the 3-operand "ABC" format
/// (`a`, `b`, `c`) rather than the "AD" format (`a`, `d`).
pub fn is_op_abc_format(instruction: BC_OP) -> bool {
    matches!(
        instruction,
        BC_OP::AddVn
            | BC_OP::SubVn
            | BC_OP::MulVn
            | BC_OP::DivVn
            | BC_OP::ModVn
            | BC_OP::AddNv
            | BC_OP::SubNv
            | BC_OP::MulNv
            | BC_OP::DivNv
            | BC_OP::ModNv
            | BC_OP::AddVv
            | BC_OP::SubVv
            | BC_OP::MulVv
            | BC_OP::DivVv
            | BC_OP::ModVv
            | BC_OP::Pow
            | BC_OP::Cat
            | BC_OP::TGetV
            | BC_OP::TGetS
            | BC_OP::TGetB
            | BC_OP::TGetR
            | BC_OP::TSetV
            | BC_OP::TSetS
            | BC_OP::TSetB
            | BC_OP::TSetR
            | BC_OP::CallM
            | BC_OP::Call
            | BC_OP::IterC
            | BC_OP::IterN
            | BC_OP::Varg
    )
}
