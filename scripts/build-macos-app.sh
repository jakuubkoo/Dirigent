#!/usr/bin/env bash
# Builds Dirigent.app (and dirigent-<version>-arm64-macos.tar.gz holding it) from release binaries, on macOS.
#
#   scripts/build-macos-app.sh <version> <dir with dirigent + dirigent-hook> <out dir>
#
# Layout: Contents/MacOS/{dirigent,dirigent-hook} (the app finds the helper next to itself), Contents/Info.plist,
# Contents/Resources/dirigent.icns (from the SVG icon, with the margin macOS icons have; needs rsvg-convert:
# `brew install librsvg`), licenses + CHANGELOG in Contents/Resources. Ad-hoc signed (no Developer ID): a download
# needs `xattr -dr com.apple.quarantine Dirigent.app` before its first start.
set -euo pipefail
umask 022

if (($# != 3)); then
    echo "usage: build-macos-app.sh <version> <bin dir> <out dir>" >&2
    exit 2
fi
version="$1"
bins="$(cd "$2" && pwd)"
mkdir -p "$3"
out="$(cd "$3" && pwd)"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
app="$work/Dirigent.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

for b in dirigent dirigent-hook; do
    install -m 0755 "$bins/$b" "$app/Contents/MacOS/$b"
done

# The icon: the 256 viewBox widened so the tile takes ~81 % of the canvas, as macOS app icons do.
sed 's/viewBox="0 0 256 256"/viewBox="-12 -12 280 280"/' "$repo/crates/app/assets/icon/dirigent.svg" > "$work/icon.svg"
iconset="$work/dirigent.iconset"
mkdir "$iconset"
for s in 16 32 128 256 512; do
    rsvg-convert -w "$s" -h "$s" "$work/icon.svg" -o "$iconset/icon_${s}x${s}.png"
    rsvg-convert -w $((s * 2)) -h $((s * 2)) "$work/icon.svg" -o "$iconset/icon_${s}x${s}@2x.png"
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/dirigent.icns"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Dirigent</string>
    <key>CFBundleDisplayName</key><string>Dirigent</string>
    <key>CFBundleIdentifier</key><string>dev.dirigent.Dirigent</string>
    <key>CFBundleExecutable</key><string>dirigent</string>
    <key>CFBundleIconFile</key><string>dirigent</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>${version}</string>
    <key>CFBundleVersion</key><string>${version}</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>LSMinimumSystemVersion</key><string>12.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"

cp "$repo/LICENSE" "$repo/THIRD-PARTY-NOTICES.md" "$repo/CHANGELOG.md" "$app/Contents/Resources/"

# Ad-hoc: the bundle's own signature (the linker's covers only each binary), so Gatekeeper sees an intact app.
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"

name="dirigent-${version}-arm64-macos"
tar -C "$work" -czf "$out/$name.tar.gz" Dirigent.app
echo "$out/$name.tar.gz"
