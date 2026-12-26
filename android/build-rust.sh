#!/usr/bin/env bash
# Builds libiris_android_core.so for phones and for the emulator, on Linux and macOS.
# With --arm64-only it leaves out the emulator, which release builds don't include.
# Needs the NDK (ANDROID_NDK_HOME, or the newest one in ANDROID_HOME) and
# `rustup target add aarch64-linux-android x86_64-linux-android`.
set -euo pipefail

android=$(cd "$(dirname "$0")" && pwd)
crate="$android/../crates/iris-android-core"
libs="$android/app/src/main/jniLibs"
api=26

abis=(aarch64-linux-android:arm64-v8a x86_64-linux-android:x86_64)
case ${1-} in
  '') ;;
  --arm64-only) abis=("${abis[0]}") ;;
  *) echo "Usage: $0 [--arm64-only]" >&2; exit 2 ;;
esac

ndk=${ANDROID_NDK_HOME:-$(printf '%s\n' "${ANDROID_HOME:?is not set}"/ndk/* | sort -V | tail -n 1)}
bin=$(echo "$ndk"/toolchains/llvm/prebuilt/*/bin)
[[ -x $bin/llvm-ar ]] || { echo "No NDK at $ndk" >&2; exit 1; }

export AR_aarch64_linux_android="$bin/llvm-ar" AR_x86_64_linux_android="$bin/llvm-ar"
export CC_aarch64_linux_android="$bin/aarch64-linux-android$api-clang"
export CC_x86_64_linux_android="$bin/x86_64-linux-android$api-clang"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$CC_x86_64_linux_android"

target_dir=${CARGO_TARGET_DIR:-$crate/target}
cargo build --manifest-path "$crate/Cargo.toml" --target-dir "$target_dir" --release --locked \
  $(printf -- '--target %s ' "${abis[@]%%:*}")

for pair in "${abis[@]}"; do
  mkdir -p "$libs/${pair#*:}"
  cp "$target_dir/${pair%%:*}/release/libiris_android_core.so" "$libs/${pair#*:}/"
done
