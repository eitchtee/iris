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
  `create_encoder`, where GPU encoders plug in. voxl's own pipeline (`src/video.rs`) still calls
  `src/encoder.rs` directly.
- `src/displays.rs`: `list_displays` for Windows and macOS.

Changed:

- `Cargo.toml`: renamed to `iris-voxl`, joined the workspace, no default features. The
  `pulseaudio` feature is now part of `opus-audio`.
- `build.rs`: x264, libyuv, Opus and esbuild run only for the features below.
- `src/lib.rs`: modules are public. The server start-up code moved unchanged to `src/serve.rs`.
- `src/win/audio_device.rs`: split from `src/win/audio.rs`, so the microphone builds without Opus.
- `src/mic.rs`: Opus packets are ignored without `opus-audio`; PCM still works.
- `src/server.rs`: the web page's routes need `web-client`.
- `src/win/capture.rs`: `Capturer::convert` needs `x264`, because it uses libyuv.
- `src/mac/mod.rs`: `native_scale` is visible to the crate.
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
