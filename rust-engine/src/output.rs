// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Low-latency audio output: Rust straight to Android's AAudio.
//!
//! Mochy already has a first-class native output stack — `libmochypass.so`
//! (USB DAC direct + exclusive AAudio) — which stays untouched. This module
//! is the engine's own path for normal playback.
//!
//! Implementation notes (why not oboe-rs by default):
//! * `oboe` (oboe-rs) 0.6.1 has been unmaintained since early 2023 and its
//!   build drags in a host cmake plus a full C++ compile of liboboe. That is
//!   heavy CI pain for zero runtime gain, because oboe itself is only a C++
//!   wrapper over the very same AAudio C API used here.
//! * So the engine talks to AAudio directly through `dlopen("libaaudio.so")`
//!   + a hand-written FFI table: no build-time dependency, no C++ toolchain,
//!   works with plain `cargo-ndk`. The `oboe-backend` cargo feature remains
//!   available for experiments (see Cargo.toml).
//! * AAudio exists since API 26 (Android 8.0). Mochy's minSdk is 24, so on
//!   Android 7 the engine simply reports "output unavailable" and playback
//!   keeps flowing through the existing Media3 sink — nothing regresses.
//! * The data callback pulls straight from the [`CrossmixMixer`]: no
//!   intermediate copy, no allocation, no lock.

use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use crate::error::{EngineError, EngineResult};
use crate::mixer::CrossmixMixer;

// ---- AAudio C API constants (aaudio/AudioStreamBase.h, stable since API 26)
const AAUDIO_OK: i32 = 0;
const AAUDIO_CALLBACK_RESULT_CONTINUE: i32 = 0;
const AAUDIO_FORMAT_PCM_FLOAT: i32 = 2;
const AAUDIO_SHARING_MODE_EXCLUSIVE: i32 = 1;
// a music player does not need instrument latency; power saving lets the
// hardware buffer grow so the CPU sleeps longer with the screen off
const AAUDIO_PERFORMANCE_MODE_POWER_SAVING: i32 = 11;

/// Opaque builder/stream handles from libaaudio.
#[repr(C)]
struct AAudioStreamBuilder {
    _unused: [u8; 0],
}
#[repr(C)]
struct AAudioStream {
    _unused: [u8; 0],
}

type AAudioStreamBuilderRef = *mut AAudioStreamBuilder;
type AAudioStreamRef = *mut AAudioStream;

type DataCallback =
    unsafe extern "C" fn(stream: AAudioStreamRef, user: *mut c_void, data: *mut c_void, frames: c_int) -> c_int;
type ErrorCallback =
    unsafe extern "C" fn(stream: AAudioStreamRef, user: *mut c_void, error: c_int);

/// The subset of the AAudio C API the engine needs, resolved at runtime.
struct AAudioApi {
    _lib: *mut c_void, // keeps the dlopen handle alive
    builder_new: unsafe extern "C" fn(*mut AAudioStreamBuilderRef) -> c_int,
    builder_set_sample_rate: unsafe extern "C" fn(AAudioStreamBuilderRef, c_int),
    builder_set_channel_count: unsafe extern "C" fn(AAudioStreamBuilderRef, c_int),
    builder_set_format: unsafe extern "C" fn(AAudioStreamBuilderRef, c_int),
    builder_set_sharing_mode: unsafe extern "C" fn(AAudioStreamBuilderRef, c_int),
    builder_set_performance_mode: unsafe extern "C" fn(AAudioStreamBuilderRef, c_int),
    builder_set_data_callback: unsafe extern "C" fn(AAudioStreamBuilderRef, DataCallback, *mut c_void),
    builder_set_error_callback: unsafe extern "C" fn(AAudioStreamBuilderRef, ErrorCallback, *mut c_void),
    builder_open: unsafe extern "C" fn(AAudioStreamBuilderRef, *mut AAudioStreamRef) -> c_int,
    builder_delete: unsafe extern "C" fn(AAudioStreamBuilderRef) -> c_int,
    stream_request_start: unsafe extern "C" fn(AAudioStreamRef) -> c_int,
    stream_request_stop: unsafe extern "C" fn(AAudioStreamRef) -> c_int,
    stream_close: unsafe extern "C" fn(AAudioStreamRef) -> c_int,
    stream_get_frames_per_burst: unsafe extern "C" fn(AAudioStreamRef) -> c_int,
    stream_set_buffer_size: unsafe extern "C" fn(AAudioStreamRef, c_int) -> c_int,
    stream_get_xrun_count: unsafe extern "C" fn(AAudioStreamRef) -> c_int,
}

// The dlopen handle and the resolved function pointers are written once
// during load and only read afterwards; dlsym-looked-up function pointers
// are safe to call from any thread.
unsafe impl Sync for AAudioApi {}
unsafe impl Send for AAudioApi {}

static AAUDIO_API: std::sync::OnceLock<&'static AAudioApi> = std::sync::OnceLock::new();

unsafe fn dlsym<T>(lib: *mut c_void, name: &[u8]) -> Option<T> {
    let cname = CString::new(name).ok()?;
    let sym = libc::dlsym(lib, cname.as_ptr());
    if sym.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy::<*mut c_void, T>(&sym))
    }
}

fn load_aaudio_api() -> Result<&'static AAudioApi, EngineError> {
    if let Some(api) = AAUDIO_API.get() {
        return Ok(api);
    }
    let lib_name = CString::new("libaaudio.so").unwrap();
    unsafe {
        let lib = libc::dlopen(lib_name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if lib.is_null() {
            return Err(EngineError::output(
                "libaaudio.so not available (Android < 8.0 or non-Android host)",
            ));
        }
        macro_rules! sym {
            ($name:expr) => {
                dlsym(lib, $name).ok_or_else(|| {
                    let err = libc::dlerror();
                    let msg = if err.is_null() { "no dlerror".to_string() } else { std::ffi::CStr::from_ptr(err).to_string_lossy().into_owned() };
                    EngineError::output(format!("missing {}: {}", String::from_utf8_lossy($name), msg))
                })?
            };
        }
        let api: &'static AAudioApi = Box::leak(Box::new(AAudioApi {
            _lib: lib,
            builder_new: sym!(b"AAudio_createStreamBuilder"),
            builder_set_sample_rate: sym!(b"AAudioStreamBuilder_setSampleRate"),
            builder_set_channel_count: sym!(b"AAudioStreamBuilder_setChannelCount"),
            builder_set_format: sym!(b"AAudioStreamBuilder_setFormat"),
            builder_set_sharing_mode: sym!(b"AAudioStreamBuilder_setSharingMode"),
            builder_set_performance_mode: sym!(b"AAudioStreamBuilder_setPerformanceMode"),
            builder_set_data_callback: sym!(b"AAudioStreamBuilder_setDataCallback"),
            builder_set_error_callback: sym!(b"AAudioStreamBuilder_setErrorCallback"),
            builder_open: sym!(b"AAudioStreamBuilder_openStream"),
            builder_delete: sym!(b"AAudioStreamBuilder_delete"),
            stream_request_start: sym!(b"AAudioStream_requestStart"),
            stream_request_stop: sym!(b"AAudioStream_requestStop"),
            stream_close: sym!(b"AAudioStream_close"),
            stream_get_frames_per_burst: sym!(b"AAudioStream_getFramesPerBurst"),
            stream_set_buffer_size: sym!(b"AAudioStream_setBufferSizeInFrames"),
            stream_get_xrun_count: sym!(b"AAudioStream_getXRunCount"),
        }));
        let _ = AAUDIO_API.set(api);
        Ok(api)
    }
}

/// Shared context handed to the AAudio callbacks.
struct CallbackCtx {
    mixer: Arc<CrossmixMixer>,
    channels: usize,
    disconnected: AtomicBool,
    last_error: AtomicU32,
}

unsafe extern "C" fn aaudio_data_callback(
    _stream: AAudioStreamRef,
    user: *mut c_void,
    audio_data: *mut c_void,
    num_frames: c_int,
) -> c_int {
    let ctx = &*(user as *const CallbackCtx);
    if num_frames <= 0 || audio_data.is_null() {
        return AAUDIO_CALLBACK_RESULT_CONTINUE;
    }
    let samples = num_frames as usize * ctx.channels;
    // AAudio hands us a buffer of f32 (format fixed to PCM_FLOAT at build)
    let buffer = slice::from_raw_parts_mut(audio_data as *mut f32, samples);
    ctx.mixer.mix_into(buffer);
    AAUDIO_CALLBACK_RESULT_CONTINUE
}

unsafe extern "C" fn aaudio_error_callback(
    _stream: AAudioStreamRef,
    user: *mut c_void,
    error: c_int,
) {
    let ctx = &*(user as *const CallbackCtx);
    ctx.disconnected.store(true, Ordering::Release);
    ctx.last_error.store(error as u32, Ordering::Relaxed);
}

/// A running AAudio output stream feeding from the mixer.
pub struct AAudioOutput {
    api: &'static AAudioApi,
    stream: AAudioStreamRef,
    ctx: *mut CallbackCtx,
    running: AtomicBool,
}

// The stream and context are used from AAudio's callback thread and from the
// engine thread on start/stop; access is coordinated through the running flag
// and AAudio's own stream lifecycle, which is thread-safe.
unsafe impl Send for AAudioOutput {}

impl AAudioOutput {
    /// Open and start a low-latency float stream from the mixer.
    pub fn start(
        mixer: Arc<CrossmixMixer>,
        sample_rate: u32,
        channels: u16,
    ) -> EngineResult<Box<AAudioOutput>> {
        let api = load_aaudio_api()?;
        let channels = channels.max(1);

        let ctx = Box::into_raw(Box::new(CallbackCtx {
            mixer,
            channels: channels as usize,
            disconnected: AtomicBool::new(false),
            last_error: AtomicU32::new(0),
        }));

        unsafe {
            let mut builder: AAudioStreamBuilderRef = std::ptr::null_mut();
            if (api.builder_new)(&mut builder) != AAUDIO_OK || builder.is_null() {
                drop(Box::from_raw(ctx));
                return Err(EngineError::output("AAudio_createStreamBuilder failed"));
            }

            (api.builder_set_sample_rate)(builder, sample_rate as c_int);
            (api.builder_set_channel_count)(builder, channels as c_int);
            (api.builder_set_format)(builder, AAUDIO_FORMAT_PCM_FLOAT);
            // exclusive first; if it is taken we still open fine (AAudio
            // falls back to shared inside openStream when asked politely)
            (api.builder_set_sharing_mode)(builder, AAUDIO_SHARING_MODE_EXCLUSIVE);
            (api.builder_set_performance_mode)(builder, AAUDIO_PERFORMANCE_MODE_POWER_SAVING);
            (api.builder_set_data_callback)(builder, aaudio_data_callback, ctx as *mut c_void);
            (api.builder_set_error_callback)(builder, aaudio_error_callback, ctx as *mut c_void);

            let mut stream: AAudioStreamRef = std::ptr::null_mut();
            let open_result = (api.builder_open)(builder, &mut stream);
            (api.builder_delete)(builder);
            if open_result != AAUDIO_OK || stream.is_null() {
                drop(Box::from_raw(ctx));
                return Err(EngineError::output(format!(
                    "AAudioStreamBuilder_openStream failed: result {open_result}"
                )));
            }

            // 2 bursts is the classic low-latency tradeoff; a small extra
            // margin absorbs the first mix after a transition
            let burst = (api.stream_get_frames_per_burst)(stream);
            if burst > 0 {
                (api.stream_set_buffer_size)(stream, burst.saturating_mul(3));
            }

            let start_result = (api.stream_request_start)(stream);
            if start_result != AAUDIO_OK {
                (api.stream_close)(stream);
                drop(Box::from_raw(ctx));
                return Err(EngineError::output(format!(
                    "AAudioStream_requestStart failed: result {start_result}"
                )));
            }

            Ok(Box::new(AAudioOutput {
                api,
                stream,
                ctx,
                running: AtomicBool::new(true),
            }))
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
            && !unsafe { &*self.ctx }.disconnected.load(Ordering::Acquire)
    }

    /// Hardware-reported xruns of this stream (diagnostics).
    pub fn xrun_count(&self) -> i32 {
        if !self.is_running() {
            return 0;
        }
        unsafe { (self.api.stream_get_xrun_count)(self.stream) }
    }

    pub fn stop(&mut self) {
        if self.running.swap(false, Ordering::AcqRel) {
            unsafe {
                (self.api.stream_request_stop)(self.stream);
                (self.api.stream_close)(self.stream);
                drop(Box::from_raw(self.ctx));
            }
            self.ctx = std::ptr::null_mut();
            self.stream = std::ptr::null_mut();
        }
    }
}

impl Drop for AAudioOutput {
    fn drop(&mut self) {
        self.stop();
    }
}
