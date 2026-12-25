#!/bin/bash
# Adds the icon to an app bundle, signs it, and packs it into a disk image to install it from.
#
# Usage: scripts/macos/build-dmg.sh <Iris.app> <output.dmg>
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
app=$1
dmg=$2

work=$(mktemp -d)
mounted=$work/mounted
cleanup() {
    if [[ -d $mounted ]]; then hdiutil detach -force "$mounted" >/dev/null 2>&1 || true; fi
    rm -rf "$work"
}
trap cleanup EXIT

python3 -m venv "$work/venv"
"$work/venv/bin/pip" install --quiet --disable-pip-version-check dmgbuild==2.0.0 pillow==13.0.0

"$work/venv/bin/python" "$here/build-dmg.py" "$work"
iconutil --convert icns --output "$work/AppIcon.icns" "$work/AppIcon.iconset"
mkdir -p "$app/Contents/Resources"
cp "$work/AppIcon.icns" "$app/Contents/Resources/"

codesign --force --deep --sign - "$app"

"$work/venv/bin/dmgbuild" -s "$here/dmg-settings.py" -D app="$app" -D assets="$work" Iris "$dmg"

# What people install is the copy in the image, so check that one.
mkdir "$mounted"
hdiutil attach -readonly -nobrowse -mountpoint "$mounted" "$dmg" >/dev/null
codesign --verify --deep --strict "$mounted/Iris.app"
[[ $(readlink "$mounted/Applications") == /Applications ]]
hdiutil detach "$mounted" >/dev/null
