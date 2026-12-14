// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Decoding of audio files and cached streams with symphonia, entirely outside
//! the JVM: no MediaCodec, no `AudioProcessor`, no garbage collector.
//!
//! Supported containers/codecs come from the symphonia features enabled in
//! Cargo.toml: FLAC, MP3, AAC (ADTS + MP4), ALAC, Vorbis, PCM/WAV, MKV, OGG.
//! Opus is not upstream in symphonia 0.6, so the pure-Rust `symphonia-opus`
//! decoder is registered alongside the defaults; Opus in WebM/Matroska and
//! Ogg therefore decodes here instead of falling back to Media3.
//!
//! Note on duration: symphonia 0.6 does not expose track frame counts or time
//! bases through the codec parameters, so `TrackSpec` reports 0 duration;
//! Mochy's Kotlin side already owns authoritative durations from its own
//! database, so nothing is lost.

use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use symphonia::core::audio::sample::Sample;
use symphonia::core::audio::{Audio, AudioBuffer, GenericAudioBufferRef};
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Timestamp;

use crate::error::{EngineError, EngineResult};

/// Static description of the opened track.
#[derive(Clone, Debug)]
pub struct TrackSpec {
    pub sample_rate: u32,
    pub channels: u16,
    pub codec: String,
}

/// A symphonia-powered decoder producing interleaved f32 PCM.
pub struct Decoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    pub spec: TrackSpec,
}

impl Decoder {
    /// Open a file on disk (a downloaded song or a stream cache file).
    pub fn open_path(path: &Path) -> EngineResult<Decoder> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_string());
        let file = File::open(path)
            .map_err(|e| EngineError::io(format!("cannot open {}: {e}", path.display())))?;
        Decoder::open_source(Box::new(file), ext.as_deref())
    }

    /// Open an in-memory buffer (used by tests and by small prefetches).
    pub fn open_memory(bytes: Vec<u8>, ext: Option<&str>) -> EngineResult<Decoder> {
        Decoder::open_source(Box::new(Cursor::new(bytes)), ext)
    }

    pub fn open_source(source: Box<dyn MediaSource>, ext_hint: Option<&str>) -> EngineResult<Decoder> {
        let mss = MediaSourceStream::new(source, Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = ext_hint {
            hint.with_extension(ext);
        }

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(map_symphonia_error)?;

        // extract everything borrowed from the format reader first so the
        // reader can be moved into the Decoder afterwards
        let (params, track_id) = {
            let track = format
                .tracks()
                .iter()
                .find(|t| matches!(&t.codec_params, Some(CodecParameters::Audio(_))))
                .ok_or_else(|| EngineError::unsupported("no audio track found"))?;
            let params: AudioCodecParameters = match &track.codec_params {
                Some(CodecParameters::Audio(p)) => p.clone(),
                _ => return Err(EngineError::unsupported("track has no codec parameters")),
            };
            (params, track.id)
        };

        let spec = TrackSpec {
            sample_rate: params.sample_rate.unwrap_or(48_000),
            channels: params
                .channels
                .as_ref()
                .map(|c| c.count() as u16)
                .unwrap_or(2),
            codec: format!("{:?}", params.codec),
        };

        let mut codecs = symphonia::core::codecs::registry::CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder::<symphonia_opus::OpusDecoder>();
        let decoder = codecs
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(map_symphonia_error)?;

        Ok(Decoder {
            format,
            decoder,
            track_id,
            spec,
        })
    }

    /// Decode the next packet into `out` as interleaved f32 PCM
    /// (`frames * channels` samples). Returns the number of frames, or 0 on
    /// end of stream. Non-audio packets are skipped and reported as 0 frames.
    pub fn next_pcm_f32(&mut self, out: &mut Vec<f32>) -> EngineResult<usize> {
        out.clear();
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(0),
                Err(SymphoniaError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(0)
                }
                Err(SymphoniaError::ResetRequired) => {
                    // a mid-stream format change: reopen the decoder state
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(map_symphonia_error(e)),
            };

            if packet.track_id != self.track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymphoniaError::DecodeError(_)) => continue, // skip bad packet
                Err(e) => return Err(map_symphonia_error(e)),
            };

            let frames = decoded.frames();
            push_interleaved_f32(decoded, out, self.spec.channels as usize);
            return Ok(frames);
        }
    }

    /// Seek to a position in milliseconds. Returns the actual position in ms.
    /// Timestamps of audio tracks are frames (time base 1/sample_rate).
    pub fn seek_ms(&mut self, ms: u64) -> EngineResult<u64> {
        let rate = self.spec.sample_rate as u64;
        let target_ts = ((ms * rate) / 1000).max(1) as i64;

        let seeked = self
            .format
            .seek(
                SeekMode::Coarse,
                SeekTo::Timestamp {
                    ts: Timestamp::new(target_ts),
                    track_id: self.track_id,
                },
            )
            .map_err(map_symphonia_error)?;

        self.decoder.reset();
        // time base of an audio track is 1/sample_rate; convert ticks to ms
        let actual_ticks = seeked.actual_ts.get().max(0) as u64;
        Ok(actual_ticks * 1000 / rate.max(1))
    }
}

/// Convert any symphonia sample buffer into interleaved f32, honouring the
/// plane layout the decoder produced. Scaling matches what Mochy's Kotlin
/// processors expect for integer PCM.
fn push_interleaved_f32(buf: GenericAudioBufferRef<'_>, out: &mut Vec<f32>, channels: usize) {
    match buf {
        GenericAudioBufferRef::F32(b) => convert_plane(b, out, channels, |s| s),
        GenericAudioBufferRef::F64(b) => convert_plane(b, out, channels, |s| s as f32),
        GenericAudioBufferRef::S16(b) => convert_plane(b, out, channels, |s| s as f32 / 32_768.0),
        GenericAudioBufferRef::S24(b) => {
            convert_plane(b, out, channels, |s| s.inner() as f32 / 8_388_608.0)
        }
        GenericAudioBufferRef::S32(b) => {
            convert_plane(b, out, channels, |s| s as f32 / 2_147_483_648.0)
        }
        GenericAudioBufferRef::U8(b) => convert_plane(b, out, channels, |s| (s as f32 - 128.0) / 128.0),
        GenericAudioBufferRef::S8(b) => convert_plane(b, out, channels, |s| s as f32 / 128.0),
        GenericAudioBufferRef::U16(b) => {
            convert_plane(b, out, channels, |s| (s as f32 - 32_768.0) / 32_768.0)
        }
        GenericAudioBufferRef::U24(b) => convert_plane(b, out, channels, |s| {
            (s.inner() as f32 - 8_388_608.0) / 8_388_608.0
        }),
        GenericAudioBufferRef::U32(b) => convert_plane(b, out, channels, |s| {
            (s as f32 - 2_147_483_648.0) / 2_147_483_648.0
        }),
    }
}

fn convert_plane<S: Sample>(
    buf: &AudioBuffer<S>,
    out: &mut Vec<f32>,
    channels: usize,
    to_f32: impl Fn(S) -> f32,
) {
    let frames = buf.frames();
    let planes = buf.num_planes().min(channels.max(1));
    out.reserve(frames * planes);
    for frame in 0..frames {
        for plane in 0..planes {
            if let Some(sample) = buf.plane(plane).and_then(|p| p.get(frame)) {
                out.push(to_f32(*sample));
            }
        }
    }
}

fn map_symphonia_error(e: SymphoniaError) -> EngineError {
    match e {
        SymphoniaError::Unsupported(_) => EngineError::unsupported(e.to_string()),
        SymphoniaError::DecodeError(_) => EngineError::decode(e.to_string()),
        _ => EngineError::io(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(bytes: Vec<u8>, ext: &str) -> (TrackSpec, usize, f32) {
        let mut dec = Decoder::open_memory(bytes, Some(ext)).expect("open opus fixture");
        let spec = dec.spec.clone();
        let mut pcm = Vec::new();
        let mut frames = 0usize;
        let mut peak = 0f32;
        loop {
            let n = dec.next_pcm_f32(&mut pcm).expect("decode packet");
            if n == 0 {
                break;
            }
            frames += n;
            peak = pcm.iter().fold(peak, |p, s| p.max(s.abs()));
        }
        (spec, frames, peak)
    }

    #[test]
    fn opus_in_webm_decodes() {
        let bytes = include_bytes!("../tests/fixtures/sine440.webm").to_vec();
        let (spec, frames, peak) = decode_all(bytes, "webm");
        assert_eq!(spec.sample_rate, 48_000);
        assert!(frames > 48_000, "expected >1s of audio, got {frames} frames");
        assert!(peak > 0.05 && peak <= 1.0, "unexpected peak {peak}");
    }

    #[test]
    fn opus_in_ogg_decodes() {
        let bytes = include_bytes!("../tests/fixtures/sine440.opus").to_vec();
        let (spec, frames, peak) = decode_all(bytes, "opus");
        assert_eq!(spec.sample_rate, 48_000);
        assert!(frames > 48_000, "expected >1s of audio, got {frames} frames");
        assert!(peak > 0.05 && peak <= 1.0, "unexpected peak {peak}");
    }
}
