#!/bin/bash
# Builds release binaries and wraps them in .app bundles under dist/.
#
#   scripts/bundle.sh                 # ad-hoc signed
#   SIGN_ID="Developer ID Application: You (TEAMID)" scripts/bundle.sh
#
# Why bundle at all: macOS attaches Screen Recording / Accessibility /
# Microphone permission to the *app* that asks. Run from a terminal, that app is
# the terminal. A bundle gets its own entries in System Settings, can be started
# at login, and (host) lives in the menu bar without a Dock icon.
#
# Note on signing: an ad-hoc signature changes with every build, and macOS
# treats each one as a new app, so permissions have to be re-granted after
# rebuilding. Sign with a stable identity (SIGN_ID) to keep them.
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
SIGN_ID="${SIGN_ID:--}"
DIST=dist

cargo build --release -p opensky-host -p opensky-client

make_app() {
    local name="$1" binary="$2" bundle_id="$3" extra_keys="$4"
    local app="$DIST/$name.app"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS"
    cp "target/release/$binary" "$app/Contents/MacOS/$binary"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$name</string>
    <key>CFBundleDisplayName</key><string>$name</string>
    <key>CFBundleIdentifier</key><string>$bundle_id</string>
    <key>CFBundleExecutable</key><string>$binary</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>NSHighResolutionCapable</key><true/>
$extra_keys
</dict>
</plist>
PLIST
    codesign --force --sign "$SIGN_ID" "$app"
    echo "built $app"
}

mkdir -p "$DIST"
# Host: a menu-bar agent (no Dock icon).
make_app "OpenSky Host" opensky-host dev.opensky.host \
    "    <key>LSUIElement</key><true/>"
# Client: needs a microphone usage string for --mic.
make_app "OpenSky" opensky dev.opensky.client \
    "    <key>NSMicrophoneUsageDescription</key><string>OpenSky sends your microphone to the Mac you are controlling when you start it with --mic.</string>"

cat <<NOTE

Run the host:    open "$DIST/OpenSky Host.app"
                 (pairing details: "$DIST/OpenSky Host.app/Contents/MacOS/opensky-host" --print-pairing)
Run the client:  "$DIST/OpenSky.app/Contents/MacOS/opensky" <host>
NOTE
