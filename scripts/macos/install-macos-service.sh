#!/bin/bash
# Keeps this Mac reachable at the login window and the lock screen. See docs/MACOS_UNLOCK.md.
# Run it again after pairing or revoking devices in the Iris app, or to update iris-host.
#
# Usage: sudo scripts/macos/install-macos-service.sh [path to iris-host]
set -euo pipefail

fail() {
    echo "error: $*" >&2
    exit 1
}

here=$(cd "$(dirname "$0")" && pwd)
# In Iris.app, the scripts are in Contents/Resources/scripts/macos.
for found in "$here/../../iris-host" "$here/../../target/release/iris-host" \
    /Applications/Iris.app/Contents/Resources/iris-host; do
    [[ ! -f $found ]] || break
done
host=${1:-$found}
data="/Library/Application Support/Iris"
agents=/Library/LaunchAgents
login_label=com.iris.host.daemon
session_label=com.iris.host.agent

[[ $(uname) == Darwin ]] || fail "this script is for macOS"
[[ $EUID -eq 0 && -n ${SUDO_USER:-} && $SUDO_USER != root ]] ||
    fail "run it with sudo from the account that uses Iris"
[[ -f $host ]] || fail "$host not found; move Iris to Applications, or run: cargo build --release -p iris-host"

uid=$(id -u "$SUDO_USER")
group=$(id -gn "$SUDO_USER")
home=$(dscl . -read "/Users/$SUDO_USER" NFSHomeDirectory | sed 's/^NFSHomeDirectory: //')
app_data="$home/Library/Application Support/Iris"

# iris-host has no window to approve devices in, so it takes over the app's identity and pairings.
for file in identity.key tls.pem trusted_clients.json; do
    [[ -f $app_data/$file ]] ||
        fail "$app_data/$file not found; open Iris, start sharing and approve a device first"
done

domain="gui/$uid"
launchctl bootout "$domain/$session_label" 2>/dev/null || true
while launchctl print "$domain/$session_label" >/dev/null 2>&1; do sleep 1; done

install -d -o root -g wheel -m 755 "$agents"
[[ -d /usr/local/bin ]] || install -d -o root -g wheel -m 755 /usr/local/bin
install -o root -g wheel -m 755 "$host" /usr/local/bin/iris-host
# Owned by the user, because the session's iris-host runs as them. Holds private keys.
install -d -o "$SUDO_USER" -g "$group" -m 700 "$data" "$data/files"
for file in identity.key tls.pem trusted_clients.json; do
    install -o "$SUDO_USER" -g "$group" -m 600 "$app_data/$file" "$data/$file"
done
# Missing until a device is blocked.
if [[ -f $app_data/blocked_clients.json ]]; then
    install -o "$SUDO_USER" -g "$group" -m 600 "$app_data/blocked_clients.json" "$data/blocked_clients.json"
else
    rm -f "$data/blocked_clients.json"
fi
for label in "$login_label" "$session_label"; do
    install -o root -g wheel -m 644 "$here/$label.plist" "$agents/$label.plist"
done

if launchctl print "$domain" >/dev/null 2>&1; then
    launchctl bootstrap "$domain" "$agents/$session_label.plist"
fi

cat <<'EOF'
Installed. macOS starts the login window's iris-host the next time the login window appears.

Now allow /usr/local/bin/iris-host in System Settings > Privacy & Security. In each list,
click +, press Cmd+Shift+G and enter the path:

  [ ] Screen & System Audio Recording ("Screen Recording" on older versions)
  [ ] Accessibility

Then restart it:

EOF
echo "  launchctl kickstart -k $domain/$session_label"
cat <<'EOF'

Permission for the Iris app does not cover iris-host, and a rebuilt iris-host may need it again.
Turn off sharing in the Iris app: both use port 7890.
EOF
