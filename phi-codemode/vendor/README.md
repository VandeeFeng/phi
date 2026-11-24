# Vendored sources

## quickjs-wasi

- Source: https://github.com/vercel-labs/quickjs-wasi, `quickjs-wasi@3.6.2`.
- The WASM is built from pinned sources with `../build-quickjs.sh`.
- Package license: `quickjs-wasi/LICENSE`.
- QuickJS-NG 0.17.0 license: `quickjs-wasi/LICENSE-quickjs`.

### Rebuild

```sh
./phi-codemode/build-quickjs.sh
# Build and replace the vendored WASM:
./phi-codemode/build-quickjs.sh --install
# Optional output path; must not already exist:
./phi-codemode/build-quickjs.sh --output /tmp/quickjs-rebuilt.wasm
```

Requires Bash, GNU make/coreutils, curl, tar and glibc-based Linux x86_64 or
ARM64, with about 2 GiB free under `/tmp/`. The script downloads checksum-pinned
sources and tools, verifies that two clean builds produce identical bytes, and
exports the artifact. Only `--install` replaces the vendored WASM; `--output`
refuses existing files. Cargo does not invoke the script.

After updating pinned inputs, run with `--install`, update the digest test and
licenses, then run `./test.sh focus phi-codemode ''` from the workspace root.

## pi-codemode

Phi references [`pi-codemode@42a3497d`](https://github.com/earendil-works/pi/tree/42a3497d03ad17e308a2299fa824727894f2c0ec/packages/codemode)
and [`pi v1.6.0` (`faac5858`)](https://github.com/earendil-works/pi/tree/faac585884ae2c013a6b1400f3e9e77f10b34bac).
License: [`LICENSE-pi`](LICENSE-pi).

| Reference | pi revision | pi source | Phi implementation |
| --- | --- | --- | --- |
| Guest prelude (`PRELUDE_SOURCE`) | `42a3497d` | [`packages/codemode/src/runtime/prelude-source.ts`](https://github.com/earendil-works/pi/blob/42a3497d03ad17e308a2299fa824727894f2c0ec/packages/codemode/src/runtime/prelude-source.ts) | [`src/prelude.js`](../src/prelude.js) |
| Reject misplaced `@options` | `v1.6.0` | [`packages/codemode/src/source.ts`](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/codemode/src/source.ts) | [`src/source.rs`](../src/source.rs) |
| Preserve non-finite numbers in diagnostics | `v1.6.0` | [`packages/codemode/src/runtime/prelude-source.ts`](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/codemode/src/runtime/prelude-source.ts) | [`src/prelude.js`](../src/prelude.js) |
| MCP script result schema and local `$ref` relocation | `v1.6.0` | [`packages/coding-agent/src/extensions/mcp/tools.ts`](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/coding-agent/src/extensions/mcp/tools.ts), [`packages/codemode/src/declarations.ts`](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/codemode/src/declarations.ts) | [`phi-sdk/src/extension/mcp/tool.rs`](../../phi-sdk/src/extension/mcp/tool.rs), [`src/declarations.rs`](../src/declarations.rs) |
| Rank full-name and `__` suffix matches first | `v1.6.0` | [`packages/coding-agent/src/extensions/tool-search/tool.ts`](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/coding-agent/src/extensions/tool-search/tool.ts) | [`phi-sdk/src/tools/catalog.rs`](../../phi-sdk/src/tools/catalog.rs) |

The evaluated `PRELUDE_SOURCE` at `42a3497d` has SHA-256
`224cd74082a03a57105af78e1fe205bda692f096252ff4202121016dd78f6228`.
Phi retains its MCP result envelope, BM25 fallback, and Wasmtime worker lifecycle.
See the [pi changelog](https://github.com/earendil-works/pi/blob/faac585884ae2c013a6b1400f3e9e77f10b34bac/packages/coding-agent/CHANGELOG.md)
for release history.
