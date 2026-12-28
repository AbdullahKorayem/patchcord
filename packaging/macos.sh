#!/bin/bash
# Makes out/Patchcord-macos.dmg from the two finished Mac builds.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
work=$(mktemp -d)
app="$work/dmg/Patchcord.app/Contents"
mkdir -p "$app/MacOS" "$app/Resources" "$work/icon.iconset" out
lipo -create -output "$app/MacOS/Patchcord" target/{aarch64,x86_64}-apple-darwin/release/Patchcord
sed "s/VERSION/$version/" packaging/Info.plist > "$app/Info.plist"
for s in 16 32 128 256; do
  sips -z $s $s assets/icon.png --out "$work/icon.iconset/icon_${s}x${s}.png" > /dev/null
  sips -z $((s*2)) $((s*2)) assets/icon.png --out "$work/icon.iconset/icon_${s}x${s}@2x.png" > /dev/null
done
iconutil -c icns "$work/icon.iconset" -o "$app/Resources/Patchcord.icns"
# Not an Apple Developer signature, only the one Apple chips need to start an app.
codesign --force --deep --sign - "$work/dmg/Patchcord.app"
codesign --verify --strict "$work/dmg/Patchcord.app"
ln -s /Applications "$work/dmg/Applications"
# hdiutil is sometimes busy for a moment.
for try in 1 2 3 4 5; do
  hdiutil create -volname Patchcord -srcfolder "$work/dmg" -format UDZO -ov out/Patchcord-macos.dmg && break
  sleep 5
done
hdiutil verify out/Patchcord-macos.dmg
