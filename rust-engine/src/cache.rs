// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

//! Size-capped LRU disk cache for pre-buffered streams.
//!
//! The Kotlin side hands the engine a cache directory (Context.cacheDir —
//! Android reclaims it when storage runs low, exactly where a cache belongs).
//! Streams fetched by [`crate::fetcher`] are written here first and decoded
//! from disk afterwards: sequential file I/O on flash is cheap and lets the
//! radio and CPU go back to sleep between chunks, which is the point of the
//! "power friendly pre-buffering" requirement.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::error::{EngineError, EngineResult};

const CACHE_EXT: &str = "mochycache";

struct Entry {
    path: PathBuf,
    size: u64,
    last_used: SystemTime,
}

pub struct CacheManager {
    dir: PathBuf,
    max_bytes: u64,
    index: Mutex<HashMap<String, Entry>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl CacheManager {
    /// Open (and lazily create) the cache. Existing files are indexed so the
    /// cache survives engine restarts.
    pub fn new(dir: impl AsRef<Path>, max_bytes: u64) -> EngineResult<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)
            .map_err(|e| EngineError::io(format!("cache dir {}: {e}", dir.display())))?;

        let mut index = HashMap::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for file in rd.flatten() {
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some(CACHE_EXT) {
                    continue;
                }
                if let Some((key, size, mtime)) = stat_entry(&path) {
                    index.insert(
                        key,
                        Entry {
                            path,
                            size,
                            last_used: mtime,
                        },
                    );
                }
            }
        }

        Ok(CacheManager {
            dir,
            max_bytes: max_bytes.max(16 * 1024 * 1024),
            index: Mutex::new(index),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    /// Stable cache file name for a stream URL (SipHash of the URL).
    pub fn key_for(url: &str) -> String {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        url.hash(&mut hasher);
        format!("{:016x}.{CACHE_EXT}", hasher.finish())
    }

    /// Path of a cached stream if present; counts a hit or a miss.
    pub fn cached_path(&self, url: &str) -> Option<PathBuf> {
        let key = CacheManager::key_for(url);
        let mut index = self.index.lock().ok()?;
        match index.get_mut(&key) {
            Some(entry) => {
                if entry.path.exists() {
                    entry.last_used = SystemTime::now();
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    Some(entry.path.clone())
                } else {
                    index.remove(&key);
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Stream `reader` into the cache under `url`, then return the path.
    /// The write goes to a `.part` file first and is renamed at the end, so a
    /// killed fetch never poisons the cache with a half file.
    pub fn store(
        &self,
        url: &str,
        reader: &mut dyn Read,
    ) -> EngineResult<PathBuf> {
        let key = CacheManager::key_for(url);
        let final_path = self.dir.join(&key);
        let part_path = self.dir.join(format!("{key}.part"));

        let mut file: File = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
            .map_err(|e| EngineError::io(format!("cache write: {e}")))?;

        // large sequential chunks: the radio wakes, pulls a big block, and goes
        // back to sleep instead of staying in a high-power state for drips
        let mut buf = vec![0u8; 256 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| EngineError::network(format!("stream read: {e}")))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| EngineError::io(format!("cache write: {e}")))?;
            total += n as u64;
            // enforce the cap while streaming so a huge stream cannot fill the disk
            if total > self.max_bytes {
                let _ = fs::remove_file(&part_path);
                return Err(EngineError::network(format!(
                    "stream larger than cache cap ({} bytes)",
                    self.max_bytes
                )));
            }
        }
        file.sync_all().ok();
        drop(file);

        fs::rename(&part_path, &final_path)
            .map_err(|e| EngineError::io(format!("cache rename: {e}")))?;

        if let Ok(mut index) = self.index.lock() {
            index.insert(
                key,
                Entry {
                    path: final_path.clone(),
                    size: total,
                    last_used: SystemTime::now(),
                },
            );
        }
        self.evict();
        Ok(final_path)
    }

    pub fn part_path(&self, url: &str) -> PathBuf {
        self.dir.join(format!("{}.part", CacheManager::key_for(url)))
    }

    /// Promote a finished .part download into the cache index.
    pub fn finalize_part(&self, url: &str, total: u64) {
        let key = CacheManager::key_for(url);
        let final_path = self.dir.join(&key);
        let part_path = self.dir.join(format!("{key}.part"));
        if fs::rename(&part_path, &final_path).is_ok() {
            if let Ok(mut index) = self.index.lock() {
                index.insert(key, Entry { path: final_path, size: total, last_used: SystemTime::now() });
            }
            self.evict();
        }
    }

    /// Drop least-recently-used files until the cache fits its cap.
    fn evict(&self) {
        let Ok(mut index) = self.index.lock() else {
            return;
        };
        let total: u64 = index.values().map(|e| e.size).sum();
        if total <= self.max_bytes {
            return;
        }
        let mut victims: Vec<(SystemTime, String)> = index
            .iter()
            .map(|(k, e)| (e.last_used, k.clone()))
            .collect();
        victims.sort();
        let mut running = total;
        for (_, key) in victims {
            if running <= self.max_bytes {
                break;
            }
            if let Some(entry) = index.remove(&key) {
                running = running.saturating_sub(entry.size);
                let _ = fs::remove_file(&entry.path);
            }
        }
    }

    /// Wipe the whole cache directory.
    pub fn clear(&self) {
        if let Ok(mut index) = self.index.lock() {
            for entry in index.values() {
                let _ = fs::remove_file(&entry.path);
            }
            index.clear();
        }
    }

    pub fn stats(&self) -> (u64, u64, u64, u64) {
        // (files, bytes, hits, misses)
        let index = self.index.lock();
        match index {
            Ok(guard) => (
                guard.len() as u64,
                guard.values().map(|e| e.size).sum(),
                self.hits.load(Ordering::Relaxed),
                self.misses.load(Ordering::Relaxed),
            ),
            Err(_) => (
                0,
                0,
                self.hits.load(Ordering::Relaxed),
                self.misses.load(Ordering::Relaxed),
            ),
        }
    }
}

fn stat_entry(path: &Path) -> Option<(String, u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    let key = path.file_name()?.to_str()?.to_string();
    Some((
        key,
        meta.len(),
        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    ))
}
