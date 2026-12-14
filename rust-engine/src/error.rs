// rust-engine — Mochy Music's Rust audio engine
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// This file is part of Mochy Music (https://github.com/realidkroo/Mochy-Music),
// a fork of ViviMusic built on Metrolist. Original code is Copyright (C) the
// Mochy Music authors (GPL-3.0); this Rust engine keeps their credit intact.

/// Error type surfaced to Kotlin through uniffi. Every variant is a plain
/// message so the Kotlin side can show it or log it without parsing.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum EngineError {
    #[error("io: {msg}")]
    Io { msg: String },

    #[error("decode: {msg}")]
    Decode { msg: String },

    #[error("unsupported: {msg}")]
    Unsupported { msg: String },

    #[error("network: {msg}")]
    Network { msg: String },

    #[error("output: {msg}")]
    Output { msg: String },

    #[error("invalid argument: {msg}")]
    Invalid { msg: String },
}

impl EngineError {
    pub fn io(msg: impl Into<String>) -> Self {
        EngineError::Io { msg: msg.into() }
    }

    pub fn decode(msg: impl Into<String>) -> Self {
        EngineError::Decode { msg: msg.into() }
    }

    pub fn unsupported(msg: impl Into<String>) -> Self {
        EngineError::Unsupported { msg: msg.into() }
    }

    pub fn network(msg: impl Into<String>) -> Self {
        EngineError::Network { msg: msg.into() }
    }

    pub fn output(msg: impl Into<String>) -> Self {
        EngineError::Output { msg: msg.into() }
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        EngineError::Invalid { msg: msg.into() }
    }
}

impl From<std::io::Error> for EngineError {
    fn from(e: std::io::Error) -> Self {
        EngineError::io(e.to_string())
    }
}

/// Result alias used across the engine.
pub type EngineResult<T> = Result<T, EngineError>;
