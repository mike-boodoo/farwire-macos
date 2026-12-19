#!/usr/bin/env bash
# Builds the web mixer's WebAssembly and writes it, with its JavaScript bindings, to the
# website: ./build.sh ../../mike-boodoo.github.io/mixer/pkg
# Needs: rustup target add wasm32-unknown-unknown
#        cargo install wasm-bindgen-cli --version <the wasm-bindgen version in Cargo.lock> --locked
set -euo pipefail
cd "$(dirname "$0")"
out="${1:?usage: ./build.sh <output directory>}"
cargo build --release --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir "$out" target/wasm32-unknown-unknown/release/farwire_web.wasm
echo "wrote $out/farwire_web.js and farwire_web_bg.wasm"
