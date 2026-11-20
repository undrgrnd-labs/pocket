#!/bin/sh
# Builds libpocket.a, the support library every pocket-wasi guest links (see
# include/pocket.h). The archive is checked in so Rust guests and CI need no
# C toolchain; rerun this after changing src/ and commit the result.
set -eu

dir=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$dir/../../.." && pwd)
sdk=$("$root/scripts/wasi-sdk.sh")
build=$root/target/libpocket

rm -rf "$build"
mkdir -p "$build"
for source in "$dir"/src/*.c; do
  "$sdk/bin/clang" --target=wasm32-wasip1 --sysroot="$sdk/share/wasi-sysroot" \
    -O2 -g0 -Wall -Wextra -Werror -I"$dir/include" \
    -c "$source" -o "$build/$(basename "$source" .c).o"
done
rm -f "$dir/libpocket.a"
"$sdk/bin/llvm-ar" rcsD "$dir/libpocket.a" "$build"/*.o
ls -l "$dir/libpocket.a"
