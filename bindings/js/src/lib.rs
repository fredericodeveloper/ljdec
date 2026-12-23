//! WebAssembly bindings for the ljdec LuaJIT decompiler (wasm-bindgen).
//!
//! JS/TS API, built with wasm-pack into `pkg/`:
//!   decompile(data: Uint8Array, options?: LjdecOptions): string | Uint8Array
//!
//! Returns a string, or a Uint8Array when `unrestrictedAscii` is set (raw
//! output is not guaranteed to be valid UTF-8 in that mode).

use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(typescript_custom_section)]
const TS_TYPES: &'static str = r#"
/** Options for `decompile`; all fields default to false. */
export interface LjdecOptions {
    ignoreDebugInfo?: boolean;
    minimizeDiffs?: boolean;
    unrestrictedAscii?: boolean;
}
"#;

fn option(obj: &JsValue, name: &str) -> bool {
    // Reading an optional boolean from a plain options object; treat any
    // failure (e.g. a Proxy with a throwing getter) as "not set".
    Reflect::get(obj, &JsValue::from_str(name))
        .map(|v| v.is_truthy())
        .unwrap_or(false)
}

/// Decompiles LuaJIT bytecode into Lua source.
#[wasm_bindgen]
pub fn decompile(data: &[u8], options: JsValue) -> Result<JsValue, JsError> {
    let (ignore_debug_info, minimize_diffs, unrestricted_ascii) =
        if options.is_undefined() || options.is_null() {
            (false, false, false)
        } else {
            (
                option(&options, "ignoreDebugInfo"),
                option(&options, "minimizeDiffs"),
                option(&options, "unrestrictedAscii"),
            )
        };

    let bytes = ljdec::decompile_with(
        data,
        "<ljdec-js>",
        ignore_debug_info,
        minimize_diffs,
        unrestricted_ascii,
        &mut ljdec::progress::NullProgress,
    )
    .map_err(|e| {
        JsError::new(&format!(
            "{} ({}:{} {})",
            e.message, e.source, e.line, e.function
        ))
    })?;

    if unrestricted_ascii {
        return Ok(Uint8Array::from(&bytes[..]).into());
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(JsValue::from_str(&s)),
        Err(e) => {
            Err(JsError::new(&format!("decompiled output is not valid UTF-8: {e}")))
        }
    }
}
