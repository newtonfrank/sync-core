# 3. One Rust core for native and browser

Status: accepted

## Context

A replica in a browser tab and one in a native process must agree on every byte of a document's state. They compare states by checksum, and that comparison is how the page knows it can say "identical".

## Options

1. **Rust,** compiled natively and to WebAssembly.
2. **Go,** likewise compiled for both.
3. **TypeScript in the browser and something else natively,** kept in step by tests.

## Decision

Option 1. The merge core does no input or output, reads no clock, spawns nothing and uses no floating point. So the same source gives the same result on both targets.

Go would produce the same bytes too. What it adds is a runtime with a garbage collector inside every tab, a larger download, and hash maps whose iteration order is random on purpose, which is one careless loop away from two replicas disagreeing.

## Consequences

- The WebAssembly module is about 360 kB before compression.
- `wasm-bindgen` and its command line tool must be exactly the same version. `web/build-wasm.sh` reads it from `Cargo.lock`.
- Text positions are code points in the core and UTF-16 units in the browser. `web/src/edit.ts` converts between them.

## How we know

`test_wasm_parity` builds five streams of concurrent edits natively, shuffles them, and gives the same frames to both builds. The state and the log must match byte for byte.

## How the losing option fails

With two implementations, a difference shows up as two replicas that both believe they are right. Tests only find it for the inputs someone thought of.
