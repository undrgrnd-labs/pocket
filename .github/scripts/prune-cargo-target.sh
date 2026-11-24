#!/usr/bin/env bash
# Trims target/ to what is worth keeping in the Actions cache: the compiled
# dependencies. Run it after the build and before the cache is saved.
#
# A fresh checkout gives every source file a new mtime, so Cargo rebuilds each
# path crate (the workspace members, vendor/llrt_modules, the pocket-wasi probe
# fixture) on every run whatever the cache holds. Their artifacts, and the test
# binaries above all, are most of target/ yet never used again, so this removes
# everything that does not belong to a crates.io or git dependency. It follows
# what Swatinem/rust-cache does before saving; that action is not allowed to run
# here, so this is the same idea in shell.
#
# Usage: prune-cargo-target.sh [target-dir]
set -euo pipefail
shopt -s nullglob

target=${1:-target}
[ -d "$target" ] || exit 0

before=$(du -sh "$target" | cut -f1)

# Every crates.io and git package in the lockfile; anything else under build/
# is a path crate.
keep=$(mktemp)
cargo metadata --format-version 1 --locked \
  | jq -r '.packages[] | select(.source != null) | .name' | sort -u > "$keep"

# Profile directories: debug/, runtime-component/ (the nested engine build),
# wasm32-wasip1/{debug,runtime-component}/ and wasi-fixtures/wasm32-wasip1/release/.
for build in "$target"/*/build "$target"/*/*/build "$target"/*/*/*/build; do
  profile=${build%/build}

  rm -rf "$profile/incremental" "$profile/examples"
  # Top-level files are path crates' final artifacts (the engine .wasm and
  # rlib, their .d files) and Cargo's lock files.
  for file in "$profile"/* "$profile"/.cargo-*lock; do
    if [ -f "$file" ]; then rm -f "$file"; fi
  done

  for package in "$build"/*; do
    name=${package##*/}
    [[ $name =~ ^(.+)-[0-9a-f]{16}$ ]] && name=${BASH_REMATCH[1]}
    grep -qxF -- "$name" "$keep" || rm -rf "$package"
  done
done

# target/toolchains holds the wasi-sdk scripts/wasi-sdk.sh verified and
# unpacked. pocket-wasmtime's build script needs it on every run (it reruns on
# every fresh checkout), so the current one stays; any other is a superseded
# version.
if [ -d "$target/toolchains" ]; then
  current=$(basename "$(scripts/wasi-sdk.sh)")
  for sdk in "$target"/toolchains/*; do
    [ "${sdk##*/}" = "$current" ] || rm -rf "$sdk"
  done
fi

rm -rf "$target/tmp" "$target/nextest"
rm -f "$keep"

echo "target/ pruned for the cache: $before -> $(du -sh "$target" | cut -f1)"
