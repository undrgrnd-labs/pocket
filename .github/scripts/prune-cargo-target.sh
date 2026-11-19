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

# rquickjs-sys downloads the whole WASI SDK (a 108 MB tarball and ~360 MB
# unpacked) into its build-script output for each wasm32 profile, and needs it
# only while that build script runs. Cargo doesn't rerun the script when the
# directory is gone, and if something else makes it rerun it downloads again.
rm -rf "$target"/*/build/rquickjs-sys/*/out/wasi-sdk "$target"/*/*/build/rquickjs-sys/*/out/wasi-sdk

rm -rf "$target/tmp" "$target/nextest"
rm -f "$keep"

echo "target/ pruned for the cache: $before -> $(du -sh "$target" | cut -f1)"
