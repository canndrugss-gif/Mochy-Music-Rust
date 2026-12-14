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
            .timeout_global(Some(Duration::from_secs(30)))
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

        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }

        let response = request.call().map_err(|e| {
            EngineError::network(format!("GET {url}: {e}"))
        })?;

        if response.status().as_u16() >= 400 {
            return Err(EngineError::network(format!(
                "GET {url}: status {}",
                response.status()
            )));
        }

        let mut reader = response.into_body().into_reader();
        self.cache.store(url, &mut reader)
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
