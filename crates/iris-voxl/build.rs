use std::path::{Path, PathBuf};

fn enabled(feature: &str) -> bool {
    std::env::var_os(format!("CARGO_FEATURE_{feature}")).is_some()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let (x264, opus) = (enabled("X264"), enabled("OPUS_AUDIO"));
    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    // macOS captures NV12 (no libyuv) and gets audio from ScreenCaptureKit (no PulseAudio).
    let mut libs = Vec::new();
    if x264 {
        libs.push("x264");
        if target != "macos" {
            libs.push("libyuv");
        }
    }
    if opus {
        libs.push("opus");
        if target == "linux" {
            libs.push("libpulse-simple");
        }
    }
    let include_paths = if libs.is_empty() {
        Vec::new()
    } else if target == "windows" {
        windows_libs(&libs)
    } else {
        unix_libs(&libs)
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    if x264 {
        bind_x264(&include_paths, &out);
    }
    if enabled("WEB_CLIENT") {
        bundle_web(&out);
    }
}

fn bind_x264(include_paths: &[PathBuf], out: &Path) {
    let mut b = bindgen::Builder::default()
        .header_contents("wrap.h", "#include <stdint.h>\n#include <x264.h>\n")
        .allowlist_function("x264_.*")
        .allowlist_type("x264_.*")
        .allowlist_var("X264_.*")
        .layout_tests(false);
    for p in include_paths {
        b = b.clang_arg(format!("-I{}", p.display()));
    }
    let mut code = b.generate().expect("bindgen x264").to_string();
    // x264.h renames x264_encoder_open after the library's build number (a macro
    // bindgen can't follow); alias whichever version this x264 has.
    let open = code
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .find(|w| {
            w.strip_prefix("x264_encoder_open_")
                .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        })
        .expect("x264_encoder_open_<build> in x264.h")
        .to_string();
    code.push_str(&format!("\npub use {open} as x264_encoder_open;\n"));
    std::fs::write(out.join("x264.rs"), code).unwrap();
}

/// Links `libs` from pkg-config; returns their include paths.
fn unix_libs(libs: &[&str]) -> Vec<PathBuf> {
    let found: Vec<_> = libs
        .iter()
        .filter_map(|&l| match pkg_config::probe_library(l) {
            // libyuv's CMake install writes no libyuv.pc, so Arch's and Debian's packages
            // have none: link it from the default library path.
            Err(_) if l == "libyuv" => {
                println!("cargo:rustc-link-lib=yuv");
                None
            }
            lib => Some(lib.expect(l)),
        })
        .collect();
    // Embed library dirs so binaries run outside the build shell. The link args only reach
    // this crate's own targets, so programs that embed it get the dirs as DEP_VOXL_RPATH.
    let dirs: Vec<_> = found.iter().flat_map(|lib| &lib.link_paths).collect();
    for p in &dirs {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", p.display());
    }
    let rpath = std::env::join_paths(&dirs).expect("library dirs");
    println!("cargo:rpath={}", rpath.to_string_lossy());
    found.into_iter().flat_map(|l| l.include_paths).collect()
}

/// Links `libs` from vcpkg (see scripts/setup-windows-native-deps.ps1); returns their
/// include paths. Capture, audio and input use system DLLs.
fn windows_libs(libs: &[&str]) -> Vec<PathBuf> {
    println!("cargo:rerun-if-env-changed=VCPKGRS_TRIPLET");
    libs.iter()
        .flat_map(|lib| {
            vcpkg::Config::new()
                .find_package(lib)
                .unwrap_or_else(|e| panic!("{lib} from vcpkg: {e}"))
                .include_paths
        })
        .collect()
}

/// Bundles the TypeScript web client (web/src) into OUT_DIR/web, which the server
/// embeds. Needs esbuild on PATH (or ESBUILD).
fn bundle_web(out: &Path) {
    // npm installs esbuild on Windows as a .cmd shim.
    let default = if cfg!(windows) {
        "esbuild.cmd"
    } else {
        "esbuild"
    };
    let esbuild = std::env::var("ESBUILD").unwrap_or_else(|_| default.into());
    let status = std::process::Command::new(&esbuild)
        .args([
            "client=web/src/client/main.ts",
            "worker=web/src/worker.ts",
            "audio=web/src/worklets/audio.ts",
            "mic=web/src/worklets/mic.ts",
            "--bundle",
            "--format=iife",
            "--target=es2022",
            "--minify",
            "--log-level=warning",
        ])
        .arg(format!("--outdir={}", out.join("web").display()))
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "running {esbuild} to bundle web/src failed ({e}); install esbuild, or set ESBUILD"
            )
        });
    assert!(status.success(), "esbuild failed to bundle web/src");
    println!("cargo:rerun-if-changed=web/src");
    println!("cargo:rerun-if-env-changed=ESBUILD");
}
