# Remote unlock on macOS

The Iris app shares a Mac only while someone is logged in and the app is open. To reach the
login window, and to keep the lock screen reachable without the app, let Iris install `iris-host`,
which is inside the app, as a service.

> The installer and launchd jobs have not been run on a Mac yet. Try them while you can still
> reach the machine another way.

## Install

1. Open `Iris-macos-arm64.dmg` from the release and drag Iris to Applications.
2. Open Iris, start sharing, and approve each device that should be able to connect.
3. Under **Readiness**, click **Enable Remote Unlock** and enter an administrator's password. Iris
   stops sharing, because the service takes over port 7890.
4. Grant the [permissions](#permissions) to `iris-host`.
5. Log out and connect from another device to check the login window.

The installer copies the app's identity, certificate and pairings, and clients see the same host as
before. The service has no window of its own, so the app, open or in the menu bar, asks about new
devices for it, and shows who is connected and what they may do. While the app is not running, the
service refuses new devices. **Revoke** in the app also revokes a device in the service and ends its
sessions. If the service is stopped or can't be reached, the app warns that the device may still
connect to it. Then click **Disable Remote Unlock** and enable it again. **Block**, which also refuses
the device from then on without asking, and **Unblock** work the same way.
Do the same after updating Iris: until then, the service keeps the old `iris-host`.

**Disable Remote Unlock** removes the service. Click it before you delete Iris.

In a source checkout, build `iris-host` too (`cargo build --release -p iris-app -p iris-host`), so
that the app finds it. `scripts/macos/install-macos-service.sh` does the same without the app.

## How it works

Both jobs run `/usr/local/bin/iris-host` and live in `/Library/LaunchAgents`:

| Job | Session type | Runs as | Covers |
| --- | --- | --- | --- |
| `com.iris.host.daemon` | `LoginWindow` | root | The login window, while nobody is logged in |
| `com.iris.host.agent` | `Aqua` | The logged-in user | The desktop and its lock screen |

Despite its name, `com.iris.host.daemon` is not in `/Library/LaunchDaemons`. launchd ignores
`LimitLoadToSessionType` there, and its jobs have no access to the screen. Such a job would also run
all the time and keep port 7890 from the user's session.

At login one job ends and the other starts, so the connection drops. If the new one finds the port
still taken, launchd tries again after about 10 seconds. Reconnect then.

Viewers can read files and add new ones wherever the job's user can, which at the login window is
root. Add `--files-root` and a folder to `ProgramArguments` in the plist to limit them.

They share `/Library/Application Support/Iris`: keys, pairings, the logs `login-window.log` and
`session.log`, and `control_ipc.json`, with the loopback port and token that the app connects to the
service with. Only the installing user and root can
read it, so the service does not work in other users' sessions.

## Permissions

In System Settings > Privacy & Security, add `/usr/local/bin/iris-host` to both lists:

- **Screen & System Audio Recording** (Screen Recording on older versions), to show the screen
- **Accessibility**, to type and move the pointer

Permission for the Iris app does not cover `iris-host`. The app cannot see what `iris-host` was
granted either, so its Readiness list shows only its own permissions and whether the service is
installed. macOS ties the permission to the program's signature, so a rebuilt `iris-host` may need
to be removed from the lists and added again.

## Unlocking

Connect and type the password. macOS has no
Ctrl+Alt+Del, so that button is not shown.

Connecting wakes the display: the host declares user activity with an `IOPMAssertion`, as `caffeinate -u` does. It turns on
a sleeping display, but cannot reach a Mac that is itself asleep. To keep one awake on power:

```sh
sudo pmset -c sleep 0
```

## FileVault

**Iris cannot unlock a Mac that has just started with FileVault on.** The password screen appears
before macOS has loaded from the encrypted disk, so neither Iris nor any other installed app is
running. Once someone unlocks the disk, macOS logs them in and Iris is reachable. Locking the screen
or logging out later is not affected.

- For a planned restart, `sudo fdesetup authrestart` unlocks the disk once, where the Mac supports it.
- From macOS 26, a Mac with Apple silicon and Remote Login on can be unlocked over SSH.
- Turning FileVault off avoids this, but leaves the disk readable to anyone who has the Mac.
