#!/usr/bin/env bash
# Builds release clients for macOS (Apple Silicon and Intel) and Windows, and
# puts them where the server looks for client builds, under the names it
# expects. Each macOS build also gets a zipped sts2-modman.app around the same
# executable, which is what the web page offers for download: an application
# starts without a terminal window. Run on macOS.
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

# Write the zipped application around the macOS executable $1 to $2. Signing
# the application changes the executable, so $1 is replaced with the signed
# one: a client must find the hosted build identical to the one it runs.
package_app() {
    local staging app
    staging="$(mktemp -d)"
    app="$staging/sts2-modman.app"
    mkdir -p "$app/Contents/MacOS"
    cp "$1" "$app/Contents/MacOS/modman-client"
    cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>sts2-modman</string>
    <key>CFBundleIdentifier</key>
    <string>fi.dento.sts2-modman</string>
    <key>CFBundleExecutable</key>
    <string>modman-client</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <!-- Menu bar only: no dock icon. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Mod files are exchanged directly with other computers, including ones on your network.</string>
</dict>
</plist>
EOF
    # Signed by nobody, which still lets macOS see that the app is intact.
    codesign --force --sign - "$app" 2>/dev/null
    cp "$app/Contents/MacOS/modman-client" "$1"
    ditto -c -k --keepParent "$app" "$2"
    rm -rf "$staging"
}

version="$(sed -n 's/^version = "\(.*\)"/\1/p' client/Cargo.toml)"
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
    if [[ $platform == macos-* ]]; then
        package_app "$out.part" "$out.app.zip.part"
        mv "$out.app.zip.part" "$out.app.zip"
    fi
    mv "$out.part" "$out"
done

echo
ls -lh "$dest"/modman-client-*
