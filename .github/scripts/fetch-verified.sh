#!/bin/sh
# Downloads a .tar.gz, checks its SHA-256, and only then unpacks it.
#
# Usage: fetch-verified.sh <url> <sha256> <dest-dir>
#
# CI pins every tool it downloads by checksum, so a replaced or tampered
# release asset fails the job instead of running. Take the checksum from the
# publisher where there is one (GitHub shows a digest for each release asset),
# and compute it yourself from the downloaded file before pinning it.
set -eu

if [ $# -ne 3 ]; then
  echo "usage: $0 <url> <sha256> <dest-dir>" >&2
  exit 2
fi
url=$1
expected=$2
dest=$3

archive=$(mktemp)
trap 'rm -f "$archive"' EXIT
curl -fsSL --retry 3 -o "$archive" "$url"
actual=$(sha256sum "$archive" | cut -d' ' -f1)
if [ "$actual" != "$expected" ]; then
  echo "checksum mismatch for $url" >&2
  echo "  expected $expected" >&2
  echo "  got      $actual" >&2
  exit 1
fi
mkdir -p "$dest"
tar xz -C "$dest" -f "$archive"
