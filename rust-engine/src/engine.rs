// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! The uniffi facade. Everything Kotlin can call lives here.
//!
//! Design in one paragraph: [`MochyEngine`] owns a [`CrossmixMixer`] with two
//! deck ring buffers. Each deck has one long-lived worker thread, created in
//! the constructor, that receives commands over a channel. Opening a source
//! makes that worker decode with symphonia, resample with rubato and fill the
//! deck's ring — plain blocking I/O on its own thread, so it sleeps whenever
//! the ring is full and costs nothing while paused. The AAudio output
//! callback pulls from both rings, applies the crossmix gains and the DSP
//! chain, and writes to the hardware. Kotlin keeps control and metadata:
//! Media3's MediaSession, the Compose UI and every existing screen keep
//! working; only the heavy PCM work moved behind this facade.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ringbuf::traits::Observer;

use crate::cache::CacheManager;
use crate::decoder::{Decoder, TrackSpec};
use crate::dsp::{bands_from_records, DspParams, FxParams, SharedDsp};
use crate::error::{EngineError, EngineResult};
use crate::fetcher::StreamFetcher;
use crate::mixer::CrossmixMixer;
use crate::output::AAudioOutput;
use crate::resampler::StreamResampler;

pub const ENGINE_VERSION: &str = concat!("rust-engine ", env!("CARGO_PKG_VERSION"));

/// Default disk cache cap: 512 MiB of pre-buffered streams.
pub const DEFAULT_CACHE_BYTES: u64 = 512 * 1024 * 1024;

// ---------------------------------------------------------------------------
// uniffi data types
// ---------------------------------------------------------------------------

/// The two decks. A is the main player, B is mixed in for transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Deck {
    A,
    B,
}

impl Deck {
    fn is_b(self) -> bool {
        matches!(self, Deck::B)
    }
}

/// Where a deck gets its audio from.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum AudioSource {
    /// A local file (downloaded song, cached stream, ...).
    File { path: String },
    /// A network stream; fetched into the disk cache first, then decoded.
    Url { url: String, headers: Vec<HttpHeader> },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

/// Static information about the opened track.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TrackInfo {
    pub duration_ms: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub codec: String,
    pub frames: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PlayState {
    Idle,
    Opening,
    Playing,
    Paused,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FilterKind {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

/// One equalizer band, mirroring a `ParametricEQBand` from the Kotlin side.
#[derive(Debug, Clone, uniffi::Record)]
pub struct EqBand {
    pub kind: FilterKind,
    pub freq_hz: f64,
    pub gain_db: f64,
    pub q: f64,
}

#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct CacheStats {
    pub files: u64,
    pub bytes: u64,
    pub hits: u64,
    pub misses: u64,
}

/// Events the engine reports back to Kotlin.
#[uniffi::export(callback_interface)]
pub trait EngineCallback: Send + Sync {
    /// The deck finished its source (natural end of song).
    fn on_track_ended(&self, deck: Deck);
    /// A crossmix ramp progressed; alpha goes 0 -> 1 over the transition.
    fn on_crossmix_progress(&self, alpha: f32);
    /// The audio path starved; worth surfacing in debug screens.
    fn on_underrun(&self);
    /// Something failed; message is human readable.
    fn on_error(&self, message: String);
    /// A preloaded stream is fully cached and ready to open instantly.
    fn on_preload_ready(&self, url: String, bytes: u64);
}

// ---------------------------------------------------------------------------
// deck plumbing (internal)
// ---------------------------------------------------------------------------

const STATE_IDLE: u32 = 0;
const STATE_OPENING: u32 = 1;
const STATE_PLAYING: u32 = 2;
const STATE_PAUSED: u32 = 3;
const STATE_ENDED: u32 = 4;

struct DeckShared {
    state: AtomicU32,
    position_ms: AtomicU64,
    duration_ms: AtomicU64,
}

impl DeckShared {
    fn new() -> Self {
        DeckShared {
            state: AtomicU32::new(STATE_IDLE),
            position_ms: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
        }
    }

    fn play_state(&self) -> PlayState {
        match self.state.load(Ordering::Acquire) {
            STATE_OPENING => PlayState::Opening,
            STATE_PLAYING => PlayState::Playing,
            STATE_PAUSED => PlayState::Paused,
            STATE_ENDED => PlayState::Ended,
            _ => PlayState::Idle,
        }
    }
}

enum DeckCommand {
    Open {
        source: AudioSource,
        producer: ringbuf::HeapProd<f32>,
        resp: SyncSender<EngineResult<TrackInfo>>,
    },
    Play,
    Pause,
    Stop,
    Seek {
        ms: u64,
        resp: SyncSender<EngineResult<u64>>,
    },
    Shutdown,
}

struct DeckHandle {
    tx: SyncSender<DeckCommand>,
    shared: Arc<DeckShared>,
}

type CallbackSlot = Arc<Mutex<Option<Box<dyn EngineCallback>>>>;

fn with_callback(slot: &CallbackSlot, f: impl FnOnce(&dyn EngineCallback)) {
    if let Ok(guard) = slot.lock() {
        if let Some(cb) = guard.as_ref() {
            f(cb.as_ref());
        }
    }
}

// ---------------------------------------------------------------------------
// the engine object
// ---------------------------------------------------------------------------

#[derive(uniffi::Object)]
pub struct MochyEngine {
    sample_rate: u32,
    channels: u16,
    shared_dsp: Arc<SharedDsp>,
    mixer: Arc<CrossmixMixer>,
    fetcher: Arc<StreamFetcher>,
    decks: [DeckHandle; 2],
    output: Mutex<Option<Box<AAudioOutput>>>,
    callback: CallbackSlot,
}

/// Audio FX settings mirrored from the app (stage 5): 8D pan, loudness,
/// reverb, spatial crossfeed/mono and track normalization.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct AudioFxParams {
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


#[uniffi::export]
impl MochyEngine {
    /// Build the engine. `cache_dir` should be a private directory on disk
    /// (Android: `context.cacheDir`); `sample_rate`/`channels` is the engine
    /// output format (48_000 / 2 is the sensible default on phones).
    #[uniffi::constructor]
    pub fn new(cache_dir: String, sample_rate: u32, channels: u8) -> Arc<MochyEngine> {
        let sample_rate = if sample_rate == 0 { 48_000 } else { sample_rate };
        let channels = channels.clamp(1, 8) as u16;

        let shared_dsp = SharedDsp::new(DspParams::default());
        let mixer = CrossmixMixer::new(Arc::clone(&shared_dsp), sample_rate, channels);
        let cache = Arc::new(
            CacheManager::new(&cache_dir, DEFAULT_CACHE_BYTES)
                .unwrap_or_else(|_| {
                    CacheManager::new("/tmp", DEFAULT_CACHE_BYTES).expect("fallback cache")
                }),
        );
        let fetcher = Arc::new(StreamFetcher::new(Arc::clone(&cache)));
        let callback: CallbackSlot = Arc::new(Mutex::new(None));

        let decks = [
            spawn_deck(Deck::A, &mixer, &fetcher, &callback, sample_rate, channels),
            spawn_deck(Deck::B, &mixer, &fetcher, &callback, sample_rate, channels),
        ];

        Arc::new(MochyEngine {
            sample_rate,
            channels,
            shared_dsp,
            mixer,
            fetcher,
            decks,
            output: Mutex::new(None),
            callback,
        })
    }

    pub fn version(&self) -> String {
        ENGINE_VERSION.to_string()
    }

    pub fn output_format(&self) -> u32 {
        self.sample_rate
    }

    // -- deck control --------------------------------------------------------

    /// Open a source on a deck. The source is pre-buffered before returning
    /// so the first `play` starts instantly. The deck stays paused.
    pub fn open(&self, deck: Deck, source: AudioSource) -> EngineResult<TrackInfo> {
        let handle = self.handle(deck);
        handle.shared.state.store(STATE_OPENING, Ordering::Release);
        self.mixer.set_deck_gain(deck.is_b(), 0.0);

        let producer = self.mixer.fresh_producer(deck.is_b());
        let (resp_tx, resp_rx) = sync_channel(1);
        handle
            .tx
            .send(DeckCommand::Open {
                source,
                producer,
                resp: resp_tx,
            })
            .map_err(|_| EngineError::io("deck thread gone"))?;

        match resp_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(result) => result,
            Err(_) => Err(EngineError::io("open timed out (60s)")),
        }
    }

    pub fn play(&self, deck: Deck) -> EngineResult<()> {
        self.send(deck, DeckCommand::Play)
    }

    pub fn pause(&self, deck: Deck) -> EngineResult<()> {
        self.send(deck, DeckCommand::Pause)
    }

    pub fn stop(&self, deck: Deck) -> EngineResult<()> {
        // mute the deck so stale buffered samples cannot keep sounding while
        // the worker winds down; a later open() swaps in a fresh ring anyway
        self.mixer.set_deck_gain(deck.is_b(), 0.0);
        self.send(deck, DeckCommand::Stop)
    }

    /// Seek a deck; returns the position actually seeked to, in ms.
    pub fn seek(&self, deck: Deck, ms: u64) -> EngineResult<u64> {
        let handle = self.handle(deck);
        let (resp_tx, resp_rx) = sync_channel(1);
        handle
            .tx
            .send(DeckCommand::Seek { ms, resp: resp_tx })
            .map_err(|_| EngineError::io("deck thread gone"))?;
        match resp_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => result,
            Err(_) => Err(EngineError::io("seek timed out")),
        }
    }

    pub fn position_ms(&self, deck: Deck) -> u64 {
        self.handle(deck).shared.position_ms.load(Ordering::Relaxed)
    }

    pub fn duration_ms(&self, deck: Deck) -> u64 {
        self.handle(deck).shared.duration_ms.load(Ordering::Relaxed)
    }

    pub fn state(&self, deck: Deck) -> PlayState {
        self.handle(deck).shared.play_state()
    }

    /// Frames buffered for a deck right now (diagnostics / crossmix arming).
    pub fn deck_buffered_frames(&self, deck: Deck) -> u64 {
        self.mixer.deck_frames(deck.is_b()) as u64
    }

    // -- crossmix --------------------------------------------------------------

    /// Set a deck's linear gain directly (0.0 .. 1.0). The Kotlin
    /// CrossmixDirector can drive this for its own curves at any rate.
    pub fn set_deck_gain(&self, deck: Deck, linear: f32) {
        self.mixer.set_deck_gain(deck.is_b(), linear);
    }

    pub fn deck_gain(&self, deck: Deck) -> f32 {
        self.mixer.deck_gain(deck.is_b())
    }

    /// Built-in equal-power crossmix ramp from one deck to the other over
    /// `duration_ms`, ticking every 25 ms. Progress is reported through the
    /// event callback. Returns immediately; the ramp runs on a small thread
    /// that exits when the transition is done.
    pub fn crossmix_to(&self, from: Deck, to: Deck, duration_ms: u64) -> EngineResult<()> {
        if from == to {
            return Err(EngineError::invalid("crossmix needs two different decks"));
        }
        let mixer = Arc::clone(&self.mixer);
        let callback = Arc::clone(&self.callback);
        let step_ms = 25u64;
        let steps = (duration_ms / step_ms).max(1);
        thread::Builder::new()
            .name("mochy-crossmix".into())
            .spawn(move || {
                for step in 0..=steps as u32 {
                    let alpha = (step as f32) / (steps as f32);
                    // equal-power curve keeps loudness steady during the blend
                    let theta = alpha * std::f32::consts::FRAC_PI_2;
                    mixer.set_deck_gain(from.is_b(), theta.cos());
                    mixer.set_deck_gain(to.is_b(), theta.sin());
                    with_callback(&callback, |cb| cb.on_crossmix_progress(alpha));
                    if step < steps as u32 {
                        thread::sleep(Duration::from_millis(step_ms));
                    }
                }
            })
            .map_err(|e| EngineError::io(format!("crossmix thread: {e}")))?;
        Ok(())
    }

    // -- dsp ---------------------------------------------------------------------

    /// Set the parametric EQ (an empty list clears it).
    pub fn set_eq(&self, bands: Vec<EqBand>) {
        let specs = bands_from_records(bands);
        self.shared_dsp.update(|p| {
            p.bands = specs;
        });
    }

    pub fn set_preamp(&self, gain_db: f32) {
        self.shared_dsp.update(|p| {
            p.preamp = 10f32.powf(gain_db / 20.0);
        });
    }

    /// Bass boost as an extra low-shelf band; 0 dB turns it off.
    pub fn set_bass_boost(&self, gain_db: f32, freq_hz: f32) {
        self.shared_dsp.update(|p| {
            p.bass_boost_db = gain_db;
            p.bass_freq_hz = freq_hz.clamp(20.0, 300.0);
        });
    }


    /// Master volume from the app (volume curve x replaygain factor).
    pub fn set_master_gain(&self, linear: f32) {
        self.shared_dsp.update(|p| {
            p.master_gain = linear.clamp(0.0, 1.0);
        });
    }

    pub fn set_audio_fx(&self, fx: AudioFxParams) {
        self.shared_dsp.update(|p| {
            p.fx = FxParams {
                eight_d_enabled: fx.eight_d_enabled,
                eight_d_speed_hz: fx.eight_d_speed_hz,
                eight_d_depth: fx.eight_d_depth,
                loudness_enabled: fx.loudness_enabled,
                loudness_boost_db: fx.loudness_boost_db,
                loudness_compression: fx.loudness_compression,
                normalize_boost_db: fx.normalize_boost_db,
                reverb_enabled: fx.reverb_enabled,
                reverb_mix: fx.reverb_mix,
                reverb_room_size: fx.reverb_room_size,
                reverb_damping: fx.reverb_damping,
                reverb_wet: fx.reverb_wet,
                reverb_dry: fx.reverb_dry,
                reverb_width: fx.reverb_width,
                spatial_enabled: fx.spatial_enabled,
                spatial_speakers: fx.spatial_speakers,
                spatial_cutoff_hz: fx.spatial_cutoff_hz,
                spatial_feed_db: fx.spatial_feed_db,
                spatial_amount: fx.spatial_amount,
                spatial_mono: fx.spatial_mono,
            };
        });
    }

    pub fn set_dsp_bypass(&self, bypass: bool) {
        self.shared_dsp.update(|p| {
            p.bypass = bypass;
        });
    }

    // -- pre-buffering / cache -----------------------------------------------------

    /// Pre-buffer the next song's stream into the disk cache on a background
    /// thread; `on_preload_ready` fires when it is done.
    /// Estimate the beat grid of a source from its cached copy, for
    /// beat-aligned crossmix. Blocking: call off the main thread.
    pub fn analyze_beats(&self, source: AudioSource) -> EngineResult<Option<crate::beat::BeatAnalysis>> {
        let mut decoder = open_source(&self.fetcher, &source)?;
        crate::beat::analyze(&mut decoder)
    }

    pub fn preload_next(&self, url: String, headers: Vec<HttpHeader>) {
        let fetcher = Arc::clone(&self.fetcher);
        let callback = Arc::clone(&self.callback);
        thread::Builder::new()
            .name("mochy-preload".into())
            .spawn(move || {
                let hdrs: Vec<(String, String)> = headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect();
                match fetcher.fetch_to_cache(&url, &hdrs) {
                    Ok(path) => {
                        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        with_callback(&callback, |cb| cb.on_preload_ready(url, bytes));
                    }
                    Err(e) => {
                        with_callback(&callback, |cb| {
                            cb.on_error(format!("preload {url}: {e}"))
                        });
                    }
                }
            })
            .ok();
    }

    pub fn cache_stats(&self) -> CacheStats {
        let (files, bytes, hits, misses) = self.fetcher.cache().stats();
        CacheStats {
            files,
            bytes,
            hits,
            misses,
        }
    }

    pub fn clear_cache(&self) {
        self.fetcher.cache().clear();
    }

    // -- output -----------------------------------------------------------------------

    /// Start the low-latency AAudio output. On devices without AAudio
    /// (Android < 8.0, or a non-Android host during tests) this returns an
    /// error and the caller keeps using the Media3 sink instead.
    pub fn start_output(&self) -> EngineResult<()> {
        let mut guard = self
            .output
            .lock()
            .map_err(|_| EngineError::output("output lock poisoned"))?;
        if let Some(existing) = guard.as_ref() {
            if existing.is_running() {
                return Ok(());
            }
        }
        let out = AAudioOutput::start(
            Arc::clone(&self.mixer),
            self.sample_rate,
            self.channels,
        )?;
        *guard = Some(out);
        Ok(())
    }

    pub fn stop_output(&self) {
        if let Ok(mut guard) = self.output.lock() {
            if let Some(mut out) = guard.take() {
                out.stop();
            }
        }
    }

    pub fn output_running(&self) -> bool {
        self.output
            .lock()
            .map(|g| g.as_ref().map(|o| o.is_running()).unwrap_or(false))
            .unwrap_or(false)
    }

    /// Hardware-reported xruns of the live output stream (diagnostics).
    pub fn output_xruns(&self) -> u32 {
        self.output
            .lock()
            .map(|g| g.as_ref().map(|o| o.xrun_count()).unwrap_or(0))
            .unwrap_or(0)
            .max(0) as u32
    }

    /// Mixed frames served since engine start (diagnostics).
    /// Visualizer bands (40, 0..1) from the mixer's own output; the UI
    /// polls this only while a visualizer is on screen.
    pub fn spectrum_bands(&self) -> Vec<f32> {
        self.mixer.spectrum_bands()
    }

    pub fn frames_mixed(&self) -> u64 {
        self.mixer.frames_mixed()
    }

    /// Buffer starvations on the mixed output (diagnostics).
    pub fn underruns(&self) -> u64 {
        self.mixer.underruns()
    }

    /// Test/pump path: mix `frames` frames without an output device. Used by
    /// unit tests and by Kotlin during stage-2 bring-up to verify audio
    /// without touching AAudio.
    pub fn pump_frames(&self, frames: u32) -> Vec<f32> {
        let channels = self.mixer.channels().max(1);
        let mut out = vec![0f32; frames as usize * channels];
        self.mixer.mix_into(&mut out);
        out
    }

    // -- events ------------------------------------------------------------------------

    pub fn set_event_callback(&self, callback: Box<dyn EngineCallback>) {
        if let Ok(mut guard) = self.callback.lock() {
            *guard = Some(callback);
        }
    }
}

// ---------------------------------------------------------------------------
// internal helpers
// ---------------------------------------------------------------------------

impl MochyEngine {
    fn handle(&self, deck: Deck) -> &DeckHandle {
        if deck.is_b() {
            &self.decks[1]
        } else {
            &self.decks[0]
        }
    }

    fn send(&self, deck: Deck, cmd: DeckCommand) -> EngineResult<()> {
        self.handle(deck)
            .tx
            .send(cmd)
            .map_err(|_| EngineError::io("deck thread gone"))
    }
}

fn spawn_deck(
    deck: Deck,
    mixer: &Arc<CrossmixMixer>,
    fetcher: &Arc<StreamFetcher>,
    callback: &CallbackSlot,
    output_rate: u32,
    out_channels: u16,
) -> DeckHandle {
    let (tx, rx) = sync_channel::<DeckCommand>(64);
    let shared = Arc::new(DeckShared::new());
    let shared_for_handle = Arc::clone(&shared);
    let worker_mixer = Arc::clone(mixer);
    let worker_fetcher = Arc::clone(fetcher);
    let worker_callback = Arc::clone(callback);
    let is_b = deck.is_b();
    let channels = out_channels as usize;
    let name = format!("mochy-deck-{}", if is_b { 'b' } else { 'a' });
    thread::Builder::new()
        .name(name)
        .spawn(move || {
            deck_worker(
                rx,
                shared,
                worker_mixer,
                worker_fetcher,
                worker_callback,
                is_b,
                output_rate,
                channels,
            )
        })
        .expect("deck thread spawn");
    DeckHandle {
        tx,
        shared: shared_for_handle,
    }
}

// ---------------------------------------------------------------------------
// the deck worker: decode -> resample -> ring
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn deck_worker(
    rx: Receiver<DeckCommand>,
    shared: Arc<DeckShared>,
    mixer: Arc<CrossmixMixer>,
    fetcher: Arc<StreamFetcher>,
    callback: CallbackSlot,
    is_b: bool,
    output_rate: u32,
    out_channels: usize,
) {
    let mut decoder: Option<Decoder> = None;
    let mut resampler: Option<StreamResampler> = None;
    let mut producer: Option<ringbuf::HeapProd<f32>> = None;
    let mut pcm: Vec<f32> = Vec::new();
    let mut resampled: Vec<f32> = Vec::new();
    let mut src_frames_consumed: u64 = 0;
    let mut ended = false;

    'outer: loop {
        // while not playing: block on the channel (thread sleeps, zero CPU)
        let cmd = if shared.state.load(Ordering::Acquire) == STATE_PLAYING {
            match rx.try_recv() {
                Ok(cmd) => cmd,
                Err(TryRecvError::Empty) => DeckCommand::Play, // sentinel: pump
                Err(TryRecvError::Disconnected) => break 'outer,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => break 'outer,
            }
        };

        match cmd {
            DeckCommand::Shutdown => break 'outer,
            DeckCommand::Open {
                source,
                producer: new_producer,
                resp,
            } => {
                shared.state.store(STATE_OPENING, Ordering::Release);
                decoder = None;
                resampler = None;
                src_frames_consumed = 0;
                resampled.clear();
                ended = false;
                producer = Some(new_producer);

                match open_source(&fetcher, &source) {
                    Ok(dec) => {
                        let spec: TrackSpec = dec.spec.clone();
                        let src_rate = spec.sample_rate;
                        shared.duration_ms.store(0, Ordering::Relaxed);
                        shared.position_ms.store(0, Ordering::Relaxed);
                        resampler = Some(
                            StreamResampler::new(
                                src_rate,
                                output_rate,
                                spec.channels.max(1) as usize,
                                1024,
                            )
                            .unwrap_or_else(|_| {
                                StreamResampler::new(src_rate, output_rate, 1, 1024)
                                    .expect("1-channel resampler must construct")
                            }),
                        );
                        let info = TrackInfo {
                            duration_ms: 0, // symphonia 0.6 hides track length; Kotlin owns durations
                            sample_rate: spec.sample_rate,
                            channels: spec.channels as u8,
                            codec: spec.codec.clone(),
                            frames: 0,
                        };
                        decoder = Some(dec);
                        shared.state.store(STATE_PAUSED, Ordering::Release);
                        // pre-buffer right away so play() starts instantly
                        prebuffer(
                            decoder.as_mut().unwrap(),
                            resampler.as_mut().unwrap(),
                            &mixer,
                            is_b,
                            producer.as_mut().unwrap(),
                            &mut pcm,
                            &mut resampled,
                        );
                        let _ = resp.send(Ok(info));
                    }
                    Err(e) => {
                        shared.state.store(STATE_IDLE, Ordering::Release);
                        let _ = resp.send(Err(e));
                    }
                }
            }
            DeckCommand::Play => {
                if decoder.is_some() {
                    shared.state.store(STATE_PLAYING, Ordering::Release);
                }
            }
            DeckCommand::Pause => {
                shared.state.store(STATE_PAUSED, Ordering::Release);
            }
            DeckCommand::Stop => {
                decoder = None;
                resampler = None;
                src_frames_consumed = 0;
                resampled.clear();
                ended = false;
                shared.state.store(STATE_IDLE, Ordering::Release);
                shared.position_ms.store(0, Ordering::Relaxed);
            }
            DeckCommand::Seek { ms, resp } => {
                match decoder.as_mut().map(|d| d.seek_ms(ms)) {
                    Some(Ok(actual)) => {
                        if let Some(r) = resampler.as_mut() {
                            r.reset();
                        }
                        producer = Some(mixer.fresh_producer(is_b));
                        resampled.clear();
                        ended = false;
                        let src_rate =
                            decoder.as_ref().map(|d| d.spec.sample_rate as u64).unwrap_or(1);
                        src_frames_consumed = actual as u64 * 1000 / src_rate.max(1);
                        shared.position_ms.store(actual, Ordering::Relaxed);
                        let _ = resp.send(Ok(actual));
                    }
                    Some(Err(e)) => {
                        let _ = resp.send(Err(e));
                    }
                    None => {
                        let _ = resp.send(Err(EngineError::invalid("deck not open")));
                    }
                }
            }
        }

        // main pump: decode -> resample -> ring while playing
        loop {
            // interleave command handling into the pump (never blocks audio)
            match rx.try_recv() {
                Ok(DeckCommand::Shutdown) => break 'outer,
                Ok(other) => {
                    // service it through the main loop head so every arm
                    // (including Open with its reply channel) runs fully
                    let forwarded = other;
                    // handle non-Open commands inline, queue Open back
                    match forwarded {
                        DeckCommand::Open { .. } => {
                            // rare during playback; fall back to main loop
                            // by pausing the pump for one iteration
                            handle_open_during_playback(
                                forwarded,
                                &mut decoder,
                                &mut resampler,
                                &mut producer,
                                &mut src_frames_consumed,
                                &mixer,
                                &fetcher,
                                &shared,
                                is_b,
                                output_rate,
                                &mut pcm,
                                &mut resampled,
                                &mut ended,
                            );
                        }
                        DeckCommand::Pause => {
                            shared.state.store(STATE_PAUSED, Ordering::Release);
                        }
                        DeckCommand::Stop => {
                            decoder = None;
                            resampler = None;
                            src_frames_consumed = 0;
                            resampled.clear();
                            ended = false;
                            shared.state.store(STATE_IDLE, Ordering::Release);
                        }
                        DeckCommand::Play => {}
                        DeckCommand::Seek { ms, resp } => {
                            match decoder.as_mut().map(|d| d.seek_ms(ms)) {
                                Some(Ok(actual)) => {
                                    if let Some(r) = resampler.as_mut() {
                                        r.reset();
                                    }
                                    producer = Some(mixer.fresh_producer(is_b));
                                    resampled.clear();
                                    ended = false;
                                    let src_rate = decoder
                                        .as_ref()
                                        .map(|d| d.spec.sample_rate as u64)
                                        .unwrap_or(1);
                                    src_frames_consumed =
                                        actual as u64 * 1000 / src_rate.max(1);
                                    shared.position_ms.store(actual, Ordering::Relaxed);
                                    let _ = resp.send(Ok(actual));
                                }
                                Some(Err(e)) => {
                                    let _ = resp.send(Err(e));
                                }
                                None => {
                                    let _ = resp.send(Err(EngineError::invalid(
                                        "deck not open",
                                    )));
                                }
                            }
                        }
                        DeckCommand::Shutdown => unreachable!(),
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => break 'outer,
            }

            if shared.state.load(Ordering::Acquire) != STATE_PLAYING {
                break; // back to the blocking wait
            }

            let (Some(dec), Some(res)) = (decoder.as_mut(), resampler.as_mut()) else {
                break;
            };
            let Some(prod) = producer.as_mut() else {
                break;
            };

            // Leftover from the previous packet goes in first. Decoding
            // more while samples are still waiting would either discard
            // them (sped-up, crackling audio) or grow the backlog.
            if !resampled.is_empty() {
                let pushed = push_some(prod, &resampled);
                resampled.drain(..pushed);
                if !resampled.is_empty() {
                    thread::park_timeout(Duration::from_millis(10));
                    continue;
                }
            }

            if ended {
                shared.state.store(STATE_ENDED, Ordering::Release);
                with_callback(&callback, |cb| {
                    cb.on_track_ended(if is_b { Deck::B } else { Deck::A })
                });
                break;
            }

            // wait for ring space (battery friendly: park, never spin;
            // the timeout only bounds command latency, the ring drains
            // far faster than this while playing)
            if prod.vacant_len() < out_channels * 64 {
                thread::park_timeout(Duration::from_millis(25));
                continue;
            }

            let frames = match dec.next_pcm_f32(&mut pcm) {
                Ok(f) => f,
                Err(e) => {
                    with_callback(&callback, |cb| {
                        cb.on_error(format!("decode: {e}"))
                    });
                    0
                }
            };

            if frames == 0 {
                // end of source: flush the resampler tail into the
                // leftover buffer; the loop head pushes it all into the
                // ring before reporting the track ended
                let _ = res.flush(&mut resampled);
                ended = true;
                continue;
            }

            let src_rate = dec.spec.sample_rate as u64;
            src_frames_consumed += frames as u64;
            shared
                .position_ms
                .store(src_frames_consumed * 1000 / src_rate.max(1), Ordering::Relaxed);

            res.push(&pcm);
            let _ = res.pull(&mut resampled);
            let pushed = push_some(prod, &resampled);
            resampled.drain(..pushed);
        }
    }
}

/// An Open arrived while the deck was pumping. Stop pumping, switch source.
#[allow(clippy::too_many_arguments)]
fn handle_open_during_playback(
    cmd: DeckCommand,
    decoder: &mut Option<Decoder>,
    resampler: &mut Option<StreamResampler>,
    producer: &mut Option<ringbuf::HeapProd<f32>>,
    src_frames_consumed: &mut u64,
    mixer: &Arc<CrossmixMixer>,
    fetcher: &Arc<StreamFetcher>,
    shared: &Arc<DeckShared>,
    is_b: bool,
    output_rate: u32,
    pcm: &mut Vec<f32>,
    resampled: &mut Vec<f32>,
    ended: &mut bool,
) {
    let DeckCommand::Open {
        source,
        producer: new_producer,
        resp,
    } = cmd
    else {
        return;
    };
    shared.state.store(STATE_OPENING, Ordering::Release);
    *decoder = None;
    *resampler = None;
    *src_frames_consumed = 0;
    resampled.clear();
    *ended = false;
    *producer = Some(new_producer);

    match open_source(fetcher, &source) {
        Ok(dec) => {
            let spec: TrackSpec = dec.spec.clone();
            let src_rate = spec.sample_rate;
            shared.duration_ms.store(0, Ordering::Relaxed);
            shared.position_ms.store(0, Ordering::Relaxed);
            *resampler = Some(
                StreamResampler::new(src_rate, output_rate, spec.channels.max(1) as usize, 1024)
                    .unwrap_or_else(|_| {
                        StreamResampler::new(src_rate, output_rate, 1, 1024)
                            .expect("1-channel resampler must construct")
                    }),
            );
            let info = TrackInfo {
                duration_ms: 0,
                sample_rate: spec.sample_rate,
                channels: spec.channels as u8,
                codec: spec.codec.clone(),
                frames: 0,
            };
            *decoder = Some(dec);
            shared.state.store(STATE_PAUSED, Ordering::Release);
            if let (Some(dec), Some(res), Some(prod)) =
                (decoder.as_mut(), resampler.as_mut(), producer.as_mut())
            {
                prebuffer(dec, res, mixer, is_b, prod, pcm, resampled);
            }
            let _ = resp.send(Ok(info));
        }
        Err(e) => {
            shared.state.store(STATE_IDLE, Ordering::Release);
            let _ = resp.send(Err(e));
        }
    }
}

/// Push as many samples as the ring currently has room for and return how
/// many went in. The caller keeps the remainder and retries once the output
/// has drained some room: samples must never be discarded here, or audio
/// time silently disappears (sped-up, crackling playback).
fn push_some(prod: &mut ringbuf::HeapProd<f32>, data: &[f32]) -> usize {
    use ringbuf::traits::Producer;
    let mut pushed = 0;
    for sample in data {
        if prod.try_push(*sample).is_err() {
            break; // ring full: caller retains the rest
        }
        pushed += 1;
    }
    pushed
}

/// Fill the deck ring with a head start (~60% of the buffer) so the first
/// `play` after `open` starts without a hitch.
fn prebuffer(
    decoder: &mut Decoder,
    resampler: &mut StreamResampler,
    mixer: &Arc<CrossmixMixer>,
    is_b: bool,
    producer: &mut ringbuf::HeapProd<f32>,
    pcm: &mut Vec<f32>,
    resampled: &mut Vec<f32>,
) {
    let mut budget = 256 * 1024usize; // hard cap: ~2.7 s of stereo 48 kHz
    loop {
        if mixer.deck_vacancy(is_b) < 2048 || budget == 0 {
            break;
        }
        match decoder.next_pcm_f32(pcm) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        resampler.push(pcm);
        let _ = resampler.pull(resampled);
        budget = budget.saturating_sub(resampled.len());
        let pushed = push_some(producer, resampled);
        resampled.drain(..pushed);
        if !resampled.is_empty() {
            break; // ring full; the pump drains the leftover first
        }
    }
}

fn open_source(
    fetcher: &Arc<StreamFetcher>,
    source: &AudioSource,
) -> EngineResult<Decoder> {
    match source {
        AudioSource::File { path } => Decoder::open_path(std::path::Path::new(path)),
        AudioSource::Url { url, headers } => {
            let hdrs: Vec<(String, String)> = headers
                .iter()
                .map(|h| (h.name.clone(), h.value.clone()))
                .collect();
            // decode while downloading; waiting for the whole throttled
            // youtube file first timed out and delayed takeover
            if let Some(path) = fetcher.cache().cached_path(url) {
                Decoder::open_path(&path)
            } else {
                let source = fetcher.open_range(url, &hdrs)?;
                Decoder::open_source(Box::new(source), None)
            }
        }
    }
}
