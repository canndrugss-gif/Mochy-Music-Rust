// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! DSP chain: preamp gain, multi-band biquad equalizer and bass boost, applied
//! directly on the interleaved PCM buffer inside the mixer — before anything
//! reaches the JVM.
//!
//! The biquad coefficient math is a direct port of Mochy's Kotlin
//! `eq/audio/BiquadFilter.kt` (RBJ audio-eq-cookbook formulas, coefficients
//! normalised with a0 = 1, packed b0, b1, b2, a1, a2), so the curve the user
//! drags in the Compose equalizer UI is *exactly* the curve this engine plays,
//! and AutoEq presets keep working unchanged.
//!
//! Runtime filter state uses the `biquad` crate's Direct Form 1. Parameters
//! are shared with Kotlin through [`SharedDsp`] using a revision counter, and
//! the audio path re-reads them with a non-blocking `try_lock`, so a slider
//! drag can never block or glitch the audio callback.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use biquad::{Biquad as _, Coefficients, DirectForm1};

use crate::engine::{EqBand, FilterKind};

/// Internal representation of one EQ band.
#[derive(Clone, Copy, Debug)]
pub struct BandSpec {
    pub kind: BandKind,
    pub freq: f64,
    pub gain_db: f64,
    pub q: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandKind {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

/// Full DSP parameter set, mirrored from the Kotlin AudioLab settings.
#[derive(Clone, Debug)]
pub struct DspParams {
    pub bypass: bool,
    /// linear preamp multiplier applied before the bands
    pub preamp: f32,
    pub bands: Vec<BandSpec>,
    /// bass boost as an extra low-shelf band, 0 dB = off
    pub bass_boost_db: f32,
    pub bass_freq_hz: f32,
    /// stage 5 audio fx (8D, loudness, reverb, spatial, normalize)
    pub fx: FxParams,
    /// master volume (volume curve x replaygain), applied even in bypass
    pub master_gain: f32,
}

impl Default for DspParams {
    fn default() -> Self {
        DspParams {
            bypass: true,
            master_gain: 1.0,
            preamp: 1.0,
            bands: Vec::new(),
            bass_boost_db: 0.0,
            bass_freq_hz: 90.0,
            fx: FxParams::default(),
        }
    }
}

/// Parameter store shared between the Kotlin-facing setters (any thread) and
/// the audio path. The revision counter lets the audio side detect changes
/// with a single relaxed atomic load instead of locking.
pub struct SharedDsp {
    params: Mutex<DspParams>,
    revision: AtomicU64,
}

impl SharedDsp {
    pub fn new(params: DspParams) -> Arc<Self> {
        Arc::new(SharedDsp {
            params: Mutex::new(params),
            revision: AtomicU64::new(1),
        })
    }

    pub fn update<F: FnOnce(&mut DspParams)>(&self, f: F) {
        if let Ok(mut guard) = self.params.lock() {
            f(&mut guard);
        }
        self.revision.fetch_add(1, Ordering::Release);
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

/// One running filter band: per-channel Direct Form 1 state.
struct BandRun {
    filters: Vec<DirectForm1<f32>>,
}

/// The audio-side DSP chain. Owned by the mixer (single audio consumer).
pub struct DspChain {
    shared: Arc<SharedDsp>,
    applied_revision: u64,
    bypass: bool,
    master_gain: f32,
    preamp: f32,
    bands: Vec<BandRun>,
    fx: FxState,
    channels: usize,
    sample_rate: u32,
}

impl DspChain {
    pub fn new(shared: Arc<SharedDsp>, sample_rate: u32, channels: usize) -> Self {
        DspChain {
            shared,
            applied_revision: 0,
            bypass: true,
            master_gain: 1.0,
            preamp: 1.0,
            bands: Vec::new(),
            fx: FxState::new(sample_rate),
            channels: channels.max(1),
            sample_rate,
        }
    }

    /// Re-read shared parameters if they changed. Never blocks: on lock
    /// contention the previous coefficients keep playing for one more block.
    pub fn refresh(&mut self) {
        let rev = self.shared.revision();
        if rev == self.applied_revision {
            return;
        }
        let snapshot = match self.shared.params.try_lock() {
            Ok(guard) => guard.clone(),
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(_)) => return,
        };
        self.applied_revision = rev;
        self.bypass = snapshot.bypass;
        self.preamp = snapshot.preamp;
        self.fx.params = snapshot.fx;
        self.master_gain = snapshot.master_gain;

        let mut specs: Vec<BandSpec> = snapshot.bands;
        if (snapshot.bass_boost_db).abs() >= 0.05 {
            specs.push(BandSpec {
                kind: BandKind::LowShelf,
                freq: snapshot.bass_freq_hz.max(20.0) as f64,
                gain_db: snapshot.bass_boost_db as f64,
                q: 0.9,
            });
        }

        // Reuse existing filter state whenever possible (coefficients-only
        // update) so moving an EQ slider does not click.
        if self.bands.len() == specs.len()
            && self
                .bands
                .first()
                .map(|b| b.filters.len())
                .unwrap_or(0)
                == self.channels
        {
            for (run, spec) in self.bands.iter_mut().zip(specs.iter()) {
                let coeffs = rbj_coefficients(*spec, self.sample_rate);
                for filter in run.filters.iter_mut() {
                    filter.replace_coefficients(coeffs);
                }
            }
        } else {
            self.bands = specs
                .iter()
                .map(|spec| {
                    let coeffs = rbj_coefficients(*spec, self.sample_rate);
                    BandRun {
                        filters: (0..self.channels)
                            .map(|_| DirectForm1::new(coeffs))
                            .collect(),
                    }
                })
                .collect();
        }
    }

    /// Apply the chain in-place on interleaved f32 PCM.
    pub fn process(&mut self, interleaved: &mut [f32]) {
        if self.bypass {
            self.apply_master(interleaved);
            return;
        }
        let channels = self.channels;
        if channels == 0 || interleaved.len() % channels != 0 {
            return;
        }
        // preamp
        if (self.preamp - 1.0).abs() > f32::EPSILON {
            for s in interleaved.iter_mut() {
                *s *= self.preamp;
            }
        }
        // bands, channel-interleaved
        for run in self.bands.iter_mut() {
            if run.filters.len() != channels {
                continue;
            }
            for frame in interleaved.chunks_mut(channels) {
                for (ch, sample) in frame.iter_mut().enumerate() {
                    *sample = run.filters[ch].run(*sample);
                }
            }
        }
        // stage 5 audio fx, after the equalizer
        self.fx.process(interleaved, channels, self.sample_rate);
        self.apply_master(interleaved);
    }

    fn apply_master(&self, interleaved: &mut [f32]) {
        if (self.master_gain - 1.0).abs() > f32::EPSILON {
            for s in interleaved.iter_mut() {
                *s *= self.master_gain;
            }
        }
    }
}

/// RBJ audio-eq-cookbook biquad coefficients — a 1:1 port of Mochy's Kotlin
/// `BiquadFilter.kt` (`coefficients`), including its safety clamps, so the
/// Compose response curve and this engine agree bit for bit.
/// Returns normalised coefficients packed as b0, b1, b2, a1, a2.
pub fn rbj_coefficients(spec: BandSpec, sample_rate: u32) -> Coefficients<f32> {
    let sr = sample_rate as f64;
    let nyquist_safe = spec.freq.clamp(10.0, sr * 0.49);
    let omega = 2.0 * std::f64::consts::PI * nyquist_safe / sr;
    let sin_w = omega.sin();
    let cos_w = omega.cos();
    let q = spec.q.clamp(0.05, 30.0);
    let alpha = sin_w / (2.0 * q);
    let a = 10f64.powf(spec.gain_db / 40.0);

    let (b0, b1, b2, a0, a1, a2) = match spec.kind {
        BandKind::Peak => (
            1.0 + alpha * a,
            -2.0 * cos_w,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos_w,
            1.0 - alpha / a,
        ),
        BandKind::LowShelf => {
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) - (a - 1.0) * cos_w + two_sqrt_a_alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w),
                a * ((a + 1.0) - (a - 1.0) * cos_w - two_sqrt_a_alpha),
                (a + 1.0) + (a - 1.0) * cos_w + two_sqrt_a_alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos_w),
                (a + 1.0) + (a - 1.0) * cos_w - two_sqrt_a_alpha,
            )
        }
        BandKind::HighShelf => {
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) + (a - 1.0) * cos_w + two_sqrt_a_alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w),
                a * ((a + 1.0) + (a - 1.0) * cos_w - two_sqrt_a_alpha),
                (a + 1.0) - (a - 1.0) * cos_w + two_sqrt_a_alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos_w),
                (a + 1.0) - (a - 1.0) * cos_w - two_sqrt_a_alpha,
            )
        }
        BandKind::LowPass => (
            (1.0 - cos_w) / 2.0,
            1.0 - cos_w,
            (1.0 - cos_w) / 2.0,
            1.0 + alpha,
            -2.0 * cos_w,
            1.0 - alpha,
        ),
        BandKind::HighPass => (
            (1.0 + cos_w) / 2.0,
            -(1.0 + cos_w),
            (1.0 + cos_w) / 2.0,
            1.0 + alpha,
            -2.0 * cos_w,
            1.0 - alpha,
        ),
    };

    Coefficients {
        b0: (b0 / a0) as f32,
        b1: (b1 / a0) as f32,
        b2: (b2 / a0) as f32,
        a1: (a1 / a0) as f32,
        a2: (a2 / a0) as f32,
    }
}

/// Convert the uniffi-facing EqBand list into internal band specs.
pub fn bands_from_records(bands: Vec<EqBand>) -> Vec<BandSpec> {
    bands
        .into_iter()
        .map(|b| BandSpec {
            kind: match b.kind {
                FilterKind::Peak => BandKind::Peak,
                FilterKind::LowShelf => BandKind::LowShelf,
                FilterKind::HighShelf => BandKind::HighShelf,
                FilterKind::LowPass => BandKind::LowPass,
                FilterKind::HighPass => BandKind::HighPass,
            },
            freq: b.freq_hz,
            gain_db: b.gain_db,
            q: b.q,
        })
        .collect()
}


/// Audio FX parameters (stage 5), mirrored from the app's AudioFxService.
#[derive(Clone, Copy, Debug)]
pub struct FxParams {
    pub eight_d_enabled: bool,
    pub eight_d_speed_hz: f32,
    pub eight_d_depth: f32,
    pub loudness_enabled: bool,
    pub loudness_boost_db: f32,
    pub loudness_compression: f32,
    pub normalize_boost_db: f32,
    pub reverb_enabled: bool,
    pub reverb_mix: f32,
    pub reverb_room_size: f32,
    pub reverb_damping: f32,
    pub reverb_wet: f32,
    pub reverb_dry: f32,
    pub reverb_width: f32,
    pub spatial_enabled: bool,
    pub spatial_speakers: bool,
    pub spatial_cutoff_hz: f32,
    pub spatial_feed_db: f32,
    pub spatial_amount: f32,
    pub spatial_mono: bool,
}

impl Default for FxParams {
    fn default() -> Self {
        FxParams {
            eight_d_enabled: false,
            eight_d_speed_hz: 0.15,
            eight_d_depth: 0.85,
            loudness_enabled: false,
            loudness_boost_db: 4.0,
            loudness_compression: 0.3,
            normalize_boost_db: 0.0,
            reverb_enabled: false,
            reverb_mix: 0.5,
            reverb_room_size: 0.55,
            reverb_damping: 0.45,
            reverb_wet: 0.6,
            reverb_dry: 1.0,
            reverb_width: 1.0,
            spatial_enabled: false,
            spatial_speakers: false,
            spatial_cutoff_hz: 700.0,
            spatial_feed_db: 4.5,
            spatial_amount: 1.0,
            spatial_mono: false,
        }
    }
}

impl FxParams {
    fn any_active(&self) -> bool {
        self.eight_d_enabled
            || self.loudness_enabled
            || self.normalize_boost_db > 0.01
            || self.reverb_enabled
            || self.spatial_enabled
            || self.spatial_mono
    }
}

/// One damped feedback comb (Freeverb building block).
struct Comb {
    buf: Vec<f32>,
    idx: usize,
    filter_store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Comb { buf: vec![0.0; len.max(1)], idx: 0, filter_store: 0.0 }
    }
    fn run(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let out = self.buf[self.idx];
        self.filter_store = out * (1.0 - damp) + self.filter_store * damp;
        self.buf[self.idx] = input + self.filter_store * feedback;
        self.idx = (self.idx + 1) % self.buf.len();
        out
    }
}

/// One Schroeder allpass (Freeverb building block).
struct Allpass {
    buf: Vec<f32>,
    idx: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Allpass { buf: vec![0.0; len.max(1)], idx: 0 }
    }
    fn run(&mut self, input: f32) -> f32 {
        let buffered = self.buf[self.idx];
        let out = -input + buffered;
        self.buf[self.idx] = input + buffered * 0.5;
        self.idx = (self.idx + 1) % self.buf.len();
        out
    }
}

/// Freeverb-style room: eight damped combs into four allpasses per side,
/// the right side detuned for width — the same shape as the Kotlin
/// ReverbAudioProcessor it replaces on the Rust path.
struct Reverb {
    combs_l: Vec<Comb>,
    combs_r: Vec<Comb>,
    allpass_l: Vec<Allpass>,
    allpass_r: Vec<Allpass>,
}

impl Reverb {
    fn new(sample_rate: u32) -> Self {
        let scale = sample_rate as f32 / 44_100.0;
        let comb_tunings = [1116usize, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
        let allpass_tunings = [556usize, 441, 341, 225];
        let spread = (23.0 * scale) as usize;
        let scaled = |n: usize| ((n as f32 * scale) as usize).max(1);
        Reverb {
            combs_l: comb_tunings.iter().map(|&n| Comb::new(scaled(n))).collect(),
            combs_r: comb_tunings.iter().map(|&n| Comb::new(scaled(n) + spread)).collect(),
            allpass_l: allpass_tunings.iter().map(|&n| Allpass::new(scaled(n))).collect(),
            allpass_r: allpass_tunings.iter().map(|&n| Allpass::new(scaled(n) + spread)).collect(),
        }
    }

    fn run(&mut self, l: f32, r: f32, p: &FxParams) -> (f32, f32) {
        let room = p.reverb_room_size.clamp(0.0, 1.0);
        let feedback = 0.7 + room * 0.28;
        let damp = p.reverb_damping.clamp(0.0, 1.0) * 0.8;
        let width = p.reverb_width.clamp(0.0, 1.0);
        let wet1 = p.reverb_wet.clamp(0.0, 1.0) * (width / 2.0 + 0.5);
        let wet2 = p.reverb_wet.clamp(0.0, 1.0) * ((1.0 - width) / 2.0);
        let input = (l + r) * 0.5 * 0.35;
        let mut out_l = 0.0f32;
        let mut out_r = 0.0f32;
        for comb in self.combs_l.iter_mut() {
            out_l += comb.run(input, feedback, damp);
        }
        for comb in self.combs_r.iter_mut() {
            out_r += comb.run(input, feedback, damp);
        }
        for ap in self.allpass_l.iter_mut() {
            out_l = ap.run(out_l);
        }
        for ap in self.allpass_r.iter_mut() {
            out_r = ap.run(out_r);
        }
        let mix = p.reverb_mix.clamp(0.0, 1.0);
        let dry = p.reverb_dry.clamp(0.0, 1.0);
        (
            l * dry * (1.0 - mix * 0.5) + (out_l * wet1 + out_r * wet2) * mix,
            r * dry * (1.0 - mix * 0.5) + (out_r * wet1 + out_l * wet2) * mix,
        )
    }
}

/// Running state for the stage-5 effects, owned by the DSP chain.
pub struct FxState {
    params: FxParams,
    // 8D
    phase: f64,
    eight_d_amount: f32,
    // spatial crossfeed one-pole lowpasses of the opposite channel
    cross_l: f32,
    cross_r: f32,
    // loudness compressor + limiter
    envelope: f32,
    comp_gain: f32,
    limiter_gain: f32,
    norm_gain: f32,
    reverb: Reverb,
}

impl FxState {
    fn new(sample_rate: u32) -> Self {
        FxState {
            params: FxParams::default(),
            phase: 0.0,
            eight_d_amount: 0.0,
            cross_l: 0.0,
            cross_r: 0.0,
            envelope: 0.0,
            comp_gain: 1.0,
            limiter_gain: 1.0,
            norm_gain: 1.0,
            reverb: Reverb::new(sample_rate),
        }
    }

    fn process(&mut self, interleaved: &mut [f32], channels: usize, sample_rate: u32) {
        if channels != 2 || !self.params.any_active() {
            return;
        }
        let p = self.params;
        let sr = sample_rate as f32;
        // crossfeed lowpass coefficient from the head-shadow cutoff
        let cross_alpha = 1.0 - (-2.0 * std::f32::consts::PI * p.spatial_cutoff_hz.clamp(100.0, 4000.0) / sr).exp();
        let feed = 10f32.powf(-p.spatial_feed_db.clamp(0.0, 12.0) / 20.0);
        let spatial_amount = if p.spatial_enabled { p.spatial_amount.clamp(0.0, 1.0) } else { 0.0 };
        // loudness: stereo-linked compressor then boost then peak limiter,
        // the same recipe as the Kotlin LoudnessAudioProcessor
        let compression = p.loudness_compression.clamp(0.0, 1.0);
        let threshold = -10.0 - 24.0 * compression;
        let slope = 1.0 - 1.0 / (1.0 + 3.0 * compression);
        let makeup = if compression > 0.0 { -threshold * slope * 0.5 } else { 0.0 };
        let boost = p.loudness_boost_db.clamp(0.0, 12.0);
        let attack = 1.0 - (-1.0 / (sr * 0.003)).exp();
        let release = 1.0 - (-1.0 / (sr * 0.120)).exp();
        let limiter_release = 1.0 - (-1.0 / (sr * 0.050)).exp();
        let ceiling = 10f32.powf(-0.5 / 20.0);
        let target_norm = 10f32.powf(p.normalize_boost_db.clamp(0.0, 3.0) / 20.0);
        let eight_target = if p.eight_d_enabled { 1.0 } else { 0.0 };
        let eight_step = 1.0 / (sr * 0.01).max(1.0);
        let phase_step = 2.0 * std::f64::consts::PI * p.eight_d_speed_hz.clamp(0.05, 0.5) as f64 / sr as f64;

        for frame in interleaved.chunks_mut(2) {
            let (mut l, mut r) = (frame[0], frame[1]);

            // spatial: crossfeed (or a stronger speakers blend) + mono fold-down
            if spatial_amount > 0.0 || p.spatial_mono {
                self.cross_l += (r - self.cross_l) * cross_alpha;
                self.cross_r += (l - self.cross_r) * cross_alpha;
                let strength = if p.spatial_speakers { 1.4 } else { 1.0 };
                let nl = l + self.cross_l * feed * spatial_amount * strength;
                let nr = r + self.cross_r * feed * spatial_amount * strength;
                l = nl;
                r = nr;
                if p.spatial_mono {
                    let mono = (l + r) * 0.5;
                    l = mono;
                    r = mono;
                }
            }

            // 8D: slow equal-power pan around the head
            if eight_target > 0.0 || self.eight_d_amount > 0.0 {
                self.eight_d_amount = if eight_target > self.eight_d_amount {
                    (self.eight_d_amount + eight_step).min(eight_target)
                } else {
                    (self.eight_d_amount - eight_step).max(eight_target)
                };
                let pan = self.phase.sin() * p.eight_d_depth.clamp(0.0, 1.0) as f64;
                let theta = (pan + 1.0) * std::f64::consts::PI / 4.0;
                let gl = theta.cos() as f32;
                let gr = theta.sin() as f32;
                l += (l * gl - l) * self.eight_d_amount;
                r += (r * gr - r) * self.eight_d_amount;
                self.phase = (self.phase + phase_step) % (2.0 * std::f64::consts::PI);
            }

            // reverb room
            if p.reverb_enabled {
                let (nl, nr) = self.reverb.run(l, r, &p);
                l = nl;
                r = nr;
            }

            // normalization + loudness + limiter, always last so it catches
            // every earlier stage's peaks
            self.norm_gain += (target_norm - self.norm_gain) * 0.001;
            l *= self.norm_gain;
            r *= self.norm_gain;
            if p.loudness_enabled {
                let peak_in = l.abs().max(r.abs());
                self.envelope = if peak_in > self.envelope {
                    self.envelope + (peak_in - self.envelope) * attack
                } else {
                    self.envelope + (peak_in - self.envelope) * release
                };
                let level_db = 20.0 * self.envelope.max(1e-6).log10();
                let reduction = if compression > 0.0 && level_db > threshold {
                    (threshold - level_db) * slope
                } else {
                    0.0
                };
                let target_gain = 10f32.powf((boost + makeup + reduction) / 20.0);
                self.comp_gain += (target_gain - self.comp_gain) * 0.002;
                l *= self.comp_gain;
                r *= self.comp_gain;
            }
            if p.loudness_enabled || target_norm > 1.001 {
                let peak_out = l.abs().max(r.abs()) * self.limiter_gain;
                self.limiter_gain = if peak_out > ceiling {
                    self.limiter_gain * ceiling / peak_out
                } else {
                    self.limiter_gain + (1.0 - self.limiter_gain) * limiter_release
                };
                l *= self.limiter_gain;
                r *= self.limiter_gain;
            }

            frame[0] = l;
            frame[1] = r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_band_matches_kotlin_reference() {
        // reference computed independently (Python, RBJ audio-eq-cookbook)
        // for a +6 dB peak at 1 kHz, Q = 1.0, 48 kHz, packed b0..a2 — the
        // same formulas Mochy's Kotlin BiquadFilter.kt implements
        let spec = BandSpec {
            kind: BandKind::Peak,
            freq: 1000.0,
            gain_db: 6.0,
            q: 1.0,
        };
        let c = rbj_coefficients(spec, 48_000);
        let expected = [
            1.043953086990335,
            -1.8953207239365961,
            0.8677222847598566,
            -1.8953207239365961,
            0.9116753717501915,
        ];
        let got = [
            c.b0 as f64,
            c.b1 as f64,
            c.b2 as f64,
            c.a1 as f64,
            c.a2 as f64,
        ];
        for (g, e) in got.iter().zip(expected.iter()) {
            assert!((g - e).abs() < 1e-5, "got {got:?} want {expected:?}");
        }
    }

    #[test]
    fn flat_chain_is_transparent() {
        let shared = SharedDsp::new(DspParams::default());
        let mut chain = DspChain::new(shared, 48_000, 2);
        let mut pcm = vec![0.5f32; 96];
        chain.refresh();
        chain.process(&mut pcm);
        assert!(pcm.iter().all(|s| (*s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn fx_chain_stays_finite_and_bounded() {
        let mut params = DspParams::default();
        params.bypass = false;
        params.fx.eight_d_enabled = true;
        params.fx.loudness_enabled = true;
        params.fx.reverb_enabled = true;
        params.fx.spatial_enabled = true;
        params.fx.normalize_boost_db = 3.0;
        let shared = SharedDsp::new(params);
        let mut chain = DspChain::new(shared, 48_000, 2);
        chain.refresh();
        // one second of full-scale stereo sine-ish signal
        let mut pcm: Vec<f32> = (0..48_000)
            .flat_map(|i| {
                let v = ((i as f32) * 0.05).sin() * 0.9;
                [v, v]
            })
            .collect();
        chain.process(&mut pcm);
        assert!(pcm.iter().all(|s| s.is_finite()));
        assert!(pcm.iter().all(|s| s.abs() <= 1.2), "limiter should keep peaks near ceiling");
    }
}
