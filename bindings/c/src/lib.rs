//! C/C++ bindings for the ljdec LuaJIT decompiler.
//!
//! Flat C API; the header is generated with cbindgen (`include/ljdec.h`,
//! regenerate with `build-header.sh`) and a hand-written C++ RAII wrapper
//! lives in `include/ljdec.hpp`.
//!
//! Memory: strings returned by `ljdec_decompile` must be released with
//! `ljdec_free`; the strings inside an `ljdec_error` with `ljdec_error_free`.

use std::ffi::CString;
use std::os::raw::c_char;
use std::slice;

/// Options for [`ljdec_decompile`]; all flags default to false.
/// May be passed as NULL to use the defaults.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ljdec_options {
    pub ignore_debug_info: bool,
    pub minimize_diffs: bool,
    pub unrestricted_ascii: bool,
}

impl Default for ljdec_options {
    fn default() -> Self {
        Self {
            ignore_debug_info: false,
            minimize_diffs: false,
            unrestricted_ascii: false,
        }
    }
}

/// Error details for a failed [`ljdec_decompile`] call. The four strings are
/// heap-allocated and must be released with [`ljdec_error_free`].
#[repr(C)]
pub struct ljdec_error {
    pub message: *mut c_char,
    pub file_path: *mut c_char,
    pub function: *mut c_char,
    pub source: *mut c_char,
    pub line: u32,
}

fn cstr(s: &str) -> *mut c_char {
    CString::new(s)
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn fill_error(err: &ljdec::error::Error, out_err: *mut ljdec_error) {
    if out_err.is_null() {
        return;
    }
    // SAFETY: out_err is non-null and points to a valid ljdec_error slot
    // owned by the caller.
    unsafe {
        let slot = &mut *out_err;
        slot.message = cstr(&err.message);
        slot.file_path = cstr(&err.file_path);
        slot.function = cstr(&err.function);
        slot.source = cstr(&err.source);
        slot.line = err.line;
    }
}

/// Decompiles LuaJIT bytecode.
///
/// `data`/`len` must reference `len` readable bytes. `options` may be NULL
/// (all defaults). Returns a NUL-terminated string owned by the caller
/// (release with [`ljdec_free`]), or NULL on failure — in which case
/// `*out_err` (when non-NULL) is filled (release with [`ljdec_error_free`]).
///
/// With `unrestricted_ascii` the returned bytes may not be valid UTF-8.
#[no_mangle]
pub unsafe extern "C" fn ljdec_decompile(
    data: *const u8,
    len: usize,
    options: *const ljdec_options,
    out_err: *mut ljdec_error,
) -> *mut c_char {
    let opts = if options.is_null() {
        ljdec_options::default()
    } else {
        // SAFETY: caller guarantees a valid ljdec_options when non-NULL.
        unsafe { *options }
    };
    // SAFETY: caller guarantees data[0..len] is valid for reads.
    let data = unsafe { slice::from_raw_parts(data, len) };

    match ljdec::decompile_with(
        data,
        "<ljdec-c>",
        opts.ignore_debug_info,
        opts.minimize_diffs,
        opts.unrestricted_ascii,
        &mut ljdec::progress::NullProgress,
    ) {
        Ok(bytes) => match CString::new(bytes) {
            Ok(s) => s.into_raw(),
            Err(_) => {
                let e = ljdec::error::Error::new(
                    "decompiled output contains a NUL byte",
                    "<ljdec-c>",
                    ("ljdec_decompile", file!(), line!()),
                );
                fill_error(&e, out_err);
                std::ptr::null_mut()
            }
        },
        Err(e) => {
            fill_error(&e, out_err);
            std::ptr::null_mut()
        }
    }
}

/// Releases a string returned by [`ljdec_decompile`]. NULL is ignored.
#[no_mangle]
pub unsafe extern "C" fn ljdec_free(s: *mut c_char) {
    if s.is_null() {
        return;
    }
    // SAFETY: caller guarantees `s` came from ljdec_decompile and has not
    // been freed yet.
    unsafe {
        drop(CString::from_raw(s));
    }
}

/// Releases the strings inside an [`ljdec_error`] and zeroes the struct.
#[no_mangle]
pub unsafe extern "C" fn ljdec_error_free(err: &mut ljdec_error) {
    // SAFETY: caller guarantees `err` is a valid, not-yet-freed ljdec_error.
    unsafe {
        ljdec_free(err.message);
        ljdec_free(err.file_path);
        ljdec_free(err.function);
        ljdec_free(err.source);
        err.message = std::ptr::null_mut();
        err.file_path = std::ptr::null_mut();
        err.function = std::ptr::null_mut();
        err.source = std::ptr::null_mut();
    }
}
