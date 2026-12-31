# Features and settings

## Video and network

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

## Input

| | |
| --- | --- |
| **Game Mode** | Pointer lock, raw mouse movement and physical key codes (HID). It turns on and off by itself as games on the host take and release the mouse |
| **Hotkey capture** | Alt+Tab, Cmd+Space and other system shortcuts go to the host. Ctrl+Alt+Shift+G gives them back |
| **Swap Ctrl & Cmd/Win** | For each host, so that Ctrl+C on Windows copies on a Mac, and the other way round |
| **View-only mode** | Watch without sending any input, until you turn it off or the session ends |
| **Host actions** | Lock the host, open its Task Manager or Activity Monitor, or restart it |
| **Local cursor** | Your own cursor takes the shape of the host's, so it moves without waiting for the network |

## Sound, clipboard and files

| | |
| --- | --- |
| **Sound** | Hear the host, mute its speakers meanwhile, or mute it on your side |
| **Microphone** | Send yours to the host, off until you turn it on in each session. For programs there to record it, the host needs a virtual audio cable: [VB-CABLE](https://vb-audio.com/Cable/) on Windows, or [BlackHole](https://github.com/ExistentialAudio/BlackHole) on macOS. Choose the cable as the microphone in those programs. Without one, the switch is disabled. After installing it, reconnect |
| **Camera & Mic** | Watch all webcams of a host and listen to its microphone in a window of their own, from the camera button of a saved device. Off until you turn on "Allow camera & microphone monitoring" under Share on the host, which shows you who is watching and lets you disconnect them |
| **Remote** | On Android, a trackpad, media keys and a keyboard for a host whose screen you see anyway, or don't need to. The remote button of a saved device opens it, and nothing of the screen is sent. The phone's volume buttons change the host's volume. The host needs a version of Iris that has it too |
| **Clipboard** | Text and images, in both directions |
| **Gamepads** | Up to four, as Xbox 360 gamepads on Windows hosts that have the [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) driver, from controllers on Windows, macOS and Android. Windows and Android clients also pass on rumble |
| **Virtual gamepad** | On Android, an Xbox gamepad on the screen for hosts with gamepads. Its button in the toolbar shows it, and size and opacity are kept for each host |
| **File transfer** | Browse the host's drives and folders, and upload and download |

## Security

| | |
| --- | --- |
| **Encryption** | TLS. Clients pin the host's certificate the first time they connect |
| **Pairing** | Each device has an Ed25519 identity, which someone at the host approves once. **Revoke** removes a device; **Block** also refuses it from then on, until you **Unblock** it |
| **Session monitor** | A window on the host shows who is connected and controls what they may do. Remote input cannot reach it, and it minimizes when it loses focus |
| **Remote Unlock** | An optional service that reaches the lock screen, and UAC prompts on [Windows](WINDOWS_UNLOCK.md). It accepts connections only while Iris is open. On [macOS](MACOS_UNLOCK.md) it is still experimental |

## Everyday use

| | |
| --- | --- |
| **Discovery** | Finds hosts over mDNS and Tailscale, and tries a host's other addresses when one stops answering |
| **Wake-on-LAN** | Wakes a saved host with the power button on its card, on the same local network. The host needs Wake-on-LAN turned on |
| **Start on login** | Starts in the system tray or the menu bar |
| **Start minimized to tray** | Does the same whenever you open Iris |
| **Keep screen awake** | For each host, on your computer, the host or both |
| **Disconnect on sleep** | Sessions end when your computer goes to sleep, as when you close a laptop's lid. **Reconnect** in the window brings them back |
| **Privacy screen** | Blacks out the host's own displays and blocks its mouse and keyboard during a session, while you still see and control its desktop. Ctrl+Alt+Shift+Esc on the host's keyboard ends it |
| **Updates** | Installs new versions from GitHub Releases, after checking their SHA-256 |

## Automatic updates

Iris looks for a newer release when it starts, and **Settings** > **Updates** installs it and opens Iris again. Turn off
**Check for updates automatically** there to look only when you ask.

If Iris was installed with the `.msi`, Windows asks for administrator rights once, while Iris is still open. With
**Remote Unlock** on, you can confirm that from a connected device too. The device is disconnected while the update
installs, and can connect again when Iris has opened. If nobody confirms, Iris stays open as it is.

## Uninstalling on Windows

Turn off **Remote Unlock** under **Share** first if you use it, because uninstalling Iris leaves that
service behind. Your settings and pairings stay in `%APPDATA%\Iris`.
