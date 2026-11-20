#!/bin/sh
# Instruments a WASI module with Binaryen's Asyncify so a process blocked in any
# import can unwind out of its entry point and later rewind back into that call.
# Every module pocket-wasi loads must have been through this (Program checks).
#
# Usage: scripts/asyncify.sh <in.wasm> <out.wasm>
#
# The module must also export __stack_pointer (link with
# --export=__stack_pointer): Asyncify saves Wasm locals, not globals, so a
# restore has to carry the shadow stack pointer itself. Stripped modules have no
# target_features section, so the features our Wasmtime config accepts are named
# here. Set WASM_OPT to use a wasm-opt other than the one on PATH.
set -eu

if [ $# -ne 2 ]; then
  echo "usage: $0 <in.wasm> <out.wasm>" >&2
  exit 2
fi

wasm_opt=${WASM_OPT:-wasm-opt}
if ! command -v "$wasm_opt" >/dev/null 2>&1; then
  echo "$0: $wasm_opt not found; install Binaryen (brew install binaryen) or set WASM_OPT" >&2
  exit 1
fi

exec "$wasm_opt" "$1" \
  --enable-bulk-memory --enable-bulk-memory-opt --enable-sign-ext \
  --enable-nontrapping-float-to-int --enable-mutable-globals \
  --enable-multivalue --enable-reference-types \
  --asyncify -O2 \
  -o "$2"
