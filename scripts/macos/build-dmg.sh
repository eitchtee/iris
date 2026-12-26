#!/bin/bash
# Adds the icon to an app bundle, signs it, and packs it into a disk image to install it from.
#
# Usage: scripts/macos/build-dmg.sh <Iris.app> <output.dmg>
#
# Signs with the certificate in MACOS_CERT_P12_BASE64, whose password is MACOS_CERT_PASSWORD, so
# that macOS keeps the permissions of an updated app. Without one, the signature is ad hoc.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
app=$1
dmg=$2

# The programs this runs have no need for them.
p12=${MACOS_CERT_P12_BASE64:-}
p12_password=${MACOS_CERT_PASSWORD:-}
unset MACOS_CERT_P12_BASE64 MACOS_CERT_PASSWORD

work=$(mktemp -d)
mounted=$work/mounted
keychain=$work/iris-signing.keychain-db
cleanup() {
    if [[ -d $mounted ]]; then hdiutil detach -force "$mounted" >/dev/null 2>&1 || true; fi
    # Also takes it off the search list.
    if [[ -f $keychain ]]; then security delete-keychain "$keychain" || true; fi
    rm -rf "$work"
}
trap cleanup EXIT

python3 -m venv "$work/venv"
"$work/venv/bin/pip" install --quiet --disable-pip-version-check dmgbuild==2.0.0 pillow==13.0.0

"$work/venv/bin/python" "$here/build-dmg.py" "$work"
iconutil --convert icns --output "$work/AppIcon.icns" "$work/AppIcon.iconset"
mkdir -p "$app/Contents/Resources"
cp "$work/AppIcon.icns" "$app/Contents/Resources/"

if [[ -n $p12 ]]; then
    keychain_password=$(openssl rand -hex 24)
    security create-keychain -p "$keychain_password" "$keychain"
    security unlock-keychain -p "$keychain_password" "$keychain"
    # xargs takes off the quotes around the paths in the list.
    security list-keychains -d user | xargs security list-keychains -d user -s "$keychain"

    # The base64 program of macOS has refused a valid certificate.
    printf %s "$p12" | "$work/venv/bin/python" -c 'import base64, sys
sys.stdout.buffer.write(base64.b64decode("".join(sys.stdin.read().split()), validate=True))' \
        >"$work/cert.p12"
    security import "$work/cert.p12" -k "$keychain" -A -t cert -f pkcs12 -P "$p12_password"
    rm "$work/cert.p12"
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" \
        "$keychain" >/dev/null

    # Not -v, which leaves out self-signed certificates because nothing vouches for them.
    identity=$(security find-identity -p codesigning "$keychain" |
        awk '$1 == "1)" && !hash { hash = $2 } END { print hash }')
    if [[ -z $identity ]]; then
        echo "MACOS_CERT_P12_BASE64 has no identity for code signing" >&2
        exit 1
    fi

    # --deep does not look for programs in Resources.
    for target in "$app/Contents/Resources/iris-host" "$app"; do
        codesign --force --deep --sign "$identity" --keychain "$keychain" "$target"
    done
    security delete-keychain "$keychain"
else
    codesign --force --deep --sign - "$app"
fi
codesign --verify --deep --strict "$app"

"$work/venv/bin/dmgbuild" -s "$here/dmg-settings.py" -D app="$app" -D assets="$work" Iris "$dmg"

# What people install is the copy in the image, so check that one.
mkdir "$mounted"
hdiutil attach -readonly -nobrowse -mountpoint "$mounted" "$dmg" >/dev/null
codesign --verify --deep --strict "$mounted/Iris.app"
[[ $(readlink "$mounted/Applications") == /Applications ]]
hdiutil detach "$mounted" >/dev/null
