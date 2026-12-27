//! The network client of the Iris Android app. Kotlin reaches it through [`bridge`], which
//! `android/app/src/main/java/com/iris/android/core/IrisCore.kt` declares.

mod bridge;
mod client;
mod clipboard;
mod files;
mod gamepad;
mod identity;
mod messages;
mod quic;
