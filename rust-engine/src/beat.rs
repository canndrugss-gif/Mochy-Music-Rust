// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Beat analysis for crossmix transitions, in Rust instead of Kotlin.
//!
//! The deck already has the song in the disk cache, so analysis decodes that
//! copy once, builds an onset envelope from short-time energy, estimates the
//! tempo by autocorrelation, then picks the beat phase that lands on the
//! strongest onsets. The bridge uses the result to start the blend on an
//! outgoing beat and to cue the incoming deck at its first strong beat
//! instead of fading blindly by remaining time.

use crate::decoder::Decoder;
use crate::error::EngineResult;

/// One hop of the onset envelope, in milliseconds.
const HOP_MS: u64 = 10;
/// Analysis cap: six minutes is plenty for a transition grid.
const MAX_MS: u64 = 360_000;

#[derive(Debug, Clone, uniffi::Record)]
pub struct BeatAnalysis {
    pub bpm: f32,
    /// 0..1, how periodic the onset envelope was at the chosen tempo.
    pub confidence: f32,
    pub first_beat_ms: u64,
    /// First strong beat, where an incoming deck should start.
    pub cue_ms: u64,
    pub beats_ms: Vec<u64>,
}

/// Decode `decoder` and estimate its beat grid. Returns `None` when the
/// track is too short or has no clear pulse.
pub fn analyze(decoder: &mut Decoder) -> EngineResult<Option<BeatAnalysis>> {
    let rate = decoder.spec.sample_rate.max(8_000) as u64;
    let channels = decoder.spec.channels.max(1) as usize;
    let hop = ((rate * HOP_MS) / 1000).max(1) as usize;

    let mut energy: Vec<f32> = Vec::new();
    let mut pcm: Vec<f32> = Vec::new();
    let mut acc = 0f32;
    let mut acc_frames = 0usize;
    loop {
        let frames = decoder.next_pcm_f32(&mut pcm)?;
        if frames == 0 {
            break;
        }
        for frame in pcm.chunks(channels) {
            let mono = frame.iter().sum::<f32>() / channels as f32;
            acc += mono * mono;
            acc_frames += 1;
            if acc_frames >= hop {
                energy.push((acc / acc_frames as f32).sqrt());
                acc = 0.0;
                acc_frames = 0;
                if energy.len() as u64 * HOP_MS >= MAX_MS {
                    break;
                }
            }
        }
        if energy.len() as u64 * HOP_MS >= MAX_MS {
            break;
        }
    }
    Ok(analyze_energy(&energy))
}

/// Tempo and phase from a 10 ms RMS energy envelope.
fn analyze_energy(energy: &[f32]) -> Option<BeatAnalysis> {
    if energy.len() < 2_000 {
        return None; // under 20 s: no reliable grid
    }
    // onset envelope: positive log-energy flux, lightly smoothed
    let mut onset = vec![0f32; energy.len()];
    for i in 1..energy.len() {
        let flux = (energy[i] + 1e-4).ln() - (energy[i - 1] + 1e-4).ln();
        onset[i] = flux.max(0.0);
    }
    for i in (1..onset.len() - 1).rev() {
        onset[i] = onset[i] * 0.5 + onset[i + 1] * 0.5;
    }
    let mean = onset.iter().sum::<f32>() / onset.len() as f32;
    if mean <= 0.0 {
        return None;
    }
    for v in onset.iter_mut() {
        *v -= mean;
    }

    // autocorrelation over lags for 60..200 BPM (30..100 hops)
    let mut best_lag = 0usize;
    let mut best_score = f32::MIN;
    let mut scores = vec![0f32; 101];
    for lag in 30..=100usize {
        let mut sum = 0f32;
        let mut norm = 0f32;
        for i in lag..onset.len() {
            sum += onset[i] * onset[i - lag];
            norm += onset[i] * onset[i];
        }
        let score = if norm > 0.0 { sum / norm } else { 0.0 };
        // gentle preference for the 80..160 BPM heartland
        let bpm = 6_000.0 / lag as f32;
        let prior = if (80.0..=160.0).contains(&bpm) { 1.0 } else { 0.82 };
        scores[lag] = score * prior;
        if scores[lag] > best_score {
            best_score = scores[lag];
            best_lag = lag;
        }
    }
    if best_lag == 0 || best_score < 0.05 {
        return None;
    }
    // octave check: a strong half-lag means the true tempo is double
    if best_lag >= 60 && scores[best_lag / 2] > best_score * 0.92 {
        best_lag /= 2;
    }
    let period_hops = best_lag as f32;
    let bpm = 6_000.0 / period_hops;

    // phase: offset whose beat positions collect the most onset strength
    let mut best_phase = 0usize;
    let mut best_phase_score = f32::MIN;
    for phase in 0..best_lag {
        let mut sum = 0f32;
        let mut i = phase;
        while i < onset.len() {
            sum += onset[i];
            i += best_lag;
        }
        if sum > best_phase_score {
            best_phase_score = sum;
            best_phase = phase;
        }
    }

    let beats_ms: Vec<u64> = (0..)
        .map(|k| (best_phase + k * best_lag) as u64 * HOP_MS)
        .take_while(|&ms| ms < energy.len() as u64 * HOP_MS)
        .collect();
    if beats_ms.len() < 8 {
        return None;
    }

    // cue: first beat inside 45 s where the following second is properly loud
    let peak = energy.iter().cloned().fold(0f32, f32::max);
    let cue_ms = beats_ms
        .iter()
        .copied()
        .find(|&ms| {
            if ms > 45_000 {
                return false;
            }
            let start = (ms / HOP_MS) as usize;
            let end = (start + 100).min(energy.len());
            let avg = energy[start..end].iter().sum::<f32>() / (end - start).max(1) as f32;
            avg > peak * 0.32
        })
        .unwrap_or(beats_ms[0]);

    Some(BeatAnalysis {
        bpm,
        confidence: best_score.clamp(0.0, 1.0),
        first_beat_ms: beats_ms[0],
        cue_ms,
        beats_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click_track(bpm: f32, seconds: usize, first_beat_s: f32) -> Vec<f32> {
        let hops = seconds * 100;
        let mut energy = vec![0.02f32; hops];
        let period = 60.0 / bpm;
        let mut t = first_beat_s;
        while t < seconds as f32 {
            let i = (t * 100.0) as usize;
            for k in 0..4 {
                if i + k < hops {
                    energy[i + k] = 0.9 / (k as f32 + 1.0);
                }
            }
            t += period;
        }
        energy
    }

    #[test]
    fn finds_120_bpm_clicks() {
        let a = analyze_energy(&click_track(120.0, 60, 0.25)).expect("analysis");
        assert!((a.bpm - 120.0).abs() < 3.0, "bpm {}", a.bpm);
        assert!(a.confidence > 0.1);
        assert!(a.beats_ms.len() > 100);
    }

    #[test]
    fn finds_90_bpm_clicks() {
        let a = analyze_energy(&click_track(90.0, 60, 0.1)).expect("analysis");
        assert!((a.bpm - 90.0).abs() < 3.0, "bpm {}", a.bpm);
    }

    #[test]
    fn silence_has_no_grid() {
        assert!(analyze_energy(&vec![0.0; 6_000]).is_none());
        assert!(analyze_energy(&vec![0.5; 500]).is_none());
    }
}
