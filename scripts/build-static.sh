#!/usr/bin/env bash
# Build a fully-static (musl) Huginn binary with no runtime dependencies —
# drop it on any Linux x86-64 box and run, no glibc/version worries.
#
# Prereqs (one-time):
#   rustup target add x86_64-unknown-linux-musl
#   sudo apt install musl-tools            # provides musl-gcc (for tree-sitter's C)
#
# Output: dist/huginn-x86_64-linux-musl (stripped)
set -euo pipefail
cd "$(dirname "$0")/.."

TARGET=x86_64-unknown-linux-musl

if ! rustup target list --installed | grep -q "$TARGET"; then
  echo "error: rust target $TARGET not installed — run: rustup target add $TARGET" >&2
  exit 1
fi
if ! command -v musl-gcc >/dev/null; then
  echo "error: musl-gcc not found — run: sudo apt install musl-tools" >&2
  exit 1
fi

# cc-rs looks for x86_64-linux-musl-gcc by target name; point it at musl-gcc.
echo "Building static musl binary…"
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target "$TARGET"

mkdir -p dist
OUT=dist/huginn-x86_64-linux-musl
cp -f "target/$TARGET/release/huginn" "$OUT"
strip "$OUT"

echo "Done: $OUT ($(du -h "$OUT" | cut -f1))"
ldd "$OUT" 2>&1 | sed 's/^/  ldd: /' || true
