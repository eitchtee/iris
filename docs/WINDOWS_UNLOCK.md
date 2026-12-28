# Remote unlock on Windows

Windows shows the lock screen, the sign-in screen and UAC prompts on a separate *secure desktop*.
Programs of a normal user can neither see it nor type on it, and Ctrl+Alt+Del can't be sent as
ordinary keys. So while Iris shares the screen from the app, clients get no picture of these
screens. `IrisHostService` runs the host as `LocalSystem` instead, which may do all of it.

## Install

1. In Iris, open **Share**, start sharing, and approve each device that should be able
   to connect.
2. On the same page, turn on **Remote Unlock** and confirm the UAC prompt.

Iris stops sharing, because the service takes over the port, and copies itself to
`%ProgramFiles%\Iris`. It does not need any other file.

The service gets a copy of the app's identity, certificate and paired clients. It has no window of
its own, so the app, open or in the tray, asks about new devices for it, and shows who is connected
and what they may do.

**The service accepts connections only while Iris is open**, in a window or in the tray. Opening Iris
starts sharing, and quitting it ends every session and refuses all clients. After a restart, nobody can
connect until someone has signed in and opened Iris. Locking Windows, UAC prompts and closing the
window to the tray don't quit Iris, so clients stay connected through them.

**Revoke** in the app also revokes a client in the service and ends its sessions. If the service is
stopped or can't be reached, the app warns that the client may still connect to it. Then turn
**Remote Unlock** off and on again, which gives the service the app's list. **Block**, which
also refuses the client from then on without asking, and **Unblock** work the same way.

While the service runs, the app does not share by itself and shows **Sharing via the Remote
Unlock service**. **Stop sharing** pauses the service until you click **Start sharing** or open Iris again.
Updating an installed Iris from its settings replaces the service too, with the same UAC prompt.
When you start a version of Iris other than the one the service runs, it asks once with a UAC prompt
to replace it, and takes over the app's identity and paired clients again. If you decline, **Update**
under **Share** does the same later.

Turning off **Remote Unlock** removes the service. It keeps `%ProgramData%\Iris` and the
`SoftwareSASGeneration` policy, which other programs may rely on.

### From a command line

As administrator, with your own account's folder:

```powershell
iris-app.exe --install-service --import-pairings-from "$env:APPDATA\Iris"
iris-app.exe --uninstall-service
```

In a source checkout, `scripts\windows\install-service.ps1` installs a separately built
`iris-host.exe` and can give it another port with `-Port`.

## How it works

```text
session 0                          console session (monitor and keyboard)
iris-host --service  ──starts──▶   iris-host --worker     both as LocalSystem
        ▲                                  │
        └────── Ctrl+Alt+Del event ────────┘
```

- **Service.** Services run in session 0, which has no screen. Once a second the service looks up
  the console session with `WTSGetActiveConsoleSessionId`. It copies its own token, moves the copy
  to that session with `SetTokenInformation(TokenSessionId)`, and starts a worker there. It starts
  another when the console session changes or the worker ends.
- **Worker.** The normal Iris host. The service holds the other end of its standard input; when
  that closes, the worker ends its sessions, releases held keys and stops.
- **Following the desktop.** The threads that capture and inject input compare their desktop with
  the one from `OpenInputDesktop`, and move with `SetThreadDesktop` when it is another one. Capture
  then starts over with Desktop Duplication, or GDI until that works.
- **Desktop state.** Twice a second, sessions check the input desktop's name and whether the
  session is locked, and send clients `desktop_state_changed`. A host that isn't `LocalSystem`
  reports `unknown` while the secure desktop is up.
- **Ctrl+Alt+Del.** Windows takes it from services through `SendSAS` in `sas.dll`, if the
  `SoftwareSASGeneration` policy allows it (1 or 3). The worker signals the event
  `Global\IrisHostSendSas` and the service makes the call.

- **The app.** The worker listens on a loopback port and writes that and a random token to
  `%ProgramData%\Iris\control_ipc.json`. Besides `LocalSystem` and administrators, only the user who
  is signed in to the worker's session can read that file. The app connects with the token, answers
  pairing requests, controls sessions, and names its own windows that remote input must not reach.
  The worker starts paused and shares once a connected app tells it to. It pauses again when the app
  says so, or 1.5 seconds after the last app has disconnected without a word.

Only the console session is shared, not Remote Desktop sessions.

## Security

- **A paired client has full control of the computer** while Iris is open. It
  still needs a Windows password to unlock, but it can approve UAC prompts of a signed-in
  administrator. Import only clients you trust that far.
- **The user who is signed in can approve new clients without administrator rights**, and so can
  every program that this user runs. Do not install the service on a computer whose users must not
  become administrators.
- The program is copied to `%ProgramFiles%\Iris`, and the service must not run from a folder that
  normal users can write to: whoever replaces the file becomes `LocalSystem`.
- `%ProgramData%\Iris` holds the private key and the pairings. The installer gives access only to
  `LocalSystem` and administrators, and refuses a folder it did not make. The service does not
  start without the folder.
- Clients can read and add files as `LocalSystem`. `--files-root`
  limits them to one folder.
- Never install the service with `--auto-approve-pairing`.
- The installer sets `SoftwareSASGeneration` to 3, which lets every service and accessibility program
  send Ctrl+Alt+Del, not only Iris. A group policy from your organization can override it.
- The firewall rules cover this program and port, TCP and UDP, on private and domain networks only.

## Problems

`%ProgramData%\Iris\host.log` has the messages of the service and the worker.

| Message | Meaning |
| --- | --- |
| `cannot listen on …` | Another program has the port, usually the Iris app. |
| `Sharing is paused on this host` | Iris is not open, or sharing was stopped in it. |
| `refused to pair with …` | The client isn't paired, and the Iris app was not running to ask in. |
| `the app cannot control this host: …` | The app cannot start sharing, so nobody can connect. |
| `the SoftwareSASGeneration policy does not let services send it` | A group policy turned it off. |
