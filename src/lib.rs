//! BurnOS desktop. All platform-independent behavior lives in this crate.
pub mod speech;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};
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
pub mod brain;
pub mod commands;
pub mod desktop;
pub mod harness;
pub mod orb;
pub mod platform;
pub mod store;
pub mod tools;
pub mod ui;
pub mod voice;
