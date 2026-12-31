# Upstream

- Repository: <https://github.com/tembo/voxl> (`main`)
- Commit: `02d6bbc0aa933c8578194f30af9d97e98cc1f378`, 2026-12-14, version 0.4.1
- Vendored: 2026-12-25
- License: MIT, in `LICENSE`

`README.md` is upstream's and describes the standalone `voxl` program, so some of what it
mentions is not here.

## Left out

- `bench/`, `tests/file_drop.py`, `.github/`, `SECURITY.md`
- Nix files (`*.nix`, `flake.lock`) and `Cargo.lock` (the workspace has its own)
- `package.json`, `package-lock.json` and the formatter and linter configs for `web/`
- `patches/`: x264 speed patches and an Xorg patch, applied only by the Nix builds. vcpkg's x264
  doesn't have them.
- `src/main.rs`: this is a library. `iris_voxl::run` takes the same flags as the `voxl` program.

## Iris modifications

Added:

- `src/encoder_trait.rs`: the `VideoEncoder` trait, `StubEncoder`, `X264Encoder` and
  `create_encoder`. voxl's own pipeline (`src/video.rs`) still calls `src/encoder.rs` directly.
- `src/hw_encoder.rs`: Media Foundation and VideoToolbox, for H.264 and HEVC.
- `src/displays.rs`: `list_displays` for Windows and macOS.
- `src/live_capture.rs`: captures any one display and switches between them.
- `src/win/gpu.rs`: keeps Windows pictures on the GPU, from capture to encoder.
- `src/follow.rs`: which display has the cursor and the active window, and when to follow them.
- `src/live_input.rs`: injects input for both modes, on any display, and releases what is held.
- `src/live_mic.rs`: plays a client's microphone without voxl's `Hub`, until it is dropped.
- `src/camera.rs`: webcams as JPEG pictures, with Media Foundation and AVFoundation.
- `src/host_mic.rs`: records the default microphone.
- `src/gamepad.rs`: virtual Xbox 360 gamepads, through the ViGEmBus driver on Windows.
- `src/win_desktop.rs`: which Windows desktop has the input, following it, and Ctrl+Alt+Del.
- `src/cursor_shape.rs`: what the cursor looks like, and what to tell a client about it.
- `src/privacy_screen.rs`: blacks out the displays, but not what is captured from them.
- `src/local_input.rs`: blocks the mouse and keyboard at this computer, but not remote input.
- `src/clipboard.rs`, `tests/clipboard.rs`: the clipboard without voxl's `Hub`.

Changed:

- `Cargo.toml`: renamed to `iris-voxl`, joined the workspace, no default features. The
  `pulseaudio` feature is now part of `opus-audio`.
- `build.rs`: x264, libyuv, Opus and esbuild run only for the features below.
- `src/lib.rs`: modules are public. The server start-up code moved unchanged to `src/serve.rs`.
- `src/win/audio_device.rs`: split from `src/win/audio.rs`, so the microphone builds without Opus.
- `src/mic.rs`: Opus packets are ignored without `opus-audio`; PCM still works. `Queue::push` was
  split out, and `Queue::closed` added.
- `src/win/mic.rs`, `src/mac/mic.rs`: `play` ends once its queue is closed, and plays into the default
  output device without an ID.
- `src/server.rs`: the web page's routes need `web-client`.
- `src/win/capture.rs`: `Capturer::convert` needs `x264`, because it uses libyuv. `open_dup` takes
  the output to duplicate, and it and `Dup` are visible to the crate. `duplicate` was split out of it.
- `src/win/desktop.rs`, `src/mac/desktop.rs`: `read_clipboard`, `write_clipboard` and
  `clipboard_change_count` were split out of the code that talks to the `Hub`. `cursor_image` and
  `render` are visible to the crate, and `cursor_image` no longer divides by alpha, because Windows
  returns colours that aren't premultiplied.
- `src/mac/stream.rs`: `PixelBuffer` keeps macOS pictures where they were captured, up to the
  encoder. A stream that fails to start is stopped. Streams leave out the windows of
  `src/privacy_screen.rs`.
- `src/mac/capture.rs`, `src/mac/ffi.rs`: `dict_i64` is visible to the crate; more bindings.
- `src/win/input.rs`, `src/mac/input.rs`: the key tables and helpers are visible to the crate.
  `key_event` was split out of `Injector`, and `read_layout` out of `layout_map`.
- `src/win/mod.rs`: `follow_input_desktop` calls the one in `src/win_desktop.rs`, which closes what
  it opens. `src/win/input.rs`: `send` follows the input desktop when it runs as `LocalSystem`.
- `src/mac/mod.rs`: `native_scale` and `prompt_accessibility` are visible to the crate.
- `src/tls.rs`: allows a rustls deprecation newer than upstream's lock file.

## Features

None are on by default, and the default build needs no vcpkg, libclang, Node or esbuild.

| Feature | Adds | Needs |
| --- | --- | --- |
| `x264` | `encoder`, `video`, `run`, `X264Encoder` | x264 and libclang; libyuv except on macOS |
| `opus-audio` | Desktop audio, Opus microphone packets | Opus; PulseAudio on Linux |
| `web-client` | The browser client from `web/` | esbuild on `PATH` or in `ESBUILD` |

On Windows, `scripts/setup-windows-native-deps.ps1` installs what `x264` and `opus-audio` need.
On macOS: `brew install x264 opus pkgconf`.

## Updating

Diff the commit above against the new one, apply the changes here, and update this file.
