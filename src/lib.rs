//! LuaJIT decompiler core library — port of `luajit-decompiler-v2`.
//!
//! This crate contains ALL of the decompilation logic (bytecode parsing, AST
//! building, Lua source writing) and performs no filesystem access, so it can
//! also be compiled to WebAssembly. The executable front-end (`ljdec`) reads
//! files, drives the pipeline below, and writes the output.
//!
//! Pipeline: [`bytecode::parse`] → [`ast::Ast::build`] → [`lua::Lua::run`],
//! or the convenience wrappers [`decompile`] (simplest) and
//! [`decompile_with`] (explicit options + progress).

pub mod ast;
pub mod bytecode;
pub mod error;
pub mod lua;
pub mod progress;
pub mod util;

use std::rc::Rc;

use crate::ast::Ast;
use crate::bytecode::Bytecode;
use crate::error::Error;
use crate::progress::Progress;

/// Simplest entry point: decompiles LuaJIT bytecode and returns the Lua
/// source as a `String`. Uses default options (debug info used, restricted
/// ASCII output with UTF-8 BOM, CRLF line endings) and reports no progress.
///
/// The generated source is always valid UTF-8 in this mode (non-UTF-8 bytes
/// are escaped as `\xNN`), so it can be printed or written as text.
pub fn decompile(data: &[u8]) -> Result<String, Error> {
    let mut progress = progress::NullProgress;
    let bytes = decompile_with(data, "<bytecode>", false, false, false, &mut progress)?;
    String::from_utf8(bytes).map_err(|e| {
        Error::new(
            format!("Generated source is not valid UTF-8: {}", e),
            "<bytecode>",
            ("decompile", file!(), line!()),
        )
    })
}

/// Runs the full decompilation pipeline on already-read bytecode bytes and
/// returns the generated Lua source as bytes (CRLF line endings, optional
/// UTF-8 BOM — write it with a byte-level file write, not as `String`).
///
/// `file_path` is only used for error messages / the chunkname report; no
/// filesystem access happens here.
pub fn decompile_with(
    data: &[u8],
    file_path: &str,
    ignore_debug_info: bool,
    minimize_diffs: bool,
    unrestricted_ascii: bool,
    progress: &mut dyn Progress,
) -> Result<Vec<u8>, Error> {
    let bytecode = Rc::new(bytecode::parse(data, file_path, progress)?);

    let mut ast = Ast::new(Rc::clone(&bytecode), ignore_debug_info, minimize_diffs);
    ast.build(progress)?;

    let mut lua = lua::Lua::new(
        Rc::clone(&bytecode),
        &ast,
        file_path.to_string(),
        minimize_diffs,
        unrestricted_ascii,
        progress,
    );
    lua.run()
}
