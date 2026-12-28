# Where this comes from

`gpui_renderer_d3d11` 0.3.0 from crates.io, under its own Apache-2.0 license (`LICENSE-APACHE`).
`[patch.crates-io]` in the workspace's `Cargo.toml` puts it in the place of the released one.

What Iris changed, so that video doesn't have to go through main memory:

- `src/shared_images.rs` is new: images that are in a texture of another device already.
- `src/directx_atlas.rs` copies those on the GPU instead of uploading bytes.
- `src/gpui_renderer_d3d11.rs` exports both functions.

To update GPUI, put the new release here and make these changes again. The version must be the one that
`gpui_platform_windows` asks for, or Cargo leaves the patch out and warns. If GPUI ever draws surfaces on
Windows, as it does on macOS, this folder can go.
