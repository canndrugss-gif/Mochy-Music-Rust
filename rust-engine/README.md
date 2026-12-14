# rust-engine — Mochy Music's Rust audio engine

Mochy Music is free software under the **GNU GPL-3.0**
(<https://www.gnu.org/licenses/gpl-3.0.html>). This crate is part of
**Mochy Music** by realidkroo (<https://github.com/realidkroo/Mochy-Music>),
a fork of ViviMusic built on Metrolist — their credit stays.

A Rust re-implementation of Mochy's heavy audio path. The goal is playback
that uses less RAM, fewer CPU cycles and less battery on `arm64-v8a`
phones, by moving PCM work out of the JVM:

| component | Rust crate | replaces (Kotlin/JVM) |
| --- | --- | --- |
| decoder | `symphonia` | MediaCodec/ffmpeg decode of local + cached files |
| resampler | `rubato` | `SonicAudioProcessor` / `recognition/AudioResampler` |
| crossmix mixer | `ringbuf` | `CrossmixTransitionAudioProcessor` + `CrossmixClockSink` |
| DSP / EQ | `biquad` (state) + RBJ port of `BiquadFilter.kt` | `CustomEqualizerAudioProcessor`, bass boost, preamp |
| stream fetcher + cache | `ureq` (rustls/`ring`) | OkHttp/Ktor fetch + pre-buffer on the engine path |
| output | AAudio C API via `dlopen` | `DefaultAudioSink` → `AudioTrack` |

The Kotlin app keeps: all Compose UI, Media3 **MediaSession** (notifications,
lockscreen, Bluetooth, Android Auto), and the existing native `libmochypass`
USB DAC / exclusive output. Nothing user-facing is rewritten.

## Layout

```
rust-engine/
├── Cargo.toml          # deps + release profile (lto, codegen-units=1, strip)
├── uniffi.toml         # kotlin binding package config
├── uniffi-bindgen.rs   # internal bindgen helper binary
└── src/
    ├── lib.rs          # uniffi scaffolding + module wiring
    ├── engine.rs       # MochyEngine facade (the API Kotlin calls)
    ├── decoder.rs      # symphonia → interleaved f32 PCM
    ├── resampler.rs    # rubato fixed-ratio streaming resampler
    ├── mixer.rs        # dual-deck ring-buffer crossmix mixer
    ├── dsp/mod.rs      # EQ chain; RBJ coefficients ported from BiquadFilter.kt
    ├── fetcher.rs      # ureq stream fetch + rustls(ring) TLS
    ├── cache.rs        # size-capped LRU disk cache for pre-buffered streams
    └── output.rs       # AAudio C API via dlopen (low-latency callback output)
```

## Building

Requirements: a Rust toolchain (`rustup`), the Android NDK
(`27.0.12077973`, the version the app already uses), and `cargo-ndk`:

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk
```

Host check (fast, no NDK needed — also used to generate bindings):

```bash
cargo check
cargo test              # includes the biquad-vs-Kotlin parity test
```

Android library for `arm64-v8a`:

```bash
cargo ndk -t arm64-v8a build --release
# → target/aarch64-linux-android/release/libmochy_engine.so
```

Generating the Kotlin bindings (uniffi proc-macro mode; the helper binary is
pinned to the same uniffi version as the crate):

```bash
cargo build                       # host build, produces target/debug/libmochy_engine.so
cargo run --bin uniffi-bindgen -- generate \
    --library target/debug/libmochy_engine.so \
    --language kotlin \
    --out-dir generated/kotlin
# → generated/kotlin/com/mochyy/mochymusic/rust/mochy_engine.kt
```

## Gradle integration (stage 2 — wired)

The app now ships the engine and calls it from `MusicService`:

1. `app/src/main/kotlin/com/mochyy/mochymusic/rust/mochy_engine.kt` — the generated
   uniffi bindings (talk to the library through JNA direct mapping; `jna:5.16.0@aar`).
2. `app/src/main/jniLibs/arm64-v8a/libmochy_engine.so` — the prebuilt release library,
   committed like a source file so a normal build needs no Rust toolchain.
   Rebuild + resync both after changing the engine with `./gradlew :app:rustEngineSync`
   (needs `cargo-ndk` + the NDK; the individual tasks are `rustEngineBuild`,
   `rustEngineBindings`, `rustEngineSync`).
3. `playback/rust/RustAudioBridge.kt` — owns the engine for `MusicService`: creates it
   on a background thread, follows the active player (crossfades swap it), and mirrors
   deck A — open the same source the service resolved, decode + pre-buffer it in Rust,
   then play/pause/seek/stop along with Media3. Events come back through
   `EngineCallback` and land in logcat under the `RustEngine` tag.
4. The experimental **Rust audio engine** switch (Settings → Experimental, key
   `rustEngine`) turns the bridge on and off live. It is **on by default during
   phone testing** — flip the default back to `false` in `PreferenceKeys.kt` /
   `ExperimentalSettingsScreen.kt` before the final migration PR.

Stage 2 is a mirror: Media3 keeps the MediaSession, the notification and the audible
output; the engine proves the native path on real phones without changing what you
hear. Taking over the audible output (AAudio), deck B + crossmix and the EQ chain are
stage 3+.

## Notes & honest caveats

* **Opus**: symphonia 0.6 has no Opus decoder upstream. Until stage 3 adds a
  dedicated libopus binding, Opus streams keep playing through the existing
  Media3/ffmpeg path — no regression, just no Rust win yet.
* **oboe-rs**: the plan mentioned `oboe-rs`; that crate has been unmaintained
  since 2023 and needs a host cmake + full C++ build. `src/output.rs` talks
  to the same AAudio C API oboe wraps, with zero build dependencies. The
  `oboe-backend` cargo feature keeps the crate wired up for experiments.
* **AAudio** exists since Android 8.0 (API 26). Mochy's minSdk is 24: on
  Android 7 `start_output()` returns an error and playback stays on the
  Media3 sink.
* **Bass boost / EQ curves** are bit-identical with the Kotlin
  `BiquadFilter.kt` implementation (see the parity unit test), so the Compose
  response graphs and AutoEq presets remain valid.
