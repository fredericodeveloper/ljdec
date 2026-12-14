//! Small shared helpers.

pub const PROGRAM_NAME: &str = "LuaJIT Decompiler v2";

/// Format a single byte as `0xNN` (uppercase hex).
pub fn byte_to_string(byte: u8) -> String {
    format!("0x{:02X}", byte)
}

/// A `(function, file, line)` triple captured at the call site, mirroring the
/// C++ `DEBUG_INFO` macro (`__FUNCTION__`, `__FILE__`, `__LINE__`).
#[macro_export]
macro_rules! DEBUG_INFO {
    ($func:expr) => {
        ($func, file!(), line!())
    };
    () => {
        (stringify!(function), file!(), line!())
    };
}
