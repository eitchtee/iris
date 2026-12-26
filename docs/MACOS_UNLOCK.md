# Remote unlock on macOS

Iris can install `iris-host`, which is inside the app, as a service that shares the Mac and its lock
screen instead of the app.

**The service accepts connections only while Iris is open**, in a window or in the menu bar. Opening
Iris starts sharing, and quitting it ends every session and refuses all devices. Locking the screen
and closing the window don't quit Iris, so devices stay connected through them. At the login window
nobody's Iris is open, so **the login window cannot be reached**, neither after a restart nor after
logging out.

> The installer and launchd jobs have not been run on a Mac yet. Try them while you can still
> reach the machine another way.

## Install

1. Open `Iris-macos-arm64.dmg` from the release and drag Iris to Applications.
2. Open Iris, start sharing, and approve each device that should be able to connect.
3. From the **⋮** menu next to **Stop sharing**, choose **Enable Remote Unlock** and enter an
   administrator's password. Iris stops sharing, because the service takes over port 7890.
4. Grant the [permissions](#permissions) to `iris-host`.
5. Lock the screen and connect from another device to check the lock screen.

The installer copies the app's identity, certificate and pairings, and clients see the same host as
before. The service has no window of its own, so the app, open or in the menu bar, asks about new
devices for it, and shows who is connected and what they may do. **Stop sharing** pauses the service
until you click **Start sharing** or open Iris again. **Revoke** in the app also revokes a device in
the service and ends its sessions. If the service is stopped or can't be reached, the app warns that
the device may still connect to it. Then click **Disable Remote Unlock** and enable it again.
**Block**, which also refuses the device from then on without asking, and **Unblock** work the same
way. Do the same after updating Iris: until then, the service keeps the old `iris-host`.

**Disable Remote Unlock** removes the service. Click it before you delete Iris.

In a source checkout, build `iris-host` too (`cargo build --release -p iris-app -p iris-host`), so
that the app finds it. `scripts/macos/install-macos-service.sh` does the same without the app.

## How it works

Both jobs run `/usr/local/bin/iris-host` and live in `/Library/LaunchAgents`:

| Job | Session type | Runs as | Covers |
| --- | --- | --- | --- |
| `com.iris.host.daemon` | `LoginWindow` | root | The login window, where it refuses everyone |
| `com.iris.host.agent` | `Aqua` | The logged-in user | The desktop and its lock screen |

Despite its name, `com.iris.host.daemon` is not in `/Library/LaunchDaemons`. launchd ignores
`LimitLoadToSessionType` there, and its jobs have no access to the screen. Such a job would also run
all the time and keep port 7890 from the user's session.

At login one job ends and the other starts. If the new one finds the port still taken, launchd tries
again after about 10 seconds.

Viewers can read files and add new ones wherever the job's user can. Add `--files-root` and a folder
to `ProgramArguments` in the plist to limit them.

They share `/Library/Application Support/Iris`: keys, pairings, the logs `login-window.log` and
`session.log`, and `control_ipc.json`, with the loopback port and token that the app connects to the
service with. A job starts paused and shares once a connected app tells it to. It pauses again when
the app says so, or 1.5 seconds after the last app has disconnected without a word. Only the
installing user and root can read it, so the service does not work in other users' sessions.

## Permissions

In System Settings > Privacy & Security, add `/usr/local/bin/iris-host` to both lists:

- **Screen & System Audio Recording** (Screen Recording on older versions), to show the screen
- **Accessibility**, to type and move the pointer

Permission for the Iris app does not cover `iris-host`. The app cannot see what `iris-host` was
granted either, so its **Share** page warns only about its own permissions and a service that is not
running. macOS ties the permission to the program's signature, so a rebuilt `iris-host` may need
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
running. Once someone unlocks the disk, macOS logs them in, and the Mac is reachable when Iris is
open. Locking the screen later is not affected.

- For a planned restart, `sudo fdesetup authrestart` unlocks the disk once, where the Mac supports it.
- From macOS 26, a Mac with Apple silicon and Remote Login on can be unlocked over SSH.
- Turning FileVault off avoids this, but leaves the disk readable to anyone who has the Mac.
