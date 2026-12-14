# ljdec

LuaJIT decompiler and rust crate — decompiles LuaJIT bytecode (`.luac`) back
into readable Lua source.

This is a Rust port of
[luajit-decompiler-v2](https://github.com/marsinator358/luajit-decompiler-v2),
original project by [marsinator358](https://github.com/marsinator358).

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