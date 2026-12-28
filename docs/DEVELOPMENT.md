# Development

The interface is built with [`gpui`](https://www.gpui.rs), and video goes through each system's own
GPU pipeline: DXGI Desktop Duplication and Media Foundation on Windows, ScreenCaptureKit and
VideoToolbox on macOS. The default build needs no FFmpeg, x264 or other C libraries.

## Build from source

You need Rust 1.101 or newer, and:

- **Windows:** the Visual Studio Build Tools with "Desktop development with C++"
- **macOS:** Xcode, opened once so that it can finish setting up

```sh
cargo run --release -p iris-app
```

The Android app has [its own instructions](../android/README.md).

Before sending a change:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

## Workspace architecture

| Crate | What it does |
| --- | --- |
| [`iris-app`](../crates/iris-app) | The desktop app: connects to devices, shares this one, and updates itself |
| [`iris-host`](../crates/iris-host) | Pairing, discovery, and the session and file server. Also a program without a window, for Remote Unlock |
| [`iris-voxl`](../crates/iris-voxl) | Screen and sound capture, input injection, clipboard and encoding |
| [`iris-decode`](../crates/iris-decode) | Video decoding and sound output |
| [`iris-input-capture`](../crates/iris-input-capture) | Pointer lock, raw input and hotkey capture on the client |
| [`iris-proto`](../crates/iris-proto) | Messages, binary frames, device identity and key codes |
| [`iris-android-core`](../crates/iris-android-core) | The network side of the [Android app](../android), outside of the Cargo workspace |

The [protocol](PROTOCOL.md) has its own page.

The capture and encoding engine started as [`tembo/voxl`](https://github.com/tembo/voxl);
[`UPSTREAM.md`](../crates/iris-voxl/UPSTREAM.md) lists what Iris changed. The interface uses
[`gpui`](https://www.gpui.rs), from the makers of [Zed](https://zed.dev). Its Direct3D renderer is in
[`vendor`](../vendor/gpui_renderer_d3d11) with a [small change](../vendor/gpui_renderer_d3d11/UPSTREAM.md).
