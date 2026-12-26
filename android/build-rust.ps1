# Builds libiris_android_core.so for phones and for the emulator, on Windows.
# Needs the NDK (ANDROID_NDK_HOME, or the newest one in the SDK) and
# `rustup target add aarch64-linux-android x86_64-linux-android`.
$ErrorActionPreference = 'Stop'

$crate = Join-Path $PSScriptRoot '../crates/iris-android-core'
$libs = Join-Path $PSScriptRoot 'app/src/main/jniLibs'
$api = 26

$ndk = $env:ANDROID_NDK_HOME
if (-not $ndk) {
    $sdk = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { "$env:LOCALAPPDATA/Android/Sdk" }
    $ndk = (Get-ChildItem "$sdk/ndk" -Directory | Sort-Object { [version]$_.Name } | Select-Object -Last 1).FullName
}
$bin = Join-Path $ndk 'toolchains/llvm/prebuilt/windows-x86_64/bin'
if (-not (Test-Path "$bin/llvm-ar.exe")) { throw "No NDK at $ndk" }

$abis = [ordered]@{ 'aarch64-linux-android' = 'arm64-v8a'; 'x86_64-linux-android' = 'x86_64' }
foreach ($target in $abis.Keys) {
    $name = $target -replace '-', '_'
    $clang = "$bin/$target$api-clang.cmd"
    Set-Item "env:CC_$name" $clang
    Set-Item "env:AR_$name" "$bin/llvm-ar.exe"
    Set-Item "env:CARGO_TARGET_$($name.ToUpper())_LINKER" $clang
}

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "$crate/target" }
cargo build --manifest-path "$crate/Cargo.toml" --target-dir $targetDir --release --locked `
    --target aarch64-linux-android --target x86_64-linux-android
if ($LASTEXITCODE -ne 0) { throw "cargo failed with exit code $LASTEXITCODE" }

foreach ($target in $abis.Keys) {
    $directory = New-Item -ItemType Directory -Force "$libs/$($abis[$target])"
    Copy-Item "$targetDir/$target/release/libiris_android_core.so" $directory
}
