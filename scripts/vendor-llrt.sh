#!/bin/sh
# Regenerates vendor/llrt_modules and vendor/llrt_logging: upstream llrt's
# crates at the commit the workspace Cargo.toml pins, each with its
# vendor/<crate>.patch applied.
#
# Usage: scripts/vendor-llrt.sh
#
# Upstream llrt doesn't build for wasm32-wasip1 because of llrt_modules: it
# depends on `home`, which has no WASI implementation, and it is the one llrt
# crate that turns on llrt_utils' default features, which ask tokio for `fs`.
# Every other llrt crate comes straight from upstream at the same commit: the
# vendored manifests' path dependencies become git dependencies pinned to it,
# and the workspace's [patch] section swaps the vendored copies in.
#
# The commit is the `rev` of the llrt_modules dependency in the workspace
# Cargo.toml. To move to a new one, change it there and rerun this script,
# dropping any patch upstream has absorbed.
set -eu

url=https://github.com/awslabs/llrt.git
root=$(cd "$(dirname "$0")/.." && pwd)
vendor="$root/vendor"

rev=$(sed -n '/^llrt_modules = {/s/.*rev = "\([0-9a-f]\{40\}\)".*/\1/p' "$root/Cargo.toml")
if ! printf '%s' "$rev" | grep -Eq '^[0-9a-f]{40}$'; then
  echo "$0: no 40-character rev for llrt_modules in $root/Cargo.toml" >&2
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

git -C "$work" init -q
git -C "$work" fetch -q --depth 1 "$url" "$rev"
mkdir "$work/export"
# LICENSE and NOTICE are Apache-2.0 §4(d) material and must travel with the copy.
git -C "$work" archive FETCH_HEAD llrt_modules libs/llrt_logging LICENSE NOTICE rustfmt.toml | tar -x -C "$work/export"

for crate in llrt_modules libs/llrt_logging; do
  name=$(basename "$crate")
  (cd "$work/export" && patch -s -p1 <"$vendor/$name.patch")

  manifest="$work/export/$crate/Cargo.toml"
  sed -E -i.orig "s#path = \"\\.\\./[^\"]*\"#git = \"$url\", rev = \"$rev\"#" "$manifest"
  rm "$manifest.orig"
  if grep -n 'path = "\.\./' "$manifest"; then
    echo "$0: $name still has path dependencies" >&2
    exit 1
  fi

  cp "$work/export/LICENSE" "$work/export/NOTICE" "$work/export/rustfmt.toml" "$work/export/$crate/"
  rm -rf "${vendor:?}/$name"
  mv "$work/export/$crate" "$vendor/$name"
  echo "vendored $name at $rev"
done
