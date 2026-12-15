// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.
//
//! The Rust audio engine of Mochy Music.
//!
//! Goal: move the heavy audio work (decoding, resampling, dual-deck crossmix,
//! DSP and low-latency output) out of the JVM so playback costs less RAM, fewer
//! CPU cycles and less battery on arm64-v8a phones, while the Kotlin side keeps
//! every user-facing feature: Jetpack Compose UI, the Media3 MediaSession
//! (notifications, lockscreen, Bluetooth/Android Auto), and the existing
//! native C++ audio pass (USB DAC / exclusive AAudio) stays untouched.
//!
//! Layout:
//! - [`engine`]: the uniffi facade (`MochyEngine`) the Kotlin app talks to
//! - [`decoder`]: symphonia-powered decoding to raw interleaved f32 PCM
//! - [`resampler`]: rubato fixed-ratio resampling to the output rate
//! - [`mixer`]: ring-buffer dual-deck mixer that performs the crossmix blend
//! - [`dsp`]: biquad equalizer, bass boost and gain, applied on the PCM buffer
//! - [`fetcher`]: power-friendly http stream fetcher (ureq + rustls/ring)
//! - [`cache`]: size-capped LRU disk cache for pre-buffered streams
//! - [`output`]: low-latency output straight to Android's AAudio (C API via
//!   dlopen; optional `oboe-backend` feature for the oboe-rs crate)
//!
//! Stage status (see docs in the repository root):
//! stage 1 = structure + compile + bindings; stage 2 wires real playback.

mod beat;
mod cache;
mod decoder;
mod dsp;
mod engine;
mod error;
mod fetcher;
mod mixer;
mod output;
mod resampler;
mod spectrum;

pub use beat::BeatAnalysis;
pub use engine::{
    AudioSource, CacheStats, Deck, EngineCallback, EqBand, FilterKind, HttpHeader, MochyEngine,
    PlayState, TrackInfo, ENGINE_VERSION,
};
pub use error::{EngineError, EngineResult};

uniffi::setup_scaffolding!("mochy_engine");
