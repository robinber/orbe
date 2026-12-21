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
codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict "$app"
printf 'Built %s/%s\n' "$PWD" "$app"
