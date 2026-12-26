# Iris

Iris is a native remote desktop for macOS and Windows: an alternative to RustDesk for work and to
Moonlight for games, in one app. It is written in Rust, with a [`gpui`](https://www.gpui.rs)
interface and a capture and encoding engine vendored from
[`tembo/voxl`](https://github.com/tembo/voxl). Devices connect directly to each other, without an
account or a relay server.

## Features

| | |
| --- | --- |
| **Multiple monitors** | Switch between the host's displays without reconnecting |
| **Follow mode** | The stream moves to the display with the cursor, the active window, or whichever changed last |
| **Game mode** | Pointer lock, raw mouse movement and physical keys (HID scancodes). Starts and ends by itself when a game on the host takes or releases the mouse |
| **Hotkey capture** | Alt+Tab, Cmd+Space and other OS shortcuts go to the host; Ctrl+Alt+Shift+G gives them back |
| **Swap Ctrl & Cmd/Win** | For each host: Ctrl+C on Windows copies on a Mac as Cmd+C, and the other way round |
| **Sound** | Plays the host's sound, and can mute its speakers meanwhile |
| **Clipboard** | Text and images, in both directions |
| **File transfer** | Browse all drives and folders of the host, and upload and download anywhere on it |
| **Remote unlock** | Connecting wakes the display; unlock [Windows](docs/WINDOWS_UNLOCK.md) and [macOS](docs/MACOS_UNLOCK.md) hosts. One click on **Enable Remote Unlock** sets it up |
| **Discovery and pairing** | Finds hosts on the LAN over mDNS; each device proves an Ed25519 identity that the host approves once |
| **Hardware video** | H.264 and HEVC (H.265), encoded and decoded through Media Foundation on Windows and VideoToolbox on macOS. HEVC is used where both computers have the hardware for it, or choose the codec for each host |
| **QUIC transport** | Video, sound and mouse movement go over QUIC (UDP) where the network lets it through, and over TCP where it doesn't. Choose Auto, QUIC or TCP for each host |

Connections use TLS, and clients pin the host's certificate the first time they connect.

## Install on Windows

From the [releases](../../releases), get either:

- `Iris-windows-x86_64.msi`, which installs Iris for all users and adds it to the Start menu. A
  newer one replaces it.
- `Iris-windows-x86_64.exe`, which runs from anywhere without installing.

Neither is signed, so SmartScreen may warn: choose **More info** > **Run anyway**.

Uninstalling keeps your settings and pairings in `%APPDATA%\Iris`. It also keeps the service for
remote unlock, so click **Disable Remote Unlock** first if you want that gone too.

## Install on macOS

Open `Iris-macos-arm64.dmg` from the [releases](../../releases) and drag Iris to Applications. It
needs a Mac with Apple silicon and macOS 13 or newer. Iris is not notarized, so macOS blocks it the
first time: allow it in System Settings > Privacy & Security.

## Updates

Iris looks for a newer release when it starts, and **Settings > Updates** installs it. Turn off
**Check for updates automatically** there to look only when you ask.

## Build and run

Iris needs Rust 1.101 or newer.

**Windows:** install the Visual Studio Build Tools with "Desktop development with C++". GPU H.264
and HEVC need no other C libraries: no vcpkg, LLVM or x264.

**macOS:** install Xcode, and open it once so that it can finish setting up.

Then, on either:

```sh
cargo run --release -p iris-app
```

1. On the computer to control, open **Share this device** and click **Start sharing**. On
   macOS, allow Iris under Screen Recording and Accessibility first; the page shows what is missing.
2. On the other one, pick it from the list, or enter its address. The default port is 7890, TCP and, for
   QUIC, also UDP.
3. Compare the device ID, then approve the request on the first computer.

While sharing is on, opening Iris again resumes it. **Stop sharing** ends that.

Closing the main window leaves Iris, and sharing, running in the system tray or the menu bar. Quit
from the menu of that icon, or turn off **Close to system tray** in the settings.

To also reach the lock screen, approve your devices and then click **Enable Remote Unlock** under
**Readiness** on the same page. Iris asks for an administrator and installs the service itself.

## Crates

| Crate | What it does |
| --- | --- |
| [`iris-app`](crates/iris-app) | The desktop app: connect to devices and share this one |
| [`iris-host`](crates/iris-host) | Pairing, discovery, and the session and file server. Also a program without a window |
| [`iris-voxl`](crates/iris-voxl) | Screen capture, input injection, clipboard and encoding |
| [`iris-decode`](crates/iris-decode) | Video and audio decoding |
| [`iris-input-capture`](crates/iris-input-capture) | Pointer lock, raw input and hotkey capture on the client |
| [`iris-proto`](crates/iris-proto) | Messages, binary frames, device identity and key codes |

Before sending a change:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

## Documentation

- [Protocol](docs/PROTOCOL.md)
- [Remote unlock on Windows](docs/WINDOWS_UNLOCK.md)
- [Remote unlock on macOS](docs/MACOS_UNLOCK.md)
