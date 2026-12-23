#!/bin/sh
# Builds the JS/TS package for BOTH browsers/bundlers (ESM) and Node.js
# (CommonJS), then wires them together with a package.json "exports" map so the
# right artifact is chosen per environment.
#
# This mirrors what wasm-pack does per-target, without any downloads: it invokes
# wasm-bindgen-cli directly, version-matched to the wasm-bindgen dependency
# (cargo install wasm-bindgen-cli --version 0.2.130).
#
# Two outputs under pkg/:
#   pkg/browser/  ESM, async init()  -> browsers, Vite/Webpack/Rollup, etc.
#   pkg/node/     CommonJS, sync     -> Node.js (require and ESM import)
#
# Usage: sh bindings/js/build.sh   (run from anywhere)
set -e
HERE=$(dirname "$0")
WASM="$HERE/target/wasm32-unknown-unknown/release/ljdec_js.wasm"

cargo build --manifest-path "$HERE/Cargo.toml" \
    --target wasm32-unknown-unknown --release

rm -rf "$HERE/pkg"
mkdir -p "$HERE/pkg/browser" "$HERE/pkg/node"

# Browsers / bundlers: ESM with an async init() that must be awaited.
wasm-bindgen "$WASM" --target web    --out-dir "$HERE/pkg/browser" --out-name pkg

# Node.js: CommonJS, instantiated synchronously (works with require + import).
wasm-bindgen "$WASM" --target nodejs --out-dir "$HERE/pkg/node"    --out-name pkg

# Emit the published package manifest. Regenerated here so the version and the
# two entrypoints stay in one place alongside the build.
cat > "$HERE/package.json" <<'JSON'
{
  "name": "ljdec",
  "version": "0.1.0",
  "description": "WebAssembly bindings for the ljdec LuaJIT decompiler",
  "license": "MIT",
  "repository": {
    "type": "git",
    "url": "git+https://github.com/fredericodeveloper/ljdec.git"
  },
  "homepage": "https://ljdec.frederico.is",
  "keywords": ["luajit", "decompiler", "lua", "bytecode", "wasm"],
  "main": "./pkg/node/pkg.js",
  "browser": "./pkg/browser/pkg.js",
  "types": "./pkg/browser/pkg.d.ts",
  "exports": {
    ".": {
      "types": "./pkg/browser/pkg.d.ts",
      "browser": "./pkg/browser/pkg.js",
      "node": "./pkg/node/pkg.js",
      "import": "./pkg/browser/pkg.js",
      "default": "./pkg/browser/pkg.js"
    }
  },
  "files": ["pkg"]
}
JSON

echo "BUILD OK:"
echo "  browser/bundler -> $HERE/pkg/browser (ESM, await init())"
echo "  node.js         -> $HERE/pkg/node (CommonJS, synchronous)"
echo "  manifest        -> $HERE/package.json"