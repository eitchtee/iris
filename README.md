<div align="center">

<img src="docs/assets/logo.png" width="96" alt="">

# Iris

Native remote desktop for macOS and Windows — work and gaming in one Rust app, with a client for
Android.

[![Latest release](https://img.shields.io/github/v/release/eitchtee/iris)](https://github.com/eitchtee/iris/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/eitchtee/iris/ci.yml?branch=main&label=CI)](https://github.com/eitchtee/iris/actions/workflows/ci.yml)
[![MIT license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![macOS Apple silicon, Windows x64 and Android 8+](https://img.shields.io/badge/platforms-macOS%20Apple%20silicon%20%7C%20Windows%20x64%20%7C%20Android%208%2B-lightgrey)](#download-and-install)

</div>

Iris lets you use one computer from another, over your LAN or
[Tailscale](https://tailscale.com). The two connect directly: there is no account and no relay
server. The same app shares a computer and connects to others. Phones and tablets with Android connect
to computers, but are not shared themselves.

The interface is built with [`gpui`](https://www.gpui.rs), and video goes through each system's own
GPU pipeline: DXGI Desktop Duplication and Media Foundation on Windows, ScreenCaptureKit and
VideoToolbox on macOS. The default build needs no FFmpeg, x264 or other C libraries.

## Screenshots

![The Devices page, with a card for each saved device](docs/assets/screenshot-devices.png)

![The Share page, with the device ID and the trusted devices](docs/assets/screenshot-share.png)

## Features

### Video and network

| | |
| --- | --- |
| **Hardware video** | H.264 and HEVC (H.265). Hosts keep pictures on the GPU from capture to encoder, using NVENC, AMF or Quick Sync through Media Foundation on Windows, and VideoToolbox on macOS |
| **Codec** | `Auto`, `H.264` or `HEVC` for each host. HEVC needs hardware for it on both computers |
| **Sharpness** | `Balanced`, `Sharp` or `Native` for each host, from fastest to full resolution |
| **Frame rate** | `Auto`, which follows the refresh rate of the host's display from 60 up to 120, or at most 30, 60, 90 or 120 pictures a second for each host |
| **Bitrate limit** | `Auto`, or 5 to 100 Mbit/s for each host: more keeps fast motion sharp, less saves data |
| **Match client resolution** | For each host, gives all its displays the resolution closest to your window or screen, without black bars. They get their own back when you turn this off or disconnect |
| **Transport** | Video, sound and mouse movement use QUIC (UDP) where the network allows it, and fall back to TCP. Both use the same port number, 7890 by default. Choose `Auto`, `QUIC` or `TCP` for each host |
| **Multiple monitors** | Switch between the host's displays during a session, or let the stream follow the cursor or the active window |
| **Screenshots and recordings** | Save the picture as PNG, or record the video as MP4 without encoding it again. Both are in the options of a session, and go to an `Iris` folder in your pictures and videos. Recordings have no sound |

### Input

| | |
| --- | --- |
| **Game Mode** | Pointer lock, raw mouse movement and physical key codes (HID). It turns on and off by itself as games on the host take and release the mouse |
| **Hotkey capture** | Alt+Tab, Cmd+Space and other system shortcuts go to the host. Ctrl+Alt+Shift+G gives them back |
| **Swap Ctrl & Cmd/Win** | For each host, so that Ctrl+C on Windows copies on a Mac, and the other way round |
| **View-only mode** | Watch without sending any input, until you turn it off or the session ends |
| **Host actions** | Lock the host, open its Task Manager or Activity Monitor, or restart it |
| **Local cursor** | Your own cursor takes the shape of the host's, so it moves without waiting for the network |

### Sound, clipboard and files

| | |
| --- | --- |
| **Sound** | Hear the host, mute its speakers meanwhile, or mute it on your side |
| **Microphone** | Send yours to the host, off until you turn it on in each session. For programs there to record it, the host needs a virtual audio cable: [VB-CABLE](https://vb-audio.com/Cable/) on Windows, or [BlackHole](https://github.com/ExistentialAudio/BlackHole) on macOS. Choose the cable as the microphone in those programs. Without one, the switch is disabled. After installing it, reconnect |
| **Camera & Mic** | Watch all webcams of a host and listen to its microphone in a window of their own, from the ⋮ menu of a saved device. Off until you turn on "Allow camera & microphone monitoring" under Share on the host, which shows you who is watching and lets you disconnect them |
| **Clipboard** | Text and images, in both directions |
| **Gamepads** | Up to four, as Xbox 360 gamepads on Windows hosts that have the [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) driver, from controllers on Windows, macOS and Android. Windows and Android clients also pass on rumble |
| **Virtual gamepad** | On Android, an Xbox gamepad on the screen for hosts with gamepads. Its button in the toolbar shows it, and size and opacity are kept for each host |
| **File transfer** | Browse the host's drives and folders, and upload and download |

### Security

| | |
| --- | --- |
| **Encryption** | TLS. Clients pin the host's certificate the first time they connect |
| **Pairing** | Each device has an Ed25519 identity, which someone at the host approves once. **Revoke** removes a device; **Block** also refuses it from then on, until you **Unblock** it |
| **Session monitor** | A window on the host shows who is connected and controls what they may do. Remote input cannot reach it, and it minimizes when it loses focus |
| **Remote Unlock** | An optional service that reaches the lock screen, and UAC prompts on [Windows](docs/WINDOWS_UNLOCK.md). It accepts connections only while Iris is open. On [macOS](docs/MACOS_UNLOCK.md) it is still experimental |

### Everyday use

| | |
| --- | --- |
| **Discovery** | Finds hosts over mDNS and Tailscale, and tries a host's other addresses when one stops answering |
| **Wake-on-LAN** | Wakes a saved host from its menu, on the same local network. The host needs Wake-on-LAN turned on |
| **Start on login** | Starts in the system tray or the menu bar |
| **Start minimized to tray** | Does the same whenever you open Iris |
| **Keep screen awake** | For each host, on your computer, the host or both |
| **Privacy screen** | Blacks out the host's own displays during a session, while you still see its desktop |
| **Updates** | Installs new versions from GitHub Releases, after checking their SHA-256 |

## Download and install

Get the [latest release](https://github.com/eitchtee/iris/releases/latest):

| System | File | |
| --- | --- | --- |
| Windows x64 | `Iris-windows-x86_64.msi` | Installs for all users and adds Iris to the Start menu |
| Windows x64 | `Iris-windows-x86_64.exe` | Portable: runs from anywhere |
| macOS 13 or newer, Apple silicon | `Iris-macos-arm64.dmg` | Open it and drag Iris to Applications |
| Android 8 or newer, 64-bit ARM | `Iris-android-arm64.apk` | Client for phones and tablets. Open it on the device to install it |

**Windows:** the files are not signed, so SmartScreen may warn. Choose **More info** > **Run anyway**.

**macOS:** Iris is not notarized, so Gatekeeper blocks it the first time. Allow it in
**System Settings** > **Privacy & Security**.

**Android:** Iris is not on Google Play, so Android asks you to allow installs from the app that opens
the file. Install newer versions the same way; the app does not update itself.

### Automatic updates

Iris looks for a newer release when it starts, and **Settings** > **Updates** installs it and opens Iris again. Turn off
**Check for updates automatically** there to look only when you ask.

If Iris was installed with the `.msi`, Windows asks for administrator rights once, while Iris is still open. With
**Remote Unlock** on, you can confirm that from a connected device too. The device is disconnected while the update
installs, and can connect again when Iris has opened. If nobody confirms, Iris stays open as it is.

### Uninstalling on Windows

Turn off **Remote Unlock** under **Share** first if you use it, because uninstalling Iris leaves that
service behind. Your settings and pairings stay in `%APPDATA%\Iris`.

## Quick start

1. **Share.** On the computer to control, open **Share** and click **Start sharing**. On
   macOS, first allow Iris under Screen Recording and Accessibility; the page shows what is missing.
2. **Connect.** On the other computer, pick it from the list or enter its address.
3. **Approve.** Compare the device ID, then approve the request on the first computer.

Closing the main window leaves Iris, and sharing, running in the system tray or the menu bar. Quit
from the menu of that icon. **Stop sharing** ends sharing; otherwise it resumes the next time Iris
opens.

To also reach the lock screen, approve your devices, then turn on **Remote Unlock** under
**Share**. Read the guide for [Windows](docs/WINDOWS_UNLOCK.md) or
[macOS](docs/MACOS_UNLOCK.md) first: the service gives paired devices more access.

## Build from source

You need Rust 1.101 or newer, and:

- **Windows:** the Visual Studio Build Tools with "Desktop development with C++"
- **macOS:** Xcode, opened once so that it can finish setting up

```sh
cargo run --release -p iris-app
```

The Android app has [its own instructions](android/README.md).

Before sending a change:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

## Workspace architecture

| Crate | What it does |
| --- | --- |
| [`iris-app`](crates/iris-app) | The desktop app: connects to devices, shares this one, and updates itself |
| [`iris-host`](crates/iris-host) | Pairing, discovery, and the session and file server. Also a program without a window, for Remote Unlock |
| [`iris-voxl`](crates/iris-voxl) | Screen and sound capture, input injection, clipboard and encoding |
| [`iris-decode`](crates/iris-decode) | Video decoding and sound output |
| [`iris-input-capture`](crates/iris-input-capture) | Pointer lock, raw input and hotkey capture on the client |
| [`iris-proto`](crates/iris-proto) | Messages, binary frames, device identity and key codes |
| [`iris-android-core`](crates/iris-android-core) | The network side of the [Android app](android), outside of the Cargo workspace |

## Documentation and credits

- [Protocol](docs/PROTOCOL.md)
- [Remote Unlock on Windows](docs/WINDOWS_UNLOCK.md)
- [Remote Unlock on macOS](docs/MACOS_UNLOCK.md)

The capture and encoding engine started as [`tembo/voxl`](https://github.com/tembo/voxl);
[`UPSTREAM.md`](crates/iris-voxl/UPSTREAM.md) lists what Iris changed. The interface uses
[`gpui`](https://www.gpui.rs), from the makers of [Zed](https://zed.dev). Its Direct3D renderer is in
[`vendor`](vendor/gpui_renderer_d3d11) with a [small change](vendor/gpui_renderer_d3d11/UPSTREAM.md).

## License

[MIT](LICENSE). The code from voxl keeps [its own MIT license](crates/iris-voxl/LICENSE). GPUI's renderer is
under the [Apache License 2.0](vendor/gpui_renderer_d3d11/LICENSE-APACHE).
