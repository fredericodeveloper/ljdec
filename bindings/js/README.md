# ljdec — JavaScript / TypeScript bindings

WebAssembly bindings for the [ljdec](https://github.com/fredericodeveloper/ljdec)
LuaJIT decompiler. Published on npm as **[`ljdec`](https://www.npmjs.com/package/ljdec)**.

## Install

```sh
npm install ljdec
```

## Usage

The package ships two builds and selects between them automatically via the
`exports` map in `package.json`:

**Node.js** (CommonJS or ESM) — synchronous, no init step:

```js
const { decompile } = require("ljdec");
// or: import { decompile } from "ljdec";

const source = decompile(bytes); // Buffer or Uint8Array -> string
```

**Browser / bundlers** (Vite, webpack, Rollup, esbuild…) — ESM, requires an
async `init()`:

```js
import init, { decompile } from "ljdec";

await init();
const source = decompile(new Uint8Array(bytes));
```

## API

`decompile(data, options?)`

- `data` — `Uint8Array` / `Buffer` of LuaJIT bytecode.
- `options` — optional `{ ignoreDebugInfo, minimizeDiffs, unrestrictedAscii }`,
  all default `false` (matching the CLI flags `-i`, `-m`, `-u`).
- Returns a `string`, or a `Uint8Array` when `unrestrictedAscii` is set (raw
  output is then not guaranteed to be valid UTF-8). Throws on failure.

## Building from source

```sh
sh bindings/js/build.sh
```

Requires `wasm-bindgen-cli` version-matched to the dependency
(`cargo install wasm-bindgen-cli --version 0.2.130`). Outputs `pkg/node`
(CommonJS), `pkg/browser` (ESM), and the `package.json` with the `exports`
map. `pkg/` is git-ignored, so build before `npm publish`.