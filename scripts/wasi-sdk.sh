#!/bin/sh
# Prints the path of the wasi-sdk that guest C code is built with, downloading
# it into target/toolchains on first use. Set WASI_SDK_PATH to use another one.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
version=34
if [ -n "${WASI_SDK_PATH:-}" ]; then
  sdk=$WASI_SDK_PATH
else
  arch=$(uname -m | sed 's/aarch64/arm64/')
  os=$(uname -s | tr '[:upper:]' '[:lower:]' | sed 's/darwin/macos/')
  sdk=$root/target/toolchains/wasi-sdk-$version.0-$arch-$os
fi

if [ ! -x "$sdk/bin/clang" ]; then
  archive=$(basename "$sdk").tar.gz
  # SHA-256 of each release archive, so a replaced download fails here instead
  # of running. Change them together with $version: GitHub shows a digest for
  # every release asset, and the archive's own sha256sum must agree.
  case "$archive" in
    wasi-sdk-34.0-arm64-linux.tar.gz) sha256=f7e243dff54d60bcc576e94d6166b69f410f2500ae4a9ceef34315be10e77971 ;;
    wasi-sdk-34.0-arm64-macos.tar.gz) sha256=9c59398106b417f8f14913380fdf0097a8cc0ff4af9eb3ce0065a859e88d49e9 ;;
    wasi-sdk-34.0-x86_64-linux.tar.gz) sha256=b761e3a0721dbae9c09a0059e5fdb2bf917d1b4a8a7b430fb3b5aafb0984b2c4 ;;
    wasi-sdk-34.0-x86_64-macos.tar.gz) sha256=87d27fa8adc68dee59bfbf2e22a6d34ef717c34d6bf1d8af2a56fc929d9ce0eb ;;
    *)
      echo "$0: no checksum for $archive; set WASI_SDK_PATH to an installed wasi-sdk" >&2
      exit 1
      ;;
  esac
  if command -v sha256sum >/dev/null 2>&1; then
    sha256_of() { sha256sum "$1" | cut -d' ' -f1; }
  else
    sha256_of() { shasum -a 256 "$1" | cut -d' ' -f1; }
  fi

  mkdir -p "$(dirname "$sdk")"
  download=$(mktemp)
  trap 'rm -f "$download"' EXIT
  curl -fsSL --retry 3 -o "$download" \
    "https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-$version/$archive"
  actual=$(sha256_of "$download")
  if [ "$actual" != "$sha256" ]; then
    echo "$0: checksum mismatch for $archive: expected $sha256, got $actual" >&2
    exit 1
  fi
  tar xz -C "$(dirname "$sdk")" -f "$download"
fi
echo "$sdk"
