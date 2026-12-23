//! One-shot, local recognition of an already authorized in-memory image.
//! No clipboard listener, persistence, network, or actions. Treat text as data.
#![forbid(unsafe_code)]

mod image;
mod worker;

use std::time::Duration;
pub use worker::{Control, Job, Ocr};

/// The desktop owner, not the recognition engine, attests to the source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    Unknown,
    Sensitive,
    NotRequested,
    RequestedNonSensitive,
}

#[derive(Default)]
pub enum Language {
    #[default]
    Auto,
    /// One explicit local language pack, e.g. `zh-Hans` or `en-US`.
    Tag(Box<str>),
}

pub struct Config {
    pub language: Language,
    /// Includes time spent in the queue and waiting for delivery.
    pub timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: Language::Auto,
            timeout: Duration::from_secs(10),
        }
    }
}

impl Config {
    fn validate(&self) -> Result<(), Error> {
        if self.timeout.is_zero() || self.timeout > Duration::from_secs(60) {
            return Err(Error::InvalidConfig);
        }
        // Bound the tag shape here; the engine owns the actual pack catalog.
        if let Language::Tag(tag) = &self.language {
            if tag.len() > 35 {
                return Err(Error::InvalidConfig);
            }
            let mut parts = tag.split('-');
            let primary = parts.next().unwrap_or_default();
            if !(2..=8).contains(&primary.len())
                || !primary.bytes().all(|b| b.is_ascii_alphabetic())
                || parts.any(|p| {
                    !(1..=8).contains(&p.len()) || !p.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            {
                return Err(Error::InvalidConfig);
            }
        }
        Ok(())
    }
}

/// Tightly packed, top-down 8-bit grayscale, composited onto white.
pub struct GrayImage {
    pub width: u32,
    pub height: u32,
    pub luma: Vec<u8>,
}

/// Pixel coordinates relative to the upper-left of the source raster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One line in reading order. Do not fabricate unavailable scores or boxes.
pub struct Region {
    pub text: String,
    /// Finite score in 0.0..=1.0, if reported by the engine.
    pub confidence: Option<f32>,
    pub bounds: Option<Bounds>,
}

pub struct OcrResult {
    pub job_id: u64,
    pub width: u32,
    pub height: u32,
    /// Nonblank lines joined with LF. Empty text is a valid no-match result.
    pub text: String,
    pub regions: Vec<Region>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Denied,
    InvalidConfig,
    LanguageUnavailable,
    UnsupportedFormat,
    InvalidImage,
    TooLarge,
    Busy,
    Cancelled,
    TimedOut,
    EngineFailed,
    Closed,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OCR: {self:?}")
    }
}

impl std::error::Error for Error {}

/// Implement only with a trusted on-device recognizer. Never upload pixels,
/// persist inputs, or execute recognized text. Poll `control` during long work.
pub trait Engine: Send + 'static {
    /// False rejects the request; never silently substitute a different pack.
    fn supports_language(&self, _tag: &str) -> bool {
        false
    }

    fn recognize(
        &mut self,
        image: &GrayImage,
        language: &Language,
        control: &Control,
    ) -> Result<Vec<Region>, Error>;
}

impl OcrResult {
    fn from_lines(job_id: u64, image: &GrayImage, mut regions: Vec<Region>) -> Result<Self, Error> {
        if regions.len() > 1024 {
            return Err(Error::TooLarge);
        }
        // Charge raw lines and separators before discarding whitespace.
        let mut remaining = 65_536usize;
        let mut text = String::new();
        for (index, line) in regions.iter().enumerate() {
            remaining = remaining
                .checked_sub(line.text.len() + usize::from(index != 0))
                .ok_or(Error::TooLarge)?;
            if line.confidence.is_some_and(|c| !(0.0..=1.0).contains(&c))
                || line.text.chars().any(|c| c.is_control() && c != '\t')
                || line.bounds.is_some_and(|b| {
                    b.width == 0
                        || b.height == 0
                        || b.x.saturating_add(b.width) > image.width
                        || b.y.saturating_add(b.height) > image.height
                })
            {
                return Err(Error::EngineFailed);
            }
            if !line.text.trim().is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&line.text);
            }
        }
        if crate::privacy::sensitive(&text) {
            return Err(Error::Denied);
        }
        regions.retain(|r| !r.text.trim().is_empty());
        Ok(Self {
            job_id,
            width: image.width,
            height: image.height,
            text,
            regions,
        })
    }
}
