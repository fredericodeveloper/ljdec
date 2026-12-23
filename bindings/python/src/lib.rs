//! Python bindings for the ljdec LuaJIT decompiler (PyO3).
//!
//! Module `ljdec`:
//!   ljdec.decompile(data, *, ignore_debug_info=False, minimize_diffs=False,
//!                   unrestricted_ascii=False)
//!   ljdec.decompile_file(path, ...)
//!
//! Both return `str` — or `bytes` when `unrestricted_ascii=True`, since raw
//! output is not guaranteed to be valid UTF-8 in that mode. Failures raise
//! `ljdec.LjdecError`.

use std::path::PathBuf;

use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};

// Raised when decompilation fails.
pyo3::create_exception!(ljdec, LjdecError, PyException);

fn run<'py>(
    py: Python<'py>,
    data: &[u8],
    ignore_debug_info: bool,
    minimize_diffs: bool,
    unrestricted_ascii: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let bytes = match ljdec_core::decompile_with(
        data,
        "<ljdec-py>",
        ignore_debug_info,
        minimize_diffs,
        unrestricted_ascii,
        &mut ljdec_core::progress::NullProgress,
    ) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Err(LjdecError::new_err(format!(
                "{} ({}:{} {})",
                e.message, e.source, e.line, e.function
            )))
        }
    };

    if unrestricted_ascii {
        // Raw bytes: may not be valid UTF-8.
        return Ok(PyBytes::new(py, &bytes).into_any());
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(PyString::new(py, &s).into_any()),
        Err(e) => Err(LjdecError::new_err(format!(
            "decompiled output is not valid UTF-8: {e}"
        ))),
    }
}

/// Decompiles LuaJIT bytecode (as `bytes`) into Lua source.
#[pyfunction]
#[pyo3(signature = (data, *, ignore_debug_info = false, minimize_diffs = false, unrestricted_ascii = false))]
fn decompile<'py>(
    py: Python<'py>,
    data: &[u8],
    ignore_debug_info: bool,
    minimize_diffs: bool,
    unrestricted_ascii: bool,
) -> PyResult<Bound<'py, PyAny>> {
    run(py, data, ignore_debug_info, minimize_diffs, unrestricted_ascii)
}

/// Like [`decompile`], but reads the bytecode from a file path.
#[pyfunction]
#[pyo3(signature = (path, *, ignore_debug_info = false, minimize_diffs = false, unrestricted_ascii = false))]
fn decompile_file<'py>(
    py: Python<'py>,
    path: PathBuf,
    ignore_debug_info: bool,
    minimize_diffs: bool,
    unrestricted_ascii: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let data = std::fs::read(&path)
        .map_err(|e| LjdecError::new_err(format!("failed to read '{}': {e}", path.display())))?;
    run(py, &data, ignore_debug_info, minimize_diffs, unrestricted_ascii)
}

#[pymodule]
fn ljdec(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(decompile, m)?)?;
    m.add_function(wrap_pyfunction!(decompile_file, m)?)?;
    m.add("LjdecError", py.get_type::<LjdecError>())?;
    Ok(())
}
