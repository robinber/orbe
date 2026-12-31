#!/bin/sh
# Build the local Finder application without installing or opening it.
set -eu
cd "$(dirname "$0")/.."
cargo build --locked --release --target-dir target -p orbe-cli --bin orbe
app=target/release/Orbe.app
mkdir -p "$app/Contents/MacOS"
install -m 755 target/release/orbe "$app/Contents/MacOS/Orbe"
install -m 644 crates/orbe-cli/Info.plist "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

identity="${ORBE_CODESIGN_IDENTITY:-}"
if [ -z "$identity" ] && security find-identity -v -p codesigning 2>/dev/null | grep -Fq '"Orbe Dev"'; then
    identity="Orbe Dev"
fi
if [ -n "$identity" ]; then
    codesign --force --sign "$identity" --timestamp=none "$app"
else
    codesign --force --sign - --timestamp=none "$app"
    printf 'Note: signed ad-hoc; create a local "Orbe Dev" codesigning certificate or set ORBE_CODESIGN_IDENTITY to keep macOS microphone and Keychain permissions across rebuilds.\n' >&2
fi
codesign --verify --strict "$app"
printf 'Built %s/%s\n' "$PWD" "$app"
