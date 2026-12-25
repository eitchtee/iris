#!/bin/bash
# Undoes install-macos-service.sh.
#
# Usage: sudo scripts/macos/uninstall-macos-service.sh
set -euo pipefail

if [[ $(uname) != Darwin || $EUID -ne 0 || -z ${SUDO_USER:-} ]]; then
    echo "error: run it on macOS, with sudo from the account that installed the service" >&2
    exit 1
fi

launchctl bootout "gui/$(id -u "$SUDO_USER")/com.iris.host.agent" 2>/dev/null || true
rm -f /Library/LaunchAgents/com.iris.host.{daemon,agent}.plist /usr/local/bin/iris-host

cat <<'EOF'
Uninstalled. An iris-host still running at the login window or for another user ends when that
session does.

Left in place:
  - /Library/Application Support/Iris: keys, pairings and files that viewers uploaded.
    Delete it if you do not need them.
  - iris-host under Screen Recording and Accessibility in System Settings > Privacy & Security.
EOF
