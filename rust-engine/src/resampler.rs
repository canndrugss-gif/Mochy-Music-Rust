// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Fixed-ratio PCM resampling with rubato.
//!
//! Every deck resamples from its source rate (44.1 kHz FLAC, 22.05 kHz mp3,
//! whatever the file carries) to the engine output rate, so the mixer and the
//! DSP always see one constant rate and never reconfigure mid-song — that is
//! exactly the "HiFi resampler" behaviour Mochy already exposes in settings.
//!
//! The `Fft` synchronous resampler is used with both sides fixed: it is the
//! fastest high-quality option rubato offers for a locked rate pair, and it
//! does no work at all when the rates already match (see [`StreamResampler`],
//! which turns into a pass-through in that case to save battery).

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, Indexing, Resampler};

use crate::error::{EngineError, EngineResult};

/// Streaming wrapper around rubato's `Fft` resampler.
///
/// Feed it interleaved f32 PCM of the *source* rate through [`Self::push`],
/// call [`Self::pull`] whenever new output is wanted, and [`Self::flush`] at
/// end of stream. A copy of the same type is used per deck.
pub struct StreamResampler {
    inner: Option<Fft<f32>>, // None => rates match, pure passthrough
    channels: usize,
    in_rate: u32,
    out_rate: u32,
    /// leftover input frames that did not fill a whole chunk yet
    pending: Vec<f32>,
    /// scratch output buffer reused across calls (no per-call allocation)
    scratch: Vec<f32>,
}

impl StreamResampler {
    /// Create a resampler converting `in_rate` -> `out_rate` for interleaved
    /// audio with `channels` channels. `chunk_hint` is the desired processing
    /// chunk in frames (roughly 1024 is a good default).
    pub fn new(in_rate: u32, out_rate: u32, channels: usize, chunk_hint: usize) -> EngineResult<Self> {
        let inner = if in_rate == out_rate {
            None
        } else {
            Some(
                Fft::new(
                    in_rate as usize,
                    out_rate as usize,
                    chunk_hint.max(64),
                    channels.max(1),
                    rubato::FixedSync::Both,
                )
                .map_err(|e| EngineError::invalid(format!("rubato init: {e}")))?,
            )
        };
        Ok(Self {
            inner,
            channels: channels.max(1),
            in_rate,
            out_rate,
            pending: Vec::new(),
            scratch: Vec::new(),
        })
    }

    pub fn is_passthrough(&self) -> bool {
        self.inner.is_none()
    }

    pub fn input_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn output_rate(&self) -> u32 {
        self.out_rate
    }

    /// How many input frames are still needed before the next chunk can run.
    pub fn input_frames_next(&mut self) -> usize {
        match &mut self.inner {
            None => 0,
            Some(r) => r.input_frames_next(),
        }
    }

    /// Feed source-rate interleaved PCM. Data is buffered internally until a
    /// whole processing chunk is available.
    pub fn push(&mut self, pcm: &[f32]) {
        if self.inner.is_none() {
            // passthrough: keep only the tail that has not been pulled yet
            self.pending.extend_from_slice(pcm);
            return;
        }
        self.pending.extend_from_slice(pcm);
    }

    /// Run as many complete chunks as the pending input allows, appending
    /// interleaved output-rate PCM to `out`. Returns the number of output
    /// frames appended.
    pub fn pull(&mut self, out: &mut Vec<f32>) -> EngineResult<usize> {
        if self.inner.is_none() {
            let frames = self.pending.len() / self.channels;
            out.append(&mut self.pending);
            return Ok(frames);
        }

        let mut total_out = 0usize;
        loop {
            let needed = self.input_frames_next();
            let avail = self.pending.len() / self.channels;
            if avail < needed {
                break;
            }
            let frames = self.run_chunk(needed, false, out)?;
            total_out += frames;
            if frames == 0 {
                break;
            }
        }
        Ok(total_out)
    }

    /// Flush the tail of the stream: the remaining partial chunk is padded
    /// with silence by rubato so the song's end is not cut off.
    pub fn flush(&mut self, out: &mut Vec<f32>) -> EngineResult<usize> {
        if self.inner.is_none() {
            return self.pull(out);
        }
        let needed = self.input_frames_next();
        let avail = self.pending.len() / self.channels;
        if avail == 0 {
            return Ok(0);
        }
        self.run_chunk(needed.min(avail).max(1), true, out)
    }

    fn run_chunk(
        &mut self,
        needed: usize,
        partial: bool,
        out: &mut Vec<f32>,
    ) -> EngineResult<usize> {
        let channels = self.channels;
        let resampler = self
            .inner
            .as_mut()
            .ok_or_else(|| EngineError::invalid("resampler is passthrough"))?;

        let use_frames = if partial {
            (self.pending.len() / channels).min(needed)
        } else {
            needed
        };
        if use_frames == 0 {
            return Ok(0);
        }

        let in_adapter = InterleavedSlice::new(
            &self.pending[..use_frames * channels],
            channels,
            use_frames,
        )
        .map_err(|e| EngineError::invalid(format!("rubato adapter: {e}")))?;

        let out_frames = resampler.output_frames_next();
        let start = out.len();
        out.resize(start + out_frames * channels, 0.0f32);

        let mut out_adapter =
            InterleavedSlice::new_mut(&mut out[start..], channels, out_frames)
                .map_err(|e| EngineError::invalid(format!("rubato adapter: {e}")))?;

        let indexing = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: if partial && use_frames < needed {
                Some(use_frames)
            } else {
                None
            },
            active_channels_mask: None,
        };

        let (in_used, out_made) = resampler
            .process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))
            .map_err(|e| EngineError::invalid(format!("rubato process: {e}")))?;

        out.truncate(start + out_made * channels);
        self.pending.drain(..in_used * channels);
        Ok(out_made)
    }

    /// Drop all buffered state (after a seek).
    pub fn reset(&mut self) {
        self.pending.clear();
        if let Some(r) = &mut self.inner {
            r.reset();
        }
    }
}
