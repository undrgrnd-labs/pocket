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
# vendored manifests' dependencies on llrt's workspace become git dependencies
# pinned to it, and the workspace's [patch] section swaps the vendored copies
# in.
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
git -C "$work" archive FETCH_HEAD Cargo.toml llrt_modules libs/llrt_logging LICENSE NOTICE rustfmt.toml | tar -x -C "$work/export"

# Upstream's crates inherit their version and their dependencies on each
# other from its workspace, which a vendored copy has left. These are what
# they inherit: the version, and which llrt crates have their default
# features off unless a crate turns them on.
workspace="$work/export/Cargo.toml"
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$workspace")
if [ -z "$version" ]; then
  echo "$0: no [workspace.package] version in llrt's Cargo.toml" >&2
  exit 1
fi
no_defaults=$(sed -n '/^\[workspace\.dependencies\]/,/^\[/s/^\([a-z_]*\) = {.*default-features = false.*/\1/p' "$workspace")

for crate in llrt_modules libs/llrt_logging; do
  name=$(basename "$crate")
  (cd "$work/export" && patch -s -p1 <"$vendor/$name.patch")

  manifest="$work/export/$crate/Cargo.toml"
  sed -E -i.orig \
    -e "s#^version\\.workspace = true\$#version = \"$version\"#" \
    -e "s#\\{ workspace = true#{ git = \"$url\", rev = \"$rev\"#" \
    "$manifest"
  for dep in $no_defaults; do
    sed -E -i.orig "/^$dep = \\{ git = /{/default-features/!s#rev = \"$rev\"#rev = \"$rev\", default-features = false#;}" "$manifest"
  done
  rm "$manifest.orig"
  if grep -n 'workspace' "$manifest"; then
    echo "$0: $name still inherits from llrt's workspace" >&2
    exit 1
  fi

  cp "$work/export/LICENSE" "$work/export/NOTICE" "$work/export/rustfmt.toml" "$work/export/$crate/"
  rm -rf "${vendor:?}/$name"
  mv "$work/export/$crate" "$vendor/$name"
  echo "vendored $name at $rev"
done
