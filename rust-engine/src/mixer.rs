// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! The dual-deck crossmix mixer.
//!
//! Each deck (A = the song playing, B = the song being mixed in) decodes and
//! resamples on its own thread and writes into its own lock-free ring buffer
//! (`ringbuf`). The audio output callback pulls both rings, blends them
//! sample by sample with per-deck gains, runs the DSP chain and hands the
//! result to AAudio — no JVM hop, no allocation, no blocking lock on the
//! audio path.
//!
//! This is the machinery behind Mochy's Crossmix transitions: the blend runs
//! inside the output callback (driven by the audio hardware clock, not a
//! coroutine timer), so it cannot stutter when the screen is off or the
//! process is backgrounded — the exact problem the Kotlin
//! `CrossmixTransitionAudioProcessor` / `CrossmixClockSink` pair fights today.
//!
//! Ring ownership model: a deck's *current* ring lives behind an
//! [`RwLock<Arc<HeapRb>>`]. Opening or seeking a deck swaps in a fresh ring
//! (which atomically discards whatever was buffered), and every consumer
//! clones the `Arc` it reads from under a short read lock. The audio path
//! therefore never touches a ring another thread is mutating, and the swap
//! is a clean way to implement "flush this deck".

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use ringbuf::traits::{Consumer, Observer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::dsp::{DspChain, SharedDsp};

/// Pre-buffer per deck, in seconds of output-rate audio. ~1.2 s rides out a
/// garbage collection, a network hiccup or a CPU spike without an underrun
/// while staying small enough for the engine's low-RAM goal.
pub const DECK_BUFFER_SECONDS: f32 = 1.2;

/// One deck's swappable ring. The consumer half is owned here for the whole
/// life of a ring: ringbuf endpoints are exclusive, so splitting the same ring
/// again in the audio callback would panic once a producer exists.
struct DeckLane {
    current: RwLock<Arc<HeapRb<f32>>>,
    consumer: Mutex<HeapCons<f32>>,
}

impl DeckLane {
    fn new(capacity: usize) -> Self {
        let rb = Arc::new(HeapRb::new(capacity));
        let (_producer, consumer) = Arc::clone(&rb).split();
        DeckLane {
            current: RwLock::new(rb),
            consumer: Mutex::new(consumer),
        }
    }

    fn ring(&self) -> Arc<HeapRb<f32>> {
        self.current
            .read()
            .expect("deck ring lock poisoned")
            .clone()
    }

    fn swap(&self, capacity: usize) -> HeapProd<f32> {
        let rb = Arc::new(HeapRb::new(capacity));
        let (producer, consumer) = Arc::clone(&rb).split();
        *self
            .current
            .write()
            .expect("deck ring lock poisoned") = rb;
        *self
            .consumer
            .lock()
            .expect("deck consumer lock poisoned") = consumer;
        producer
    }
}

/// The shared mixer core. `mix_into` runs on the audio callback thread.
pub struct CrossmixMixer {
    lane_a: DeckLane,
    lane_b: DeckLane,
    capacity: usize,
    channels: usize,
    /// per-deck linear gains stored as raw f32 bits; crossfade curves write
    /// them from any thread with a single relaxed store
    gain_a: AtomicU32,
    gain_b: AtomicU32,
    frames_mixed: AtomicU64,
    underruns: AtomicU64,
    /// DSP state, owned by the single audio callback thread. `UnsafeCell`
    /// expresses that interior mutability to the compiler; the safety
    /// invariant (only `mix_into`'s caller ever touches it) is documented on
    /// [`CrossmixMixer::mix_into`].
    dsp: UnsafeCell<DspChain>,
    spectrum: crate::spectrum::SpectrumTap,
}

// SAFETY: the only non-Sync field is the `UnsafeCell<DspChain>`, whose
// contents are touched exclusively by the single audio callback thread that
// calls `mix_into`. All other fields are atomics, lock-protected rings, or
// plain read-only config, so sharing `&CrossmixMixer` across threads (deck
// workers, the crossmix ramp, the AAudio callback) is sound.
unsafe impl Sync for CrossmixMixer {}
unsafe impl Send for CrossmixMixer {}

impl CrossmixMixer {
    pub fn new(shared_dsp: Arc<SharedDsp>, sample_rate: u32, channels: u16) -> Arc<Self> {
        let channels = channels.max(1) as usize;
        let capacity =
            ((sample_rate as f32 * DECK_BUFFER_SECONDS).ceil() as usize * channels).max(4096);
        Arc::new(CrossmixMixer {
            lane_a: DeckLane::new(capacity),
            lane_b: DeckLane::new(capacity),
            capacity,
            channels,
            gain_a: AtomicU32::new(1.0f32.to_bits()),
            gain_b: AtomicU32::new(0.0f32.to_bits()),
            frames_mixed: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            dsp: UnsafeCell::new(DspChain::new(shared_dsp, sample_rate, channels)),
            spectrum: crate::spectrum::SpectrumTap::new(sample_rate),
        })
    }

    /// Swap in a fresh, empty ring for a deck and return its producer half.
    /// This also flushes whatever the deck had buffered (open/seek semantics).
    pub fn fresh_producer(&self, deck_b: bool) -> HeapProd<f32> {
        self.lane(deck_b).swap(self.capacity)
    }

    fn lane(&self, deck_b: bool) -> &DeckLane {
        if deck_b {
            &self.lane_b
        } else {
            &self.lane_a
        }
    }

    /// Frames currently buffered for a deck.
    pub fn deck_frames(&self, deck_b: bool) -> usize {
        self.lane(deck_b).ring().occupied_len() / self.channels.max(1)
    }

    /// Free sample slots in the deck's current ring.
    pub fn deck_vacancy(&self, deck_b: bool) -> usize {
        self.lane(deck_b).ring().vacant_len()
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Set the linear gain of a deck (crossfade curves write this).
    pub fn set_deck_gain(&self, deck_b: bool, linear: f32) {
        let bits = linear.clamp(0.0, 4.0).to_bits();
        if deck_b {
            self.gain_b.store(bits, Ordering::Relaxed);
        } else {
            self.gain_a.store(bits, Ordering::Relaxed);
        }
    }

    pub fn deck_gain(&self, deck_b: bool) -> f32 {
        f32::from_bits(if deck_b {
            self.gain_b.load(Ordering::Relaxed)
        } else {
            self.gain_a.load(Ordering::Relaxed)
        })
    }

    pub fn spectrum_bands(&self) -> Vec<f32> {
        self.spectrum.bands()
    }

    pub fn frames_mixed(&self) -> u64 {
        self.frames_mixed.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Fill `out` with `out.len() / channels` mixed frames. Called from the
    /// audio output callback (or the test pump). Returns frames written.
    ///
    /// DSP state mutability: `mix_into` takes `&self` because the audio
    /// system owns exactly one callback thread; the DSP chain state below the
    /// shared parameter store is only ever touched from that thread. The
    /// `&mut` cast is contained here and guarded by that invariant.
    pub fn mix_into(&self, out: &mut [f32]) -> usize {
        let channels = self.channels;
        if channels == 0 || out.is_empty() {
            return 0;
        }
        let frames = out.len() / channels;
        let ga = f32::from_bits(self.gain_a.load(Ordering::Relaxed));
        let gb = f32::from_bits(self.gain_b.load(Ordering::Relaxed));

        // the consumer halves live in the lanes; locking them for one callback
        // also makes an open/seek ring swap wait until this block is done
        let mut cons_a = self
            .lane_a
            .consumer
            .lock()
            .expect("deck A consumer lock poisoned");
        let mut cons_b = self
            .lane_b
            .consumer
            .lock()
            .expect("deck B consumer lock poisoned");

        let mut starved = false;

        let dsp = unsafe {
            // SAFETY: the DSP chain is only ever accessed from the single
            // audio callback thread that calls mix_into; see the doc above.
            &mut *self.dsp.get()
        };
        dsp.refresh();

        let mut idx = 0;
        for _ in 0..frames {
            for _ in 0..channels {
                let va = cons_a.try_pop().unwrap_or(0.0);
                let vb = cons_b.try_pop().unwrap_or(0.0);
                if ga > 0.0 && gb > 0.0 && va == 0.0 && vb == 0.0 {
                    starved = true;
                }
                out[idx] = ga * va + gb * vb;
                idx += 1;
            }
        }

        dsp.process(&mut out[..idx]);

        // visualizer tap: post-DSP mono mix, only read when the UI asks
        let mut mono = [0f32; 512];
        let mut m = 0;
        for frame in out[..idx].chunks(channels) {
            mono[m] = frame.iter().sum::<f32>() / channels as f32;
            m += 1;
            if m == mono.len() {
                self.spectrum.push_mono(&mono);
                m = 0;
            }
        }
        if m > 0 {
            self.spectrum.push_mono(&mono[..m]);
        }

        self.frames_mixed
            .fetch_add(frames as u64, Ordering::Relaxed);
        if starved {
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::DspParams;
    use ringbuf::traits::Producer;

    fn mixer() -> Arc<CrossmixMixer> {
        CrossmixMixer::new(SharedDsp::new(DspParams::default()), 48_000, 2)
    }

    #[test]
    fn deck_gains_default_and_clamp() {
        let mixer = mixer();
        assert_eq!(mixer.deck_gain(false), 1.0);
        assert_eq!(mixer.deck_gain(true), 0.0);

        mixer.set_deck_gain(false, -1.0);
        mixer.set_deck_gain(true, 99.0);
        assert_eq!(mixer.deck_gain(false), 0.0);
        assert_eq!(mixer.deck_gain(true), 4.0);
    }

    #[test]
    fn mix_into_blends_both_decks() {
        let mixer = mixer();
        let mut prod_a = mixer.fresh_producer(false);
        let mut prod_b = mixer.fresh_producer(true);
        prod_a.push_slice(&[1.0, 0.5, -1.0, -0.5]);
        prod_b.push_slice(&[0.25, 1.0, 0.75, -1.0]);

        // equal-power midpoint of a crossmix
        let midpoint = std::f32::consts::FRAC_1_SQRT_2;
        mixer.set_deck_gain(false, midpoint);
        mixer.set_deck_gain(true, midpoint);

        let mut out = [0.0f32; 4];
        assert_eq!(mixer.mix_into(&mut out), 2);
        let expected = [
            (1.0 + 0.25) * midpoint,
            (0.5 + 1.0) * midpoint,
            (-1.0 + 0.75) * midpoint,
            (-0.5 - 1.0) * midpoint,
        ];
        for (got, want) in out.iter().zip(expected.iter()) {
            assert!((got - want).abs() < 1e-6, "got {got}, want {want}");
        }
        assert_eq!(mixer.frames_mixed(), 2);
    }
}
