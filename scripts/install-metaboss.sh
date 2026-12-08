#!/usr/bin/env bash
# Installs the pinned Metaboss at .tools/bin/metaboss (PIG-204). The runbook calls that path,
# never a metaboss on PATH, so every run uses this exact build.
#
#   bash scripts/install-metaboss.sh
#
# Metaboss is built from crates.io with its own Cargo.lock (--locked), so every dependency is
# the one its release pinned, and cargo checks each crate's checksum. Its Solana crates link
# OpenSSL, and the release's macOS binary expects Homebrew's copy, so OpenSSL is built here
# from the official tarball (sha256-checked) and linked in statically. The result needs
# nothing outside .tools/. The first run takes several minutes; later runs exit at once.
set -euo pipefail

METABOSS_VERSION=0.49.0
RUST_TOOLCHAIN=1.95.0
OPENSSL_VERSION=3.5.10
# Published with the release on github.com/openssl/openssl and on openssl.org.
OPENSSL_SHA256=809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOOLS="$ROOT/.tools"
BIN="$TOOLS/bin/metaboss"
SSL="$TOOLS/openssl-$OPENSSL_VERSION"

if [[ -x "$BIN" && "$("$BIN" --version 2>/dev/null)" == "Metaboss $METABOSS_VERSION" ]]; then
  echo "metaboss $METABOSS_VERSION is already installed at .tools/bin/metaboss"
  exit 0
fi

if ! rustup toolchain list | grep -q "^$RUST_TOOLCHAIN-"; then
  echo "Rust $RUST_TOOLCHAIN is missing: rustup toolchain install $RUST_TOOLCHAIN" >&2
  exit 1
fi

if [[ ! -f "$SSL/lib/libcrypto.a" ]]; then
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  tarball="openssl-$OPENSSL_VERSION.tar.gz"
  echo "building OpenSSL $OPENSSL_VERSION into .tools/openssl-$OPENSSL_VERSION"
  curl -sSfL -o "$work/$tarball" "https://github.com/openssl/openssl/releases/download/openssl-$OPENSSL_VERSION/$tarball"
  (cd "$work" && echo "$OPENSSL_SHA256  $tarball" | shasum -a 256 -c -)
  tar -xzf "$work/$tarball" -C "$work"
  jobs="$(sysctl -n hw.ncpu 2>/dev/null || nproc)"
  (
    cd "$work/openssl-$OPENSSL_VERSION"
    ./Configure no-shared no-tests no-docs --prefix="$SSL" --libdir=lib > /dev/null
    make -j"$jobs" build_libs > /dev/null
    make install_dev > /dev/null
  )
fi

echo "building metaboss $METABOSS_VERSION with Rust $RUST_TOOLCHAIN"
OPENSSL_DIR="$SSL" OPENSSL_STATIC=1 \
  cargo "+$RUST_TOOLCHAIN" install metaboss --version "$METABOSS_VERSION" --locked --root "$TOOLS"

if command -v otool > /dev/null && otool -L "$BIN" | grep -q 'libssl\|libcrypto'; then
  echo "metaboss still links a shared OpenSSL:" >&2
  otool -L "$BIN" >&2
  exit 1
fi
"$BIN" --version
