#!/bin/bash
# Makes the .deb and .AppImage from target/release/Patchcord. Usage: linux.sh x64|arm64
set -euo pipefail
cd "$(dirname "$0")/.."
case "$1" in
  x64) deb=amd64 tool=x86_64 ;;
  arm64) deb=arm64 tool=aarch64 ;;
  *) echo "x64 or arm64?" >&2; exit 1 ;;
esac
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
work=$(mktemp -d)
mkdir -p out

root="$work/deb"
install -Dm755 target/release/Patchcord "$root/usr/bin/patchcord"
install -Dm644 packaging/linux.desktop "$root/usr/share/applications/patchcord.desktop"
install -Dm644 assets/icon.png "$root/usr/share/icons/hicolor/256x256/apps/patchcord.png"
install -Dm644 LICENSE "$root/usr/share/doc/patchcord/copyright"
install -Dm644 THIRD-PARTY.md "$root/usr/share/doc/patchcord/THIRD-PARTY.md"
mkdir -p "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<C
Package: patchcord
Version: $version
Architecture: $deb
Maintainer: Abdullah Korayem <104231862+AbdullahKorayem@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= 2.35), libgcc-s1, libfontconfig1
Recommends: libxkbcommon0, libxkbcommon-x11-0, xdg-desktop-portal
Section: net
Priority: optional
Homepage: https://github.com/AbdullahKorayem/patchcord
Description: Send files between two computers over an Ethernet cable
 Plug a cable between two computers, open Patchcord on both and drop files
 on the window. Works between Windows, macOS and Linux.
C
dpkg-deb --build --root-owner-group "$root" "out/Patchcord-linux-$1.deb"

dir="$work/Patchcord.AppDir"
install -Dm755 target/release/Patchcord "$dir/usr/bin/patchcord"
install -Dm644 packaging/linux.desktop "$dir/patchcord.desktop"
install -Dm644 assets/icon.png "$dir/patchcord.png"
install -Dm644 LICENSE "$dir/usr/share/doc/patchcord/LICENSE"
install -Dm644 THIRD-PARTY.md "$dir/usr/share/doc/patchcord/THIRD-PARTY.md"
ln -s usr/bin/patchcord "$dir/AppRun"
curl -fsSL --retry 3 -o "$work/tool" "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$tool.AppImage"
chmod +x "$work/tool"
ARCH=$tool APPIMAGE_EXTRACT_AND_RUN=1 "$work/tool" --no-appstream "$dir" "out/Patchcord-linux-$1.AppImage"
