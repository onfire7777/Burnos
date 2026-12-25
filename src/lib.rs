//! BurnOS desktop. All platform-independent behavior lives in this crate.
pub mod registry;
pub mod adapters;
pub mod speaker;
pub mod speech;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};
pub fn hash_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn hash_file(path: &Path) -> Result<String> {
    let mut input = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
#[cfg(any(target_os = "macos", windows))]
pub mod app;
pub mod board;
pub mod brain;
#[doc(hidden)]
pub mod browser_runtime;
pub mod clipboard_history;
mod cloud;
pub mod commands;
pub mod continuity;
pub mod desktop;
pub mod gateways;
pub mod harness;
#[doc(hidden)]
pub mod intent;
pub mod kokoro;
mod mcp;
pub mod memory;
pub mod models;
pub mod ocr;
pub mod office;
pub mod orb;
pub mod orchestration;
pub mod paperclip;
pub mod phonemes;
pub mod platform;
mod privacy;
pub mod scheduler;
pub mod store;
pub mod teams;
pub mod tools;
pub mod ui;
pub mod updater;
pub mod usage;
pub mod vad;
pub mod voice;
mod web;
