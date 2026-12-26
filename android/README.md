# Iris for Android

A client for phones and tablets with Android 8 or newer. The network side is Rust, in
[`crates/iris-android-core`](../crates/iris-android-core), and everything else is Kotlin.

It needs JDK 17, the Android SDK with platform 35 and an NDK, and
`rustup target add aarch64-linux-android x86_64-linux-android`. Set `ANDROID_HOME` to the SDK.

```sh
./build-rust.sh        # On Windows: .\build-rust.ps1
./gradlew assembleDebug testDebugUnitTest
```

The first command puts the Rust library into `app/src/main/jniLibs`, which Git ignores. Run it again
after every change to the crate. The version comes from the `Cargo.toml` of the workspace.
