#!/usr/bin/env bash
# rust-engine — Mochy Music's Rust audio engine (GPL-3.0)
#
# Builds libmochy_engine.so for arm64-v8a and refreshes the Kotlin bindings.
# Part of Mochy Music (https://github.com/realidkroo/Mochy-Music).
#
# Requirements:
#   rustup target add aarch64-linux-android
#   cargo install cargo-ndk
#   ANDROID_NDK_HOME pointing at NDK 27.0.12077973 (the version the app uses)

set -euo pipefail
cd "$(dirname "$0")"

: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to your NDK (27.0.12077973)}"
command -v cargo-ndk >/dev/null || { echo "cargo-ndk missing: cargo install cargo-ndk" >&2; exit 1; }

echo "==> building arm64-v8a release library"
cargo ndk -t arm64-v8a build --release

echo "==> regenerating the Kotlin bindings"
cargo build
cargo run --bin uniffi-bindgen -- generate \
    --library target/debug/libmochy_engine.so \
    --language kotlin \
    --out-dir generated/kotlin \
    --config uniffi.toml

echo
echo "library:   target/aarch64-linux-android/release/libmochy_engine.so"
echo "bindings:  generated/kotlin/com/mochyy/mochymusic/rust/mochy_engine.kt"
echo
echo "stage-2 wiring: copy both into the app (see README.md, 'Gradle integration')"
