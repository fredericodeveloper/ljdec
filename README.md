# ljdec

LuaJIT decompiler and rust crate — decompiles LuaJIT bytecode (`.luac`) back
into readable Lua source.

This is a Rust port of
[luajit-decompiler-v2](https://github.com/marsinator358/luajit-decompiler-v2),
original project by [marsinator358](https://github.com/marsinator358). It does
not aim to be a 1:1 port.

## Usage

```
ljdec INPUT_PATH [options]
```

`INPUT_PATH` is a bytecode file or a directory (scanned recursively).

| Option | Description |
|---|---|
| `-o, --output DIR` | Output directory (default: `./decompiled`, created if missing) |
| `-e, --extension EXT` | Only decompile files with this extension (directories only) |
| `-f, --force_overwrite` | Overwrite existing output files |
| `-s, --silent_assertions` | Never prompt on errors, skip failing files |
| `-i, --ignore_debug_info` | Ignore bytecode debug info |
| `-m, --minimize_diffs` | Optimize formatting to minimize output diffs |
| `-u, --unrestricted_ascii` | No UTF-8 BOM / string restrictions |
| `-h, -?, --help` | Show help |

If the output file already exists and `-f` was not given, a fresh name is
picked instead (`init.lua` → `init (1).lua`).

## Usage as crate

Install the crate with:

```sh
cargo add ljdec
```

Here is a simple example of how to decompile LuaJIT bytecode:

```rust
use ljdec;

fn main() {
    let bytecode = std::fs::read("input.luac").unwrap();
    let source = ljdec::decompile(&bytecode).unwrap();
    print!("{source}");
}
```

## Bindings

All bindings expose the same three options (`ignore_debug_info`,
`minimize_diffs`, `unrestricted_ascii` — all default off), matching the CLI
flags `-i`, `-m` and `-u`. Failures raise / throw / return NULL with error
details.

### Python — `bindings/python`

```python
import ljdec

source = ljdec.decompile(open("input.luac", "rb").read())
```

Build the extension module with maturin (`maturin build -m
bindings/python/Cargo.toml`), which produces a portable **abi3** wheel — one
wheel covering CPython ≥ 3.9 — or with plain cargo and copy
`target/release/libljdec.so` next to your script as `ljdec.so`.

### JavaScript / TypeScript — `bindings/js`

Published on npm as **[`ljdec`](https://www.npmjs.com/package/ljdec)**, shipping
both a Node build and a browser (WASM/ESM) build chosen automatically through
the package `exports` map.

```js
// Node.js — synchronous, no init
const { decompile } = require("ljdec");
const source = decompile(bytes); // Buffer or Uint8Array -> string

// Browser / bundlers — ESM, requires an async init()
import init, { decompile } from "ljdec";
await init();
const source = decompile(new Uint8Array(bytes));
```

Build locally with `sh bindings/js/build.sh` (cargo + wasm-bindgen-cli
`0.2.130`); outputs `pkg/node` (CommonJS) and `pkg/browser` (ESM) plus the
`package.json`. See [`bindings/js/README.md`](bindings/js/README.md).

### C / C++ — `bindings/c`

```c
#include "ljdec.h"

/* NULL options = all defaults; free the result with ljdec_free(). */
char *source = ljdec_decompile(data, len, NULL, &err);
```

Build the library with cargo (`bindings/c`); regenerate the header with
`sh bindings/c/build-header.sh` (cbindgen). `include/ljdec.hpp` adds a C++
RAII wrapper (`ljdec::decompile`, throws `std::runtime_error`).

## License

MIT — same as the upstream [luajit-decompiler-v2](https://github.com/marsinator358/luajit-decompiler-v2) (Copyright © 2023 marsinator358); see [LICENSE](LICENSE).