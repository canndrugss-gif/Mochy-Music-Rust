// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Visualizer spectrum from the mixer's own output. When Rust owns the
//! sound, Media3 hears silence, so the Kotlin AudioSpectrum has nothing to
//! draw; the mixer taps its post-DSP mono mix into a small ring here and
//! the FFT runs only when the UI asks for bands, mirroring the Kotlin
//! mapping (40 pitch-spaced bands, 45 Hz–15 kHz, same dB floor/ceiling).

use std::sync::Mutex;

pub const BANDS: usize = 40;
const FFT_SIZE: usize = 2048;
const RING: usize = FFT_SIZE * 2;

pub struct SpectrumTap {
    ring: Mutex<([f32; RING], usize)>,
    sample_rate: u32,
}

impl SpectrumTap {
    pub fn new(sample_rate: u32) -> Self {
        SpectrumTap { ring: Mutex::new(([0.0; RING], 0)), sample_rate }
    }

    /// Called from the audio callback; never blocks (try_lock, drop on contention).
    pub fn push_mono(&self, samples: &[f32]) {
        if let Ok(mut guard) = self.ring.try_lock() {
            let (ring, head) = &mut *guard;
            for &s in samples {
                ring[*head] = s;
                *head = (*head + 1) % RING;
            }
        }
    }

    /// 40 bands, 0 silent to 1 loud, from the most recent FFT window.
    pub fn bands(&self) -> Vec<f32> {
        let mut window = [0f32; FFT_SIZE];
        if let Ok(guard) = self.ring.lock() {
            let (ring, head) = &*guard;
            for i in 0..FFT_SIZE {
                window[i] = ring[(head + RING - FFT_SIZE + i) % RING];
            }
        }
        bands_of(&window, self.sample_rate)
    }
}

fn bands_of(window: &[f32; FFT_SIZE], sample_rate: u32) -> Vec<f32> {
    let mut re = [0f32; FFT_SIZE];
    let mut im = [0f32; FFT_SIZE];
    for i in 0..FFT_SIZE {
        let hann = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (FFT_SIZE - 1) as f32).cos();
        let j = (i as u32).reverse_bits() >> (32 - 11);
        re[j as usize] = window[i] * hann;
    }
    fft(&mut re, &mut im);
    let magnitude = |i: usize| (re[i] * re[i] + im[i] * im[i]).sqrt();

    let bin_hz = sample_rate as f32 / FFT_SIZE as f32;
    let high = 15_000f32.min(sample_rate as f32 / 2.0 * 0.95);
    let ratio = (high / 45.0) as f64;
    let scale = 4.0 / FFT_SIZE as f32;
    let mut out = Vec::with_capacity(BANDS);
    for b in 0..BANDS {
        let lo = 45.0 * ratio.powf(b as f64 / BANDS as f64) as f32;
        let hi = 45.0 * ratio.powf((b + 1) as f64 / BANDS as f64) as f32;
        let (lo_bin, hi_bin) = (lo / bin_hz, hi / bin_hz);
        let peak = if hi_bin - lo_bin < 1.0 {
            let x = (lo_bin + hi_bin) / 2.0;
            let i0 = (x as usize).clamp(1, FFT_SIZE / 2 - 2);
            magnitude(i0) * (1.0 - (x - i0 as f32)) + magnitude(i0 + 1) * (x - i0 as f32)
        } else {
            let from = (lo_bin as usize).clamp(1, FFT_SIZE / 2 - 1);
            let to = (hi_bin as usize).clamp(from, FFT_SIZE / 2 - 1);
            (from..=to).map(magnitude).fold(0f32, f32::max)
        };
        let centre = (lo * hi).sqrt();
        let tilt = 3.5 * (centre / 1000.0).log2();
        let db = 20.0 * (peak * scale).max(1e-6).log10() + tilt;
        out.push(((db + 62.0) / 56.0).clamp(0.0, 1.0));
    }
    out
}

fn fft(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE]) {
    let mut size = 2;
    while size <= FFT_SIZE {
        let half = size / 2;
        let step = FFT_SIZE / size;
        let mut start = 0;
        while start < FFT_SIZE {
            let mut k = 0;
            for j in start..start + half {
                let angle = -2.0 * std::f32::consts::PI * k as f32 / FFT_SIZE as f32;
                let (c, s) = (angle.cos(), angle.sin());
                let l = j + half;
                let tr = re[l] * c - im[l] * s;
                let ti = re[l] * s + im[l] * c;
                re[l] = re[j] - tr;
                im[l] = im[j] - ti;
                re[j] += tr;
                im[j] += ti;
                k += step;
            }
            start += size;
        }
        size *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_lights_its_band() {
        let tap = SpectrumTap::new(48_000);
        let samples: Vec<f32> = (0..RING)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * 0.8)
            .collect();
        tap.push_mono(&samples);
        let bands = tap.bands();
        assert_eq!(bands.len(), BANDS);
        let (peak_band, peak) = bands.iter().enumerate().fold((0, 0f32), |(bi, bv), (i, v)| {
            if *v > bv { (i, *v) } else { (bi, bv) }
        });
        assert!(peak > 0.7, "440Hz sine should light a band, peak {peak}");
        // 440 Hz sits low in a 45Hz-15kHz log spread
        assert!(peak_band < BANDS / 2, "peak band {peak_band}");
        assert!(bands[BANDS - 1] < 0.3, "top band should stay dark");
    }

    #[test]
    fn silence_is_dark() {
        let tap = SpectrumTap::new(48_000);
        assert!(tap.bands().iter().all(|v| *v < 0.05));
    }
}
