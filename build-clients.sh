#!/usr/bin/env bash
# Builds release clients for macOS (Apple Silicon and Intel) and Windows, and
# puts them where the server looks for client builds, under the names it
# expects. Run on macOS.
#
#   ./build-clients.sh [destination]     destination defaults to ./builds
#
# One-time setup:  brew install mingw-w64
set -euo pipefail
cd "$(dirname "$0")"
dest="${1:-builds}"

# Rust target, the platform name the server and clients use, executable suffix.
builds=(
    "aarch64-apple-darwin    macos-aarch64   "
    "x86_64-apple-darwin     macos-x86_64    "
    "x86_64-pc-windows-gnu   windows-x86_64  .exe"
)

if ! command -v x86_64-w64-mingw32-gcc >/dev/null; then
    echo "error: the MinGW-w64 toolchain is missing; run: brew install mingw-w64" >&2
    exit 1
fi

mkdir -p "$dest"
for build in "${builds[@]}"; do
    read -r target platform suffix <<<"$build"
    echo "==> $platform ($target)"
    rustup target add "$target" >/dev/null 2>&1
    cargo build --release --package modman-client --target "$target"
    # Copy under a temporary name and rename, so the server never offers a
    # half-written file.
    out="$dest/modman-client-$platform$suffix"
    cp "target/$target/release/modman-client$suffix" "$out.part"
    mv "$out.part" "$out"
done

echo
ls -lh "$dest"/modman-client-*
