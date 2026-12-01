#!/bin/sh
# Make "Music Room.app" from a built binary:
#   macos/bundle.sh target/release/music-room 0.2.24 out [portable]
# With `portable`, the app keeps its data in a folder beside itself (see portable.txt).
# The app is signed ad hoc (there's no Developer ID), so macOS asks before its first
# launch: right-click it and pick Open, or run `xattr -dr com.apple.quarantine "Music Room.app"`.
set -e

bin=$1
version=$2
out=$3
kind=$4
[ -n "$bin" ] && [ -n "$version" ] && [ -n "$out" ] || { echo "usage: $0 <binary> <version> <out dir>"; exit 1; }
here=$(cd "$(dirname "$0")" && pwd)
icon="$here/../assets/icon/icon-1024.png"
app="$out/Music Room.app"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/music-room"
chmod 755 "$app/Contents/MacOS/music-room"
# macOS wants numbers only: a nightly (0.2.34-nightly.20261110) shows as its base version.
sed "s/@VERSION@/${version%%-*}/g" "$here/Info.plist" > "$app/Contents/Info.plist"

# The Dock and Finder icon before macOS 26, at each size iconutil takes, from the 1024 px
# source.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
set=$tmp/music-room.iconset
mkdir "$set"
for spec in 16:16x16 32:16x16@2x 32:32x32 64:32x32@2x 128:128x128 256:128x128@2x 256:256x256 512:256x256@2x 512:512x512 1024:512x512@2x; do
    sips -z "${spec%%:*}" "${spec%%:*}" "$icon" --out "$set/icon_${spec#*:}.png" >/dev/null
done
iconutil -c icns "$set" -o "$app/Contents/Resources/music-room.icns"

# From macOS 26 on: the Liquid Glass icon (CFBundleIconName), drawn by the system at the size
# of the others. It takes Xcode 26's actool; without it the app keeps the icns above.
if xcrun actool "$here/AppIcon.icon" --compile "$tmp" --app-icon AppIcon --platform macosx \
    --target-device mac --minimum-deployment-target 11.0 \
    --output-partial-info-plist "$tmp/partial.plist" >/dev/null 2>&1 && [ -f "$tmp/Assets.car" ]; then
    cp "$tmp/Assets.car" "$app/Contents/Resources/Assets.car"
else
    echo "::warning::no Xcode 26 actool: no Liquid Glass icon, macOS 26 shows the icns"
fi

# Before signing: the signature seals everything in Resources.
[ "$kind" = portable ] && cp "$here/portable.txt" "$app/Contents/Resources/portable.txt"

codesign --force --sign - "$app"
echo "Made $app"
