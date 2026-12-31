<div align="center">

<img src="docs/assets/logo.png" width="128" alt="">

# Iris

**Use your Windows PC or Mac from another computer, or from your Android phone or tablet.**

[![Latest release](https://img.shields.io/github/v/release/eitchtee/iris)](https://github.com/eitchtee/iris/releases/latest)
[![MIT license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![macOS Apple silicon, Windows x64 and Android 8+](https://img.shields.io/badge/platforms-macOS%20Apple%20silicon%20%7C%20Windows%20x64%20%7C%20Android%208%2B-lightgrey)](#download)

[Download](#download) •
[Features](#what-you-can-do) •
[Screenshots](#screenshots) •
[Get started](#get-started) •
[Privacy](#private-by-design) •
[Learn more](#learn-more)

</div>

Iris is a free, open-source remote desktop app for Windows and Mac. Open your office PC from the
laptop on your sofa, play a game that's running in another room, or grab a file you left on the
desktop at home.

It works over your home or office network. To reach your computers from elsewhere, use it with
[Tailscale](https://tailscale.com). There's no account to create, and your screen never passes
through an Iris server, because there aren't any.

## What you can do

- **Work as if you were sitting there.** See the other computer's screen, hear its sound and use
  shortcuts like Alt+Tab on it. Copy text or an image on one computer and paste it on the other.
- **Mix Windows and Mac.** Control either one from the other. Iris can swap Ctrl and Cmd, so copy and
  paste stay under the same fingers.
- **Play your games.** Iris streams at up to 120 frames a second and switches to Game Mode by itself
  when a game takes over the mouse. You can also use your controller with a
  [Windows PC](docs/FEATURES.md#sound-clipboard-and-files).
- **Connect from Android.** Control your computers from a phone or tablet, with an on-screen gamepad
  for games.
- **Use your phone as a remote.** A trackpad, media keys and a keyboard, for when you can see the
  computer's screen yourself.
- **Move files.** Browse the other computer's folders, then upload or download what you need.
- **Use all your monitors.** Switch between them, or let the picture follow your cursor.
- **Wake a sleeping computer.** If it's on the same network and has Wake-on-LAN turned on, you can
  start it from Iris.
- **Check on a room.** With your permission on that computer, Iris can show its webcams and play its
  microphone.

See [everything Iris can do](docs/FEATURES.md).

## Screenshots

<table>
  <tr>
    <td width="50%" align="center"><img alt="The Devices page, with a card for each saved computer and one found nearby" src="docs/assets/screenshot-devices.png" /><br><sub>Your computers in one place</sub></td>
    <td width="50%" align="center"><img alt="The Share page, with the device ID, sharing options and three trusted devices" src="docs/assets/screenshot-share.png" /><br><sub>You choose who can connect</sub></td>
  </tr>
</table>

## Private by design

- **You approve every device.** Nobody gets in until someone at the computer says yes, and you can
  remove or block a device at any time.
- **Everything you send is encrypted.** That covers your screen, sound, keystrokes and files.
- **You can see who's connected.** A window on the shared computer shows who is there and lets you
  limit what they can do. They can't control that window remotely.
- **Your desk can stay private.** Turn on the privacy screen to black out the computer's own monitors
  and block its mouse and keyboard while you use it from afar.

## Download

| Your device | Download |
| --- | --- |
| Windows, 64-bit (x64) | [Installer](https://github.com/eitchtee/iris/releases/latest/download/Iris-windows-x86_64.msi) or [portable app](https://github.com/eitchtee/iris/releases/latest/download/Iris-windows-x86_64.exe) |
| Mac with Apple silicon, macOS 13 or newer | [Disk image](https://github.com/eitchtee/iris/releases/latest/download/Iris-macos-arm64.dmg) |
| Android 8 or newer, 64-bit ARM | [APK](https://github.com/eitchtee/iris/releases/latest/download/Iris-android-arm64.apk) |

Your system may warn you the first time, because Iris isn't signed with a Microsoft or Apple
certificate and isn't on Google Play:

- **Windows:** choose **More info** > **Run anyway**.
- **Mac:** drag Iris to Applications and open it, then allow it in **System Settings** >
  **Privacy & Security**.
- **Android:** allow installs from the app you used to open the file.

On Windows and Mac, Iris can update itself. On Android, download the new version and install it the
same way.

## Get started

1. **Share.** On the computer you want to control, open **Share** and click **Start sharing**. A Mac
   first asks for permission to share its screen and be controlled. Iris shows you what's missing.
2. **Connect.** On your other device, pick that computer from the list or type its address.
3. **Approve.** Check that the device ID matches, then approve the request on the first computer.

You only approve a device once. Closing the window keeps Iris running in the system tray or menu bar,
so you can still connect later. To stop, click **Stop sharing** or quit Iris from its icon there.

Want to get past the lock screen too? Read about Remote Unlock for
[Windows](docs/WINDOWS_UNLOCK.md) or [Mac](docs/MACOS_UNLOCK.md) (experimental) before you turn it on,
because it gives your approved devices more access.

## Learn more

- [All features and settings](docs/FEATURES.md), including updates and uninstalling
- [Build Iris or contribute](docs/DEVELOPMENT.md)
- [Report a problem or suggest an idea](https://github.com/eitchtee/iris/issues)

## Credits and license

Iris is free under the [MIT license](LICENSE). Its screen capture started as
[`tembo/voxl`](https://github.com/tembo/voxl), which keeps
[its own MIT license](crates/iris-voxl/LICENSE). The interface uses [`gpui`](https://www.gpui.rs), from
the makers of [Zed](https://zed.dev), with a renderer under the
[Apache License 2.0](vendor/gpui_renderer_d3d11/LICENSE-APACHE).
