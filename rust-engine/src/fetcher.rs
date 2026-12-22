// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Http stream fetcher for the engine (ureq + rustls with the ring provider).
//!
//! Design goals, straight from the rust-engine plan:
//! - **power friendly pre-buffering**: the next song's stream is fetched on a
//!   plain background thread into the disk cache in large sequential chunks,
//!   then decoded from disk. No polling loops, no wake locks held, no idle
//!   sockets between songs — the thread simply exits when the fetch is done.
//! - **no JVM networking**: no OkHttp/Ktor involvement on the engine path,
//!   so no extra threads, buffers or GC pressure for the same bytes.
//! - **battery-friendly TLS**: rustls with the `ring` provider builds and
//!   runs lean on arm64; no OpenSSL, no aws-lc cmake chain.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Once;
use std::time::Duration;

use crate::cache::CacheManager;
use crate::error::{EngineError, EngineResult};

const USER_AGENT: &str = concat!(
    "MochyMusic/",
    env!("CARGO_PKG_VERSION"),
    " (RustEngine; Android; +https://github.com/realidkroo/Mochy-Music)"
);

static TLS_INIT: Once = Once::new();

/// Install the ring crypto provider for rustls exactly once. ureq is built
/// with `rustls-no-provider` on purpose (see Cargo.toml), so the engine
/// controls which provider runs — this keeps the NDK build cmake-free.
fn ensure_tls() {
    TLS_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub struct StreamFetcher {
    agent: ureq::Agent,
    cache: Arc<CacheManager>,
}

impl StreamFetcher {
    pub fn new(cache: Arc<CacheManager>) -> Self {
        ensure_tls();
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            // no global timeout: a throttled youtube download of a whole song
            // legitimately takes over 30s (phone report 2026-12-14)
            .max_idle_connections(1) // one keep-alive socket is plenty for music
            .build();
        StreamFetcher {
            agent: config.into(),
            cache,
        }
    }

    /// Fetch `url` into the disk cache (or take it from there if already
    /// cached) and return the local path the decoder should open.
    pub fn fetch_to_cache(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> EngineResult<PathBuf> {
        if let Some(path) = self.cache.cached_path(url) {
            return Ok(path);
        }

        // googlevideo cuts long single GETs partway (phone report
        // 2026-12-22, preload peer-disconnected at 57 s), so download
        // through the same piece-wise RangeSource the decks use, and
        // retry a dropped connection a couple of times; store()
        // truncates the .part file on each attempt
        let mut last_err = None;
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(700 * attempt));
            }
            let mut reader = self.open_range(url, headers)?;
            match self.cache.store(url, &mut reader) {
                Ok(path) => return Ok(path),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.expect("at least one attempt"))
    }

    /// Pre-buffer the next song in the background. Returns immediately; the
    /// caller learns the outcome through the preload callback events.
    pub fn preload(&self, url: String, headers: Vec<(String, String)>) {
        let agent = self.agent.clone();
        let cache = Arc::clone(&self.cache);
        std::thread::Builder::new()
            .name("mochy-preload".into())
            .spawn(move || {
                if let Some(path) = cache.cached_path(&url) {
                    let _ = std::fs::metadata(&path); // already there
                    return;
                }
                let mut request = agent.get(&url);
                for (name, value) in &headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                match request.call() {
                    Ok(response) => {
                        if response.status().as_u16() < 400 {
                            let mut reader = response.into_body().into_reader();
                            let _ = cache.store(&url, &mut reader);
                        }
                    }
                    Err(_) => { /* the deck's own fetch will surface the error */ }
                }
            })
            .ok();
    }

    pub fn cache(&self) -> &CacheManager {
        &self.cache
    }
}


/// A media source that decodes while the download is still running: a
/// background thread writes the cache .part file, reads wait for bytes that
/// have not arrived yet, seeks inside the downloaded prefix are instant.
pub struct GrowingSource {
    file: std::fs::File,
    pos: u64,
    state: std::sync::Arc<(std::sync::Mutex<GrowingState>, std::sync::Condvar)>,
}

#[derive(Default)]
struct GrowingState {
    downloaded: u64,
    total: Option<u64>,
    done: bool,
    error: Option<String>,
}

impl GrowingSource {
    fn wait_for(&self, pos: u64) -> std::io::Result<bool> {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        loop {
            if pos < state.downloaded {
                return Ok(true);
            }
            if let Some(e) = &state.error {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, e.clone()));
            }
            if state.done {
                return Ok(false);
            }
            let (guard, timeout) = cvar
                .wait_timeout(state, Duration::from_secs(30))
                .unwrap();
            state = guard;
            if timeout.timed_out() && pos >= state.downloaded && !state.done {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "stream download stalled",
                ));
            }
        }
    }
}

impl std::io::Read for GrowingSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.wait_for(self.pos)? {
            return Ok(0);
        }
        use std::io::{Read as _, Seek as _};
        self.file.seek(std::io::SeekFrom::Start(self.pos))?;
        let n = self.file.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for GrowingSource {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let (lock, _) = &*self.state;
        let state = lock.lock().unwrap();
        let target = match pos {
            std::io::SeekFrom::Start(n) => n as i64,
            std::io::SeekFrom::Current(n) => self.pos as i64 + n,
            std::io::SeekFrom::End(n) => match state.total {
                Some(total) => total as i64 + n,
                None => state.downloaded as i64 + n,
            },
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

impl symphonia::core::io::MediaSource for GrowingSource {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        let (lock, _) = &*self.state;
        lock.lock().unwrap().total
    }
}

impl StreamFetcher {
    /// Start downloading `url` into the cache in the background and return a
    /// source the decoder can read from immediately.
    pub fn open_streaming(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> EngineResult<GrowingSource> {
        use std::io::Write as _;
        let part_path = self.cache.part_path(url);
        // create/truncate now so the reader can open it before bytes land
        std::fs::File::create(&part_path)
            .map_err(|e| EngineError::io(format!("cache write: {e}")))?;
        let file = std::fs::File::open(&part_path)
            .map_err(|e| EngineError::io(format!("cache read: {e}")))?;

        let state = std::sync::Arc::new((
            std::sync::Mutex::new(GrowingState::default()),
            std::sync::Condvar::new(),
        ));
        let thread_state = std::sync::Arc::clone(&state);
        let agent = self.agent.clone();
        let cache = std::sync::Arc::clone(&self.cache);
        let url_owned = url.to_string();
        let headers_owned: Vec<(String, String)> = headers.to_vec();
        std::thread::Builder::new()
            .name("mochy-stream".into())
            .spawn(move || {
                let finish = |state: &std::sync::Arc<(std::sync::Mutex<GrowingState>, std::sync::Condvar)>,
                              error: Option<String>| {
                    let (lock, cvar) = &**state;
                    let mut guard = lock.lock().unwrap();
                    guard.done = true;
                    guard.error = error;
                    cvar.notify_all();
                };
                let mut request = agent.get(&url_owned);
                for (name, value) in &headers_owned {
                    request = request.header(name.as_str(), value.as_str());
                }
                let response = match request.call() {
                    Ok(r) if r.status().as_u16() < 400 => r,
                    Ok(r) => {
                        finish(&thread_state, Some(format!("GET status {}", r.status())));
                        return;
                    }
                    Err(e) => {
                        finish(&thread_state, Some(format!("GET: {e}")));
                        return;
                    }
                };
                if let Some(len) = response
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    let (lock, cvar) = &*thread_state;
                    lock.lock().unwrap().total = Some(len);
                    cvar.notify_all();
                }
                let mut reader = response.into_body().into_reader();
                let mut out = match std::fs::OpenOptions::new().write(true).open(&part_path) {
                    Ok(f) => f,
                    Err(e) => {
                        finish(&thread_state, Some(format!("cache write: {e}")));
                        return;
                    }
                };
                let mut buf = vec![0u8; 256 * 1024];
                let mut total: u64 = 0;
                loop {
                    match std::io::Read::read(&mut reader, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if out.write_all(&buf[..n]).is_err() {
                                finish(&thread_state, Some("cache write failed".into()));
                                return;
                            }
                            total += n as u64;
                            let (lock, cvar) = &*thread_state;
                            lock.lock().unwrap().downloaded = total;
                            cvar.notify_all();
                        }
                        Err(e) => {
                            finish(&thread_state, Some(format!("stream read: {e}")));
                            return;
                        }
                    }
                }
                let _ = out.sync_all();
                drop(out);
                cache.finalize_part(&url_owned, total);
                finish(&thread_state, None);
            })
            .map_err(|e| EngineError::io(format!("stream thread: {e}")))?;

        Ok(GrowingSource { file, pos: 0, state })
    }
}

/// HTTP Range media source: reads fetch 256 KB windows on demand, so a
/// decoder probing the container index at the end of the file gets those
/// bytes directly instead of waiting for a sequential download to arrive
/// there (phone report 2026-12-14, deck open timed out at 60s).
pub struct RangeSource {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(String, String)>,
    pos: u64,
    total: Option<u64>,
    chunk: Vec<u8>,
    chunk_start: u64,
}

const RANGE_CHUNK: u64 = 1024 * 1024;

impl RangeSource {
    fn fetch_window(&mut self, start: u64) -> std::io::Result<()> {
        let mut end = start + RANGE_CHUNK - 1;
        if let Some(total) = self.total {
            if start >= total {
                self.chunk = Vec::new();
                self.chunk_start = start;
                return Ok(());
            }
            end = end.min(total - 1);
        }
        // googlevideo serves long reads in pieces addressed by a `range`
        // query parameter; plain Range-header windows get refused partway
        // through the song (~1 MB in, phone report 2026-12-19). Relentless'
        // own ChunkedStreams fetches exactly this way.
        // Exactly like Relentless' ChunkedStreams: only add the piece
        // parameter when the URL does not already carry one. A URL that
        // arrives with its own range is left untouched and read with a
        // plain Range header instead.
        let piece_mode = self.url.contains("googlevideo.com")
            && query_param_u64(&self.url, "range").is_none()
            && !self.url.contains("&range=")
            && !self.url.contains("?range=");
        let url = if piece_mode {
            let sep = if self.url.contains('?') { '&' } else { '?' };
            format!("{}{sep}range={start}-{end}", self.url)
        } else {
            self.url.clone()
        };
        let mut request = self.agent.get(&url);
        if !piece_mode {
            request = request.header("Range", format!("bytes={start}-{end}"));
        }
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request
            .call()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("range GET: {e}")))?;
        let status = response.status().as_u16();
        if status >= 400 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("range GET status {status}"),
            ));
        }
        if let Some(range) = response
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
        {
            // bytes start-end/total
            if let Some(total) = range.rsplit('/').next().and_then(|t| t.parse::<u64>().ok()) {
                self.total = Some(total);
            }
        } else if let Some(len) = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
        {
            // In piece mode a 200 carries only this piece; the song's
            // length comes from the URL's clen parameter instead.
            if status == 200 && !piece_mode {
                self.total = Some(len);
            }
        }
        if self.total.is_none() {
            self.total = query_param_u64(&self.url, "clen");
        }
        let mut reader = response.into_body().into_reader();
        let mut buf = Vec::new();
        // piece mode already returns exactly the requested window, and a
        // 206/content-range response starts at the offset too; only a plain
        // 200 full-body response needs skipping to the offset
        if status == 200 && start > 0 && !piece_mode {
            // server ignored the range: skip to the wanted offset
            use std::io::Read as _;
            let mut remaining = start;
            let mut skip = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let want = remaining.min(skip.len() as u64) as usize;
                let n = reader.read(&mut skip[..want])?;
                if n == 0 {
                    break;
                }
                remaining -= n as u64;
            }
        }
        use std::io::Read as _;
        reader
            .by_ref()
            .take(RANGE_CHUNK)
            .read_to_end(&mut buf)?;
        self.chunk = buf;
        self.chunk_start = start;
        Ok(())
    }

    fn ensure_total(&mut self) -> std::io::Result<()> {
        if self.total.is_none() {
            let keep = self.pos;
            self.fetch_window(0)?;
            self.pos = keep;
        }
        Ok(())
    }
}

impl std::io::Read for RangeSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(total) = self.total {
            if self.pos >= total {
                return Ok(0);
            }
        }
        let in_chunk = self.pos >= self.chunk_start
            && self.pos < self.chunk_start + self.chunk.len() as u64;
        if !in_chunk {
            self.fetch_window(self.pos)?;
            if self.chunk.is_empty() {
                return Ok(0);
            }
        }
        let offset = (self.pos - self.chunk_start) as usize;
        let available = &self.chunk[offset..];
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for RangeSource {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let target = match pos {
            std::io::SeekFrom::Start(n) => n as i64,
            std::io::SeekFrom::Current(n) => self.pos as i64 + n,
            std::io::SeekFrom::End(n) => {
                self.ensure_total()?;
                self.total.unwrap_or(0) as i64 + n
            }
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

impl symphonia::core::io::MediaSource for RangeSource {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        self.total
    }
}

fn query_param_u64(url: &str, name: &str) -> Option<u64> {
    let query = url.split('?').nth(1)?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == name {
            v.parse::<u64>().ok()
        } else {
            None
        }
    })
}

impl StreamFetcher {
    pub fn open_range(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> EngineResult<RangeSource> {
        Ok(RangeSource {
            agent: self.agent.clone(),
            url: url.to_string(),
            headers: headers.to_vec(),
            pos: 0,
            total: query_param_u64(url, "clen"),
            chunk: Vec::new(),
            chunk_start: 0,
        })
    }
}
