#!/bin/sh
# Rebuilds fixture.wasm from fixture.c with wasi-sdk (see scripts/wasi-sdk.sh)
# and Binaryen's wasm-opt, which applies Asyncify. The result is committed, so
# building the workspace needs neither; rerun this after changing fixture.c and
# commit the result.
set -eu

crate=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$crate/../.." && pwd)
sdk=$("$root/scripts/wasi-sdk.sh")
build=$root/target/pocket-fixture

rm -rf "$build"
mkdir -p "$build"
# libpocket goes in whole: libc reaches its overrides only through weak symbols.
"$sdk/bin/clang" --target=wasm32-wasip1 --sysroot="$sdk/share/wasi-sysroot" \
  -O2 -g0 -Wall -Wextra -Werror \
  -Wl,--strip-all -Wl,--export=__stack_pointer \
  -o "$build/fixture.wasm" "$crate/fixture.c" \
  -Wl,--whole-archive "$root/crates/pocket-wasi/libpocket/libpocket.a" -Wl,--no-whole-archive
"$root/scripts/asyncify.sh" "$build/fixture.wasm" "$crate/fixture.wasm"
ls -l "$crate/fixture.wasm"
