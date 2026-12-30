#!/bin/sh
# Builds the merge core for the browser into web/src/core. wasm-bindgen's CLI
# has to be exactly the version of the library, so it is kept in target/tools.
set -e
cd "$(dirname "$0")/.."
version=$(sed -n '/^name = "wasm-bindgen"$/{n;s/version = "\(.*\)"/\1/p;}' Cargo.lock)
cli=target/tools/bin/wasm-bindgen
case "$("$cli" --version 2>/dev/null)" in
  "wasm-bindgen $version" | "wasm-bindgen $version "*) ;;
  *) cargo install wasm-bindgen-cli --version "$version" --locked --root target/tools ;;
esac

target=wasm32-unknown-unknown
out="${CARGO_TARGET_DIR:-target}/$target/release"
wasm="$out/wasm_bindings.wasm"
cargo build --release --target $target -p wasm-bindings
# On ExFAT drives, macOS can lose what the linker wrote once it leaves the
# cache. The file is then all zeros, which cargo does not notice.
if [ "$(head -c 4 "$wasm" | tr -d '\0')" != asm ]; then
  rm -f "$wasm" "$out/deps/wasm_bindings.wasm"
  cargo build --release --target $target -p wasm-bindings
fi
"$cli" --target web --out-dir web/src/core "$wasm"
