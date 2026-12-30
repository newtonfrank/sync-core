#!/bin/sh
# Builds the merge core for the browser into web/src/core. wasm-bindgen's CLI
# has to be exactly the version of the library, so it is kept in target/tools.
set -e
cd "$(dirname "$0")/.."
version=$(sed -n '/^name = "wasm-bindgen"$/{n;s/version = "\(.*\)"/\1/p;}' Cargo.lock)
cli=target/tools/bin/wasm-bindgen
if [ "$("$cli" --version 2>/dev/null)" != "wasm-bindgen $version" ]; then
  cargo install wasm-bindgen-cli --version "$version" --locked --root target/tools
fi
cargo build --release --target wasm32-unknown-unknown -p wasm-bindings
"$cli" --target web --out-dir web/src/core \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/wasm_bindings.wasm"
