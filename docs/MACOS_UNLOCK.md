# Remote unlock on macOS

The Iris app shares a Mac only while someone is logged in and the app is open. To reach the
login window, and to keep the lock screen reachable without the app, install `iris-host` as a
service.

> The scripts and launchd jobs have not been run on a Mac yet. Try them while you can still
> reach the machine another way.

## Install

1. Open `Iris-macos-arm64.dmg` from the release and drag Iris to Applications. `iris-host` and the
   scripts are inside the app.
2. Open Iris, start sharing, and approve each device that should be able to connect.
3. Stop sharing in the app. The app and the service both use port 7890.
4. Install the service, from the account that uses Iris:

   ```sh
   sudo /Applications/Iris.app/Contents/Resources/scripts/macos/install-macos-service.sh
   ```

   From a source checkout instead:

   ```sh
   cargo build --release -p iris-host
   sudo scripts/macos/install-macos-service.sh
   ```

5. Grant the [permissions](#permissions) it lists.
6. Log out and connect from another device to check the login window.

The service has no window to approve devices in, so it refuses new ones. The installer copies the
app's identity, certificate and pairings, and clients see the same host as before. **Run it again
after you pair or revoke a device in the app**, and after updating Iris: until then, the service
keeps the old list and the old `iris-host`.

`uninstall-macos-service.sh`, in the same folder and also run with `sudo`, removes the service.
Run it before you delete Iris.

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

They share `/Library/Application Support/Iris`: keys, pairings, and the logs `login-window.log` and
`session.log`. Only the installing user and root can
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

Connect, click **Wake Display** if the picture is black, and type the password. macOS has no
Ctrl+Alt+Del, so that button is not shown.

**Wake Display** declares user activity with an `IOPMAssertion`, as `caffeinate -u` does. It turns on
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
