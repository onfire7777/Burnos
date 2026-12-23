//! Identity-bound validation for packaged Kokoro v0.19 voice cues and
//! welcome/preview voice continuity.
//!
//! Packaged cue files store fixed application prompts only. Each file binds its
//! PCM payload to the exact model version (`v0.19`), prompt wording, legacy
//! voice style, sample rate (`24_000` Hz), and playback speed (`100`%).
//!
//! Any mismatch, legacy unbound format, silent clip, truncated clip, non-default
//! speed, or non-cacheable prompt routes back to the existing live render path
//! for the exact requested voice—never substituting Original (`af`) and never
//! re-trimming validated PCM samples.

use std::{
    error::Error,
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

/// Pinned English Kokoro model version for BurnOS packaged cues.
pub const MODEL_VERSION: &str = "v0.19";

/// Fixed output sample rate for Kokoro v0.19 audio (24 kHz mono).
pub const SAMPLE_RATE: u32 = 24_000;

/// Default playback speed percentage (100% = 1.0x). Only speed 100 cues may be cached.
pub const DEFAULT_SPEED: u16 = 100;

/// Minimum supported user playback speed percentage.
pub const MIN_SPEED: u16 = 70;

/// Maximum supported user playback speed percentage.
pub const MAX_SPEED: u16 = 150;

/// Maximum cue duration in seconds (matches the `24 * RATE` byte PCM budget).
pub const MAX_CUE_SECONDS: usize = 12;

/// Maximum number of 16-bit mono PCM samples permitted in a packaged cue.
pub const MAX_CUE_SAMPLES: usize = MAX_CUE_SECONDS * SAMPLE_RATE as usize;

/// Maximum raw PCM byte length permitted in a packaged cue.
pub const MAX_CUE_PCM_BYTES: usize = MAX_CUE_SAMPLES * 2;

/// Magic header identifying an identity-bound BurnOS cue file.
pub const CUE_MAGIC: [u8; 8] = *b"BOSCUE01";

/// Binary envelope format version.
pub const ENVELOPE_VERSION: u16 = 1;

/// Domain separation prefix for the authenticated cue digest.
const DIGEST_DOMAIN: &[u8] = b"burnos.kokoro.cue_identity.v1\0";

/// Maximum serialized metadata overhead allowed in a cue envelope.
const MAX_ENVELOPE_HEADER_BYTES: usize = 4096;

/// Hard read limit for a single cue file on disk.
const MAX_ENVELOPE_BYTES: u64 = (MAX_ENVELOPE_HEADER_BYTES + MAX_CUE_PCM_BYTES) as u64;

/// Minimum peak absolute PCM amplitude required for a cue to count as audible.
pub const MIN_AUDIBLE_PEAK: u16 = 256;

/// Sample amplitude threshold used to count active speech energy.
pub const ACTIVE_SAMPLE_THRESHOLD: u16 = 128;

/// Minimum number of active (non-silent) samples required in a usable cue (50 ms at 24 kHz).
pub const MIN_ACTIVE_SAMPLES: usize = 1_200;

/// Absolute minimum total sample count for any usable spoken cue (100 ms at 24 kHz).
pub const MIN_CUE_SAMPLES: usize = 2_400;

/// Conservative minimum samples per word to reject visibly truncated clips (50 ms/word at 24 kHz).
pub const MIN_SAMPLES_PER_WORD: usize = 1_200;

/// Legacy Kokoro v0.19 voice IDs in the exact immutable pack order.
pub const LEGACY_VOICE_IDS: [&str; 11] = [
    "af",
    "af_bella",
    "af_nicole",
    "af_sarah",
    "af_sky",
    "am_adam",
    "am_michael",
    "bf_emma",
    "bf_isabella",
    "bm_george",
    "bm_lewis",
];

/// Display names aligned 1-to-1 with [`LEGACY_VOICE_IDS`].
pub const LEGACY_VOICE_NAMES: [&str; 11] = [
    "Original", "Bella", "Nicole", "Sarah", "Sky", "Adam", "Michael", "Emma", "Isabella", "George",
    "Lewis",
];

/// Fixed welcome prompt (exact wording preserved).
pub const HELLO: &str = "Hi, I’m BurnOS. I’m running on this computer. What can I help with?";

/// Fixed readiness prompt (exact wording preserved).
pub const READY: &str = "I hear you. What would you like to do first?";

/// Fixed account-free setup prompt (exact wording preserved).
pub const SETUP: &str = "We can start here without an account. You can change my voice or connect another model whenever you like.";

/// Fixed settings overview prompt (exact wording preserved).
pub const SETTINGS: &str = "You can change my voice, volume, or how long I wait when you pause.";

/// Fixed voice preview prompt (exact wording preserved).
pub const PREVIEW: &str = "Here’s how I sound. Would you like to keep this voice?";

/// Fixed voice confirmation prompt (exact wording preserved).
pub const CONFIRM: &str = "I'll use this voice from now on.";

/// Fixed spoken notice when a voice preview is cancelled (never cached as a fixed cue).
pub const CANCEL_PREVIEW_REPLY: &str = "Your voice hasn't changed.";

/// Fixed cues packaged for Original (`af`, index 0) only.
pub const ORIGINAL_ONLY_CUES: [&str; 8] = [
    HELLO,
    READY,
    SETUP,
    SETTINGS,
    "I hear you.",
    "Listening.",
    "Settings saved.",
    "Stopped.",
];

/// Fixed cues packaged across all eleven legacy Kokoro v0.19 voices.
pub const ALL_VOICE_CUES: [&str; 2] = [PREVIEW, CONFIRM];

/// Logical category of an allowlisted fixed cue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CueKind {
    Welcome,
    Onboarding,
    Settings,
    Status,
    Preview,
    Confirmation,
}

/// Strictly look up a legacy Kokoro v0.19 voice ID by pack index.
///
/// Never migrates or substitutes another voice for out-of-range indices.
pub fn voice_id_by_index(index: usize) -> Option<&'static str> {
    LEGACY_VOICE_IDS.get(index).copied()
}

/// Strictly look up the legacy pack index for an exact Kokoro v0.19 voice ID.
///
/// Never migrates renamed, unknown, or differently cased IDs.
pub fn voice_index_by_id(id: &str) -> Option<usize> {
    LEGACY_VOICE_IDS.iter().position(|&voice| voice == id)
}

/// Classify an exact fixed cue prompt. Returns `None` for any personal or
/// dynamic text, or for altered punctuation/whitespace.
pub fn cue_kind(prompt: &str) -> Option<CueKind> {
    match prompt {
        HELLO => Some(CueKind::Welcome),
        READY | SETUP => Some(CueKind::Onboarding),
        SETTINGS => Some(CueKind::Settings),
        "I hear you." | "Listening." | "Settings saved." | "Stopped." => Some(CueKind::Status),
        PREVIEW => Some(CueKind::Preview),
        CONFIRM => Some(CueKind::Confirmation),
        _ => None,
    }
}

/// Return whether `(voice_index, prompt)` is part of the fixed packaged cue allowlist.
///
/// Personal text and non-Original requests for Original-only cues are never cached.
pub fn is_cacheable_cue(voice_index: usize, prompt: &str) -> bool {
    if voice_index >= LEGACY_VOICE_IDS.len() {
        return false;
    }
    if ALL_VOICE_CUES.contains(&prompt) {
        return true;
    }
    voice_index == 0 && ORIGINAL_ONLY_CUES.contains(&prompt)
}

/// Conservative minimum sample count required for a fixed cue at 24 kHz so
/// truncated clips are rejected without false positives on natural speech.
pub fn min_usable_samples(prompt: &str) -> usize {
    let words = prompt.split_whitespace().count().max(1);
    words
        .saturating_mul(MIN_SAMPLES_PER_WORD)
        .max(MIN_CUE_SAMPLES)
}

/// Complete, authenticated identity of a packaged Kokoro v0.19 cue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CueIdentity {
    pub model_version: String,
    pub voice_index: usize,
    pub voice_id: &'static str,
    pub sample_rate: u32,
    pub speed: u16,
    pub prompt: String,
}

impl CueIdentity {
    /// Construct a validated fixed cue identity for Kokoro v0.19 at 24 kHz and speed 100.
    pub fn fixed(
        voice_index: usize,
        speed: u16,
        sample_rate: u32,
        prompt: &str,
    ) -> Result<Self, CueError> {
        let voice_id =
            voice_id_by_index(voice_index).ok_or(CueError::UnknownVoiceIndex(voice_index))?;
        if sample_rate != SAMPLE_RATE {
            return Err(CueError::UnsupportedSampleRate(sample_rate));
        }
        if speed != DEFAULT_SPEED {
            return Err(CueError::NonDefaultSpeed(speed));
        }
        if !is_cacheable_cue(voice_index, prompt) {
            return Err(CueError::NotCacheablePrompt);
        }
        Ok(Self {
            model_version: MODEL_VERSION.to_owned(),
            voice_index,
            voice_id,
            sample_rate,
            speed,
            prompt: prompt.to_owned(),
        })
    }

    /// Return the fixed cue category for this identity.
    pub fn kind(&self) -> Option<CueKind> {
        cue_kind(&self.prompt)
    }

    /// Deterministic filename stem matching BurnOS's `cues/<sha256>.pcm` layout.
    pub fn cache_key(&self) -> String {
        sha256_hex(format!("v019/{}/{}", self.voice_index, self.prompt).as_bytes())
    }

    /// On-disk path inside `<root>/cues/`.
    pub fn cache_path(&self, root: &Path) -> PathBuf {
        root.join("cues").join(format!("{}.pcm", self.cache_key()))
    }
}

/// Speech request evaluated against the identity-bound cue cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CueRequest<'a> {
    pub model_version: &'a str,
    pub voice_index: usize,
    pub speed: u16,
    pub sample_rate: u32,
    pub text: &'a str,
}

impl<'a> CueRequest<'a> {
    /// Build a standard Kokoro v0.19 24 kHz request for `voice_index`, `speed`, and `text`.
    pub fn standard(voice_index: usize, speed: u16, text: &'a str) -> Self {
        Self {
            model_version: MODEL_VERSION,
            voice_index,
            speed,
            sample_rate: SAMPLE_RATE,
            text,
        }
    }
}

/// Verified cue audio returned verbatim in its exact original sample order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedCueClip {
    pub identity: CueIdentity,
    pub sample_rate: u32,
    pub samples: Vec<i16>,
}

/// Target parameters for falling back to the existing live Kokoro render path.
///
/// Always preserves the exact requested voice—never substituting Original (`af`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRenderTarget {
    pub model_version: String,
    pub voice_index: usize,
    pub voice_id: &'static str,
    pub speed: u16,
    pub sample_rate: u32,
    pub text: String,
}

/// Specific field mismatch found inside a decoded cue envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityMismatch {
    ModelVersion {
        expected: String,
        found: String,
    },
    VoiceIndex {
        expected: usize,
        found: usize,
    },
    VoiceId {
        expected: &'static str,
        found: String,
    },
    SampleRate {
        expected: u32,
        found: u32,
    },
    Speed {
        expected: u16,
        found: u16,
    },
    Prompt {
        expected: String,
        found: String,
    },
}

/// Explicit reason why a request bypassed or rejected the cue cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    UnsupportedModelVersion(String),
    UnsupportedSampleRate(u32),
    NonDefaultSpeed {
        requested_speed: u16,
    },
    NotCacheablePrompt,
    MissingCacheEntry,
    UnreadableCacheEntry,
    LegacyUnboundFormat,
    MalformedEnvelope,
    IdentityMismatch(IdentityMismatch),
    DigestMismatch,
    TruncatedClip {
        sample_count: usize,
        min_required: usize,
    },
    OversizedClip {
        sample_count: usize,
        max_allowed: usize,
    },
    SilentClip {
        peak_abs: u16,
        active_samples: usize,
    },
}

/// Outcome of resolving a speech request against packaged cues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CueResolution {
    /// Identity and PCM checks succeeded; play `samples` verbatim without re-trimming.
    CacheHit(ValidatedCueClip),
    /// Cache cannot be used; synthesize via the existing live render path in `target.voice_id`.
    LiveRender {
        target: LiveRenderTarget,
        reason: FallbackReason,
    },
}

/// Errors returned when constructing or writing invalid cue identities or audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CueError {
    UnknownVoiceIndex(usize),
    UnknownVoiceId(String),
    UnsupportedModelVersion(String),
    UnsupportedSampleRate(u32),
    NonDefaultSpeed(u16),
    NotCacheablePrompt,
    NoActivePreview,
    InvalidAudio(FallbackReason),
    Io(String),
}

impl fmt::Display for CueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownVoiceIndex(i) => write!(f, "unknown Kokoro v0.19 voice index {i}"),
            Self::UnknownVoiceId(id) => write!(f, "unknown Kokoro v0.19 voice id '{id}'"),
            Self::UnsupportedModelVersion(v) => write!(f, "unsupported Kokoro version '{v}'"),
            Self::UnsupportedSampleRate(r) => write!(f, "unsupported cue sample rate {r} Hz"),
            Self::NonDefaultSpeed(s) => write!(f, "unsupported cached cue speed {s}%"),
            Self::NotCacheablePrompt => write!(f, "prompt is not an allowlisted fixed cue"),
            Self::NoActivePreview => write!(f, "no active voice preview to keep"),
            Self::InvalidAudio(reason) => write!(f, "unusable cue PCM: {reason:?}"),
            Self::Io(msg) => write!(f, "cue I/O error: {msg}"),
        }
    }
}

impl Error for CueError {}

impl From<io::Error> for CueError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Contiguous internal quiet/pause span inside a waveform, measured in samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PauseSpan {
    pub start_sample: usize,
    pub end_sample: usize,
}

impl PauseSpan {
    /// Number of samples in this pause span.
    pub fn len_samples(&self) -> usize {
        self.end_sample.saturating_sub(self.start_sample)
    }

    /// Duration in whole milliseconds at `sample_rate`.
    pub fn duration_ms(&self, sample_rate: u32) -> u32 {
        if sample_rate == 0 {
            return 0;
        }
        ((self.len_samples() as u64 * 1000) / sample_rate as u64) as u32
    }
}

/// Inspect internal pause spans strictly between the first and last active sample.
///
/// Read-only helper for verifying that natural internal pauses and leading/trailing
/// margins remain untouched across encoding and validation.
pub fn internal_pause_spans(
    samples: &[i16],
    sample_rate: u32,
    quiet_threshold: u16,
    min_pause_ms: u32,
) -> Vec<PauseSpan> {
    if samples.is_empty() || sample_rate == 0 {
        return Vec::new();
    }
    let active = |s: &i16| s.unsigned_abs() > quiet_threshold;
    let (Some(first), Some(last)) = (
        samples.iter().position(active),
        samples.iter().rposition(active),
    ) else {
        return Vec::new();
    };
    let min_samples = ((min_pause_ms as u64 * sample_rate as u64) / 1000).max(1) as usize;
    let mut spans = Vec::new();
    let mut quiet_start = None;
    for (offset, &sample) in samples[first..=last].iter().enumerate() {
        let idx = first + offset;
        if sample.unsigned_abs() <= quiet_threshold {
            quiet_start.get_or_insert(idx);
        } else if let Some(start) = quiet_start.take()
            && idx - start >= min_samples
        {
            spans.push(PauseSpan {
                start_sample: start,
                end_sample: idx,
            });
        }
    }
    spans
}

/// Validate that a cue's PCM payload is non-empty, within duration bounds,
/// not truncated, and audibly active. Does not modify or trim any samples.
pub fn validate_pcm_usability(prompt: &str, samples: &[i16]) -> Result<(), FallbackReason> {
    if samples.len() > MAX_CUE_SAMPLES {
        return Err(FallbackReason::OversizedClip {
            sample_count: samples.len(),
            max_allowed: MAX_CUE_SAMPLES,
        });
    }
    let min_required = min_usable_samples(prompt);
    if samples.len() < min_required {
        return Err(FallbackReason::TruncatedClip {
            sample_count: samples.len(),
            min_required,
        });
    }
    let mut peak_abs: u16 = 0;
    let mut active_samples: usize = 0;
    for &sample in samples {
        let mag = sample.unsigned_abs();
        if mag > peak_abs {
            peak_abs = mag;
        }
        if mag >= ACTIVE_SAMPLE_THRESHOLD {
            active_samples += 1;
        }
    }
    if peak_abs < MIN_AUDIBLE_PEAK || active_samples < MIN_ACTIVE_SAMPLES {
        return Err(FallbackReason::SilentClip {
            peak_abs,
            active_samples,
        });
    }
    Ok(())
}

/// Encode a fixed cue into the identity-bound `BOSCUE01` binary envelope.
///
/// Rejects non-cacheable prompts, invalid identities, and silent/truncated PCM
/// before producing bytes. Preserves every PCM sample verbatim in exact order.
pub fn encode_cue(identity: &CueIdentity, samples: &[i16]) -> Result<Vec<u8>, CueError> {
    if identity.model_version != MODEL_VERSION {
        return Err(CueError::UnsupportedModelVersion(
            identity.model_version.clone(),
        ));
    }
    let expected_voice_id = voice_id_by_index(identity.voice_index)
        .ok_or(CueError::UnknownVoiceIndex(identity.voice_index))?;
    if identity.voice_id != expected_voice_id {
        return Err(CueError::UnknownVoiceId(identity.voice_id.to_owned()));
    }
    if identity.sample_rate != SAMPLE_RATE {
        return Err(CueError::UnsupportedSampleRate(identity.sample_rate));
    }
    if identity.speed != DEFAULT_SPEED {
        return Err(CueError::NonDefaultSpeed(identity.speed));
    }
    if !is_cacheable_cue(identity.voice_index, &identity.prompt) {
        return Err(CueError::NotCacheablePrompt);
    }
    validate_pcm_usability(&identity.prompt, samples).map_err(CueError::InvalidAudio)?;

    let pcm_bytes = samples_to_le_bytes(samples);
    let sample_count = u32::try_from(samples.len()).map_err(|_| {
        CueError::InvalidAudio(FallbackReason::OversizedClip {
            sample_count: samples.len(),
            max_allowed: MAX_CUE_SAMPLES,
        })
    })?;
    let digest = compute_identity_digest(
        &identity.model_version,
        identity.voice_index as u16,
        identity.voice_id,
        identity.sample_rate,
        identity.speed,
        &identity.prompt,
        sample_count,
        &pcm_bytes,
    );

    let model_bytes = identity.model_version.as_bytes();
    let voice_bytes = identity.voice_id.as_bytes();
    let prompt_bytes = identity.prompt.as_bytes();

    let mut out = Vec::with_capacity(
        8 + 2
            + 2
            + 4
            + 2
            + 2
            + 4
            + 2
            + model_bytes.len()
            + 2
            + voice_bytes.len()
            + 4
            + prompt_bytes.len()
            + 32
            + pcm_bytes.len(),
    );
    out.extend_from_slice(&CUE_MAGIC);
    out.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
    out.extend_from_slice(&(identity.voice_index as u16).to_le_bytes());
    out.extend_from_slice(&identity.sample_rate.to_le_bytes());
    out.extend_from_slice(&identity.speed.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&sample_count.to_le_bytes());
    out.extend_from_slice(&(model_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(model_bytes);
    out.extend_from_slice(&(voice_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(voice_bytes);
    out.extend_from_slice(&(prompt_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(prompt_bytes);
    out.extend_from_slice(&digest);
    out.extend_from_slice(&pcm_bytes);
    Ok(out)
}

/// Write an identity-bound cue under `<root>/cues/` and verify exact read-back.
///
/// Validates identity and audio before touching the filesystem so no personal
/// text or unusable audio is ever written to disk.
pub fn write_cue(
    root: &Path,
    identity: &CueIdentity,
    samples: &[i16],
) -> Result<PathBuf, CueError> {
    let encoded = encode_cue(identity, samples)?;
    let path = identity.cache_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(&path)?;
    file.write_all(&encoded)?;
    file.flush()?;
    drop(file);

    let req = CueRequest::standard(identity.voice_index, identity.speed, &identity.prompt);
    match resolve_cue_file(root, &req)? {
        CueResolution::CacheHit(clip) if clip.samples == samples && clip.identity == *identity => {
            Ok(path)
        }
        CueResolution::CacheHit(_) => Err(CueError::Io("cue read-back verification failed".into())),
        CueResolution::LiveRender { reason, .. } => Err(CueError::InvalidAudio(reason)),
    }
}

/// Resolve a speech request against an in-memory cue artifact.
///
/// Returns `Err(CueError::UnknownVoiceIndex)` only if `request.voice_index` is
/// not a valid legacy Kokoro v0.19 voice. All cache misses, mismatches, legacy
/// unbound files, silent/truncated clips, non-default speeds, and non-cacheable
/// prompts return `Ok(CueResolution::LiveRender)` targeting the exact requested
/// voice.
pub fn resolve_cue_bytes(
    request: &CueRequest<'_>,
    bytes: &[u8],
) -> Result<CueResolution, CueError> {
    let target = live_target_for_request(request)?;
    if let Some(reason) = request_ineligibility(request) {
        return Ok(CueResolution::LiveRender { target, reason });
    }
    let expected = CueIdentity::fixed(
        request.voice_index,
        request.speed,
        request.sample_rate,
        request.text,
    )?;

    if !bytes.starts_with(&CUE_MAGIC) {
        let reason = if looks_like_legacy_unbound_cue(bytes) {
            FallbackReason::LegacyUnboundFormat
        } else {
            FallbackReason::MalformedEnvelope
        };
        return Ok(CueResolution::LiveRender { target, reason });
    }

    let parsed = match parse_envelope(bytes) {
        Ok(parsed) => parsed,
        Err(reason) => return Ok(CueResolution::LiveRender { target, reason }),
    };

    let expected_digest = compute_identity_digest(
        &parsed.model_version,
        parsed.voice_index,
        &parsed.voice_id,
        parsed.sample_rate,
        parsed.speed,
        &parsed.prompt,
        parsed.sample_count,
        parsed.pcm_bytes,
    );
    if parsed.digest != expected_digest {
        return Ok(CueResolution::LiveRender {
            target,
            reason: FallbackReason::DigestMismatch,
        });
    }

    if let Some(mismatch) = check_identity_match(&expected, &parsed) {
        return Ok(CueResolution::LiveRender {
            target,
            reason: FallbackReason::IdentityMismatch(mismatch),
        });
    }

    if parsed.pcm_bytes.len() % 2 != 0 {
        return Ok(CueResolution::LiveRender {
            target,
            reason: FallbackReason::MalformedEnvelope,
        });
    }
    let samples = le_bytes_to_samples(parsed.pcm_bytes);
    if samples.len() != parsed.sample_count as usize {
        return Ok(CueResolution::LiveRender {
            target,
            reason: FallbackReason::TruncatedClip {
                sample_count: samples.len(),
                min_required: parsed.sample_count as usize,
            },
        });
    }

    if let Err(reason) = validate_pcm_usability(&expected.prompt, &samples) {
        return Ok(CueResolution::LiveRender { target, reason });
    }

    Ok(CueResolution::CacheHit(ValidatedCueClip {
        identity: expected,
        sample_rate: SAMPLE_RATE,
        samples,
    }))
}

/// Resolve a speech request against `<root>/cues/`.
///
/// Ineligible requests (changed speed, non-cacheable personal text, non-Original
/// requests for Original-only cues) bypass disk I/O completely and return
/// `CueResolution::LiveRender` for the exact requested voice.
pub fn resolve_cue_file(root: &Path, request: &CueRequest<'_>) -> Result<CueResolution, CueError> {
    let target = live_target_for_request(request)?;
    if let Some(reason) = request_ineligibility(request) {
        return Ok(CueResolution::LiveRender { target, reason });
    }
    let expected = CueIdentity::fixed(
        request.voice_index,
        request.speed,
        request.sample_rate,
        request.text,
    )?;
    let path = expected.cache_path(root);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(CueResolution::LiveRender {
                target,
                reason: FallbackReason::MissingCacheEntry,
            });
        }
        Err(_) => {
            return Ok(CueResolution::LiveRender {
                target,
                reason: FallbackReason::UnreadableCacheEntry,
            });
        }
    };

    let mut data = Vec::new();
    if file
        .take(MAX_ENVELOPE_BYTES + 1)
        .read_to_end(&mut data)
        .is_err()
        || data.len() as u64 > MAX_ENVELOPE_BYTES
    {
        return Ok(CueResolution::LiveRender {
            target,
            reason: FallbackReason::UnreadableCacheEntry,
        });
    }

    resolve_cue_bytes(request, &data)
}

/// Persisted user voice configuration across application restarts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedVoiceState {
    pub voice_id: String,
    pub speed: u16,
    pub onboarded: bool,
}

impl Default for PersistedVoiceState {
    fn default() -> Self {
        Self {
            voice_id: LEGACY_VOICE_IDS[0].to_owned(),
            speed: DEFAULT_SPEED,
            onboarded: false,
        }
    }
}

/// Planned speech utterance carrying exact voice, speed, sample rate, and wording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakPlan {
    pub voice_index: usize,
    pub voice_id: &'static str,
    pub speed: u16,
    pub sample_rate: u32,
    pub text: String,
    pub is_preview: bool,
}

impl SpeakPlan {
    /// Borrow this plan as a [`CueRequest`].
    pub fn as_cue_request(&self) -> CueRequest<'_> {
        CueRequest {
            model_version: MODEL_VERSION,
            voice_index: self.voice_index,
            speed: self.speed,
            sample_rate: self.sample_rate,
            text: &self.text,
        }
    }

    /// Resolve this plan against packaged cues under `root`, falling back to
    /// live rendering in the exact same voice if unavailable or invalid.
    pub fn resolve(&self, root: &Path) -> Result<CueResolution, CueError> {
        resolve_cue_file(root, &self.as_cue_request())
    }
}

/// Result of evaluating a startup welcome trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WelcomeAction {
    /// Speak the single first-run welcome prompt.
    Speak(SpeakPlan),
    /// User is already onboarded: show Ready without an extra spoken greeting.
    SilentReady,
    /// Microphone/output is muted: show muted notice without speaking welcome.
    MutedNotice,
    /// Welcome already issued in this session or input is off: emit nothing.
    None,
}

/// Deterministic welcome and voice-continuity controller across preview,
/// cancel/keep, ordinary turns, and application restarts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceContinuity {
    persisted_voice: usize,
    preview_voice: Option<usize>,
    speed: u16,
    onboarded: bool,
    welcome_issued: bool,
}

impl VoiceContinuity {
    /// Restore continuity state from persisted voice settings without migrating
    /// or coercing unknown voice IDs.
    pub fn from_persisted(state: &PersistedVoiceState) -> Result<Self, CueError> {
        let persisted_voice = voice_index_by_id(&state.voice_id)
            .ok_or_else(|| CueError::UnknownVoiceId(state.voice_id.clone()))?;
        Ok(Self {
            persisted_voice,
            preview_voice: None,
            speed: state.speed.clamp(MIN_SPEED, MAX_SPEED),
            onboarded: state.onboarded,
            welcome_issued: false,
        })
    }

    /// Snapshot the durable state that survives restart. Ephemeral preview
    /// selection is never persisted.
    pub fn persisted_state(&self) -> PersistedVoiceState {
        PersistedVoiceState {
            voice_id: LEGACY_VOICE_IDS[self.persisted_voice].to_owned(),
            speed: self.speed,
            onboarded: self.onboarded,
        }
    }

    /// Active persisted legacy voice index (`0..11`).
    pub fn persisted_voice_index(&self) -> usize {
        self.persisted_voice
    }

    /// Active persisted legacy voice ID.
    pub fn persisted_voice_id(&self) -> &'static str {
        LEGACY_VOICE_IDS[self.persisted_voice]
    }

    /// Currently active preview voice index, if any.
    pub fn preview_voice_index(&self) -> Option<usize> {
        self.preview_voice
    }

    /// Current playback speed percentage (`70..=150`).
    pub fn speed(&self) -> u16 {
        self.speed
    }

    /// Whether onboarding has already completed.
    pub fn is_onboarded(&self) -> bool {
        self.onboarded
    }

    /// Update playback speed, clamped to `[70, 150]`.
    pub fn set_speed(&mut self, speed: u16) -> u16 {
        self.speed = speed.clamp(MIN_SPEED, MAX_SPEED);
        self.speed
    }

    /// Mark first-run onboarding complete.
    pub fn complete_onboarding(&mut self) {
        self.onboarded = true;
    }

    /// Evaluate startup welcome gating so at most one spoken welcome occurs on
    /// first run and no extra spoken greeting occurs on re-trigger or restart.
    pub fn request_welcome(&mut self, muted: bool, input_off: bool) -> WelcomeAction {
        if self.welcome_issued || input_off {
            return WelcomeAction::None;
        }
        self.welcome_issued = true;
        if muted {
            return WelcomeAction::MutedNotice;
        }
        if !self.onboarded {
            WelcomeAction::Speak(SpeakPlan {
                voice_index: self.persisted_voice,
                voice_id: LEGACY_VOICE_IDS[self.persisted_voice],
                speed: self.speed,
                sample_rate: SAMPLE_RATE,
                text: HELLO.to_owned(),
                is_preview: false,
            })
        } else {
            WelcomeAction::SilentReady
        }
    }

    /// Begin previewing a legacy voice without changing the persisted voice.
    pub fn start_preview(&mut self, voice_index: usize) -> Result<SpeakPlan, CueError> {
        let voice_id =
            voice_id_by_index(voice_index).ok_or(CueError::UnknownVoiceIndex(voice_index))?;
        self.preview_voice = Some(voice_index);
        Ok(SpeakPlan {
            voice_index,
            voice_id,
            speed: self.speed,
            sample_rate: SAMPLE_RATE,
            text: PREVIEW.to_owned(),
            is_preview: true,
        })
    }

    /// Cancel an active preview and continue speaking in the persisted voice.
    pub fn cancel_preview(&mut self) -> SpeakPlan {
        self.preview_voice = None;
        SpeakPlan {
            voice_index: self.persisted_voice,
            voice_id: LEGACY_VOICE_IDS[self.persisted_voice],
            speed: self.speed,
            sample_rate: SAMPLE_RATE,
            text: CANCEL_PREVIEW_REPLY.to_owned(),
            is_preview: false,
        }
    }

    /// Commit the currently previewed voice and speak confirmation in that voice.
    pub fn keep_preview(&mut self) -> Result<SpeakPlan, CueError> {
        let chosen = self.preview_voice.take().ok_or(CueError::NoActivePreview)?;
        let voice_id = voice_id_by_index(chosen).ok_or(CueError::UnknownVoiceIndex(chosen))?;
        self.persisted_voice = chosen;
        Ok(SpeakPlan {
            voice_index: chosen,
            voice_id,
            speed: self.speed,
            sample_rate: SAMPLE_RATE,
            text: CONFIRM.to_owned(),
            is_preview: false,
        })
    }

    /// Plan an ordinary conversational turn in the persisted voice.
    ///
    /// An uncommitted preview never bleeds into ordinary turns.
    pub fn plan_turn(&self, text: &str) -> SpeakPlan {
        SpeakPlan {
            voice_index: self.persisted_voice,
            voice_id: LEGACY_VOICE_IDS[self.persisted_voice],
            speed: self.speed,
            sample_rate: SAMPLE_RATE,
            text: text.to_owned(),
            is_preview: false,
        }
    }

    /// Simulate a fresh application restart from durable state.
    ///
    /// Preserves persisted voice, speed, and onboarding flag; discards any
    /// uncommitted preview and resets per-process welcome latch.
    pub fn restart(&self) -> Result<Self, CueError> {
        Self::from_persisted(&self.persisted_state())
    }
}

fn live_target_for_request(request: &CueRequest<'_>) -> Result<LiveRenderTarget, CueError> {
    let voice_id = voice_id_by_index(request.voice_index)
        .ok_or(CueError::UnknownVoiceIndex(request.voice_index))?;
    Ok(LiveRenderTarget {
        model_version: request.model_version.to_owned(),
        voice_index: request.voice_index,
        voice_id,
        speed: request.speed,
        sample_rate: request.sample_rate,
        text: request.text.to_owned(),
    })
}

fn request_ineligibility(request: &CueRequest<'_>) -> Option<FallbackReason> {
    if request.model_version != MODEL_VERSION {
        return Some(FallbackReason::UnsupportedModelVersion(
            request.model_version.to_owned(),
        ));
    }
    if request.sample_rate != SAMPLE_RATE {
        return Some(FallbackReason::UnsupportedSampleRate(request.sample_rate));
    }
    if request.speed != DEFAULT_SPEED {
        return Some(FallbackReason::NonDefaultSpeed {
            requested_speed: request.speed,
        });
    }
    if !is_cacheable_cue(request.voice_index, request.text) {
        return Some(FallbackReason::NotCacheablePrompt);
    }
    None
}

struct ParsedEnvelope<'a> {
    model_version: String,
    voice_index: u16,
    voice_id: String,
    sample_rate: u32,
    speed: u16,
    sample_count: u32,
    prompt: String,
    digest: [u8; 32],
    pcm_bytes: &'a [u8],
}

fn parse_envelope(bytes: &[u8]) -> Result<ParsedEnvelope<'_>, FallbackReason> {
    let mut cursor = Cursor::new(bytes);
    let magic = cursor.read_exact::<8>()?;
    if magic != CUE_MAGIC {
        return Err(FallbackReason::MalformedEnvelope);
    }
    let version = cursor.read_u16()?;
    if version != ENVELOPE_VERSION {
        return Err(FallbackReason::MalformedEnvelope);
    }
    let voice_index = cursor.read_u16()?;
    let sample_rate = cursor.read_u32()?;
    let speed = cursor.read_u16()?;
    let reserved = cursor.read_u16()?;
    if reserved != 0 {
        return Err(FallbackReason::MalformedEnvelope);
    }
    let sample_count = cursor.read_u32()?;

    let model_len = cursor.read_u16()? as usize;
    let model_version = cursor.read_utf8(model_len)?;
    let voice_id_len = cursor.read_u16()? as usize;
    let voice_id = cursor.read_utf8(voice_id_len)?;
    let prompt_len = cursor.read_u32()? as usize;
    if prompt_len > MAX_ENVELOPE_HEADER_BYTES {
        return Err(FallbackReason::MalformedEnvelope);
    }
    let prompt = cursor.read_utf8(prompt_len)?;
    let digest = cursor.read_exact::<32>()?;
    let pcm_bytes = cursor.remaining();

    let expected_pcm_len = (sample_count as usize)
        .checked_mul(2)
        .ok_or(FallbackReason::MalformedEnvelope)?;
    if pcm_bytes.len() < expected_pcm_len {
        return Err(FallbackReason::TruncatedClip {
            sample_count: pcm_bytes.len() / 2,
            min_required: sample_count as usize,
        });
    }
    if pcm_bytes.len() > expected_pcm_len {
        return Err(FallbackReason::MalformedEnvelope);
    }

    Ok(ParsedEnvelope {
        model_version,
        voice_index,
        voice_id,
        sample_rate,
        speed,
        sample_count,
        prompt,
        digest,
        pcm_bytes,
    })
}

fn check_identity_match(
    expected: &CueIdentity,
    parsed: &ParsedEnvelope<'_>,
) -> Option<IdentityMismatch> {
    if parsed.model_version != expected.model_version {
        return Some(IdentityMismatch::ModelVersion {
            expected: expected.model_version.clone(),
            found: parsed.model_version.clone(),
        });
    }
    if parsed.voice_index as usize != expected.voice_index {
        return Some(IdentityMismatch::VoiceIndex {
            expected: expected.voice_index,
            found: parsed.voice_index as usize,
        });
    }
    if parsed.voice_id != expected.voice_id {
        return Some(IdentityMismatch::VoiceId {
            expected: expected.voice_id,
            found: parsed.voice_id.clone(),
        });
    }
    if parsed.sample_rate != expected.sample_rate {
        return Some(IdentityMismatch::SampleRate {
            expected: expected.sample_rate,
            found: parsed.sample_rate,
        });
    }
    if parsed.speed != expected.speed {
        return Some(IdentityMismatch::Speed {
            expected: expected.speed,
            found: parsed.speed,
        });
    }
    if parsed.prompt != expected.prompt {
        return Some(IdentityMismatch::Prompt {
            expected: expected.prompt.clone(),
            found: parsed.prompt.clone(),
        });
    }
    None
}

/// Detect the pre-existing `speaker.rs:190-226` unbound file layout:
/// 64 lowercase ASCII hex checksum bytes followed by raw 16-bit PCM bytes.
fn looks_like_legacy_unbound_cue(bytes: &[u8]) -> bool {
    let Some((checksum, sound)) = bytes.split_at_checked(64) else {
        return false;
    };
    !sound.is_empty()
        && sound.len() % 2 == 0
        && checksum
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && sha256_hex(sound).as_bytes() == checksum
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_exact<const N: usize>(&mut self) -> Result<[u8; N], FallbackReason> {
        let end = self
            .pos
            .checked_add(N)
            .ok_or(FallbackReason::MalformedEnvelope)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(FallbackReason::MalformedEnvelope)?;
        self.pos = end;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u16(&mut self) -> Result<u16, FallbackReason> {
        Ok(u16::from_le_bytes(self.read_exact::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, FallbackReason> {
        Ok(u32::from_le_bytes(self.read_exact::<4>()?))
    }

    fn read_utf8(&mut self, len: usize) -> Result<String, FallbackReason> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(FallbackReason::MalformedEnvelope)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(FallbackReason::MalformedEnvelope)?;
        self.pos = end;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| FallbackReason::MalformedEnvelope)
    }

    fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }
}

fn samples_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn le_bytes_to_samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn compute_identity_digest(
    model_version: &str,
    voice_index: u16,
    voice_id: &str,
    sample_rate: u32,
    speed: u16,
    prompt: &str,
    sample_count: u32,
    pcm_bytes: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_DOMAIN);
    hasher.update(&(model_version.len() as u32).to_le_bytes());
    hasher.update(model_version.as_bytes());
    hasher.update(&voice_index.to_le_bytes());
    hasher.update(&(voice_id.len() as u32).to_le_bytes());
    hasher.update(voice_id.as_bytes());
    hasher.update(&sample_rate.to_le_bytes());
    hasher.update(&speed.to_le_bytes());
    hasher.update(&(prompt.len() as u32).to_le_bytes());
    hasher.update(prompt.as_bytes());
    hasher.update(&sample_count.to_le_bytes());
    hasher.update(&(pcm_bytes.len() as u64).to_le_bytes());
    hasher.update(pcm_bytes);
    hasher.finalize()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Self-contained FIPS 180-4 SHA-256 implementation so this leaf compiles
/// standalone with `std` only while matching `burnos::hash_bytes` bit-for-bit.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    const INIT: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::INIT,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn digest(bytes: &[u8]) -> [u8; 32] {
        let mut h = Self::new();
        h.update(bytes);
        h.finalize()
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(input.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "burnos_cue_identity_{label}_{}_{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Generate a deterministic multi-clause synthetic 24 kHz waveform with
    /// distinct asymmetric samples, leading/trailing margins, and explicit
    /// internal silence pause spans.
    fn synthetic_cue_pcm(voice_index: usize, prompt: &str) -> Vec<i16> {
        let min_len = min_usable_samples(prompt);
        let leading_margin = 1_440; // 60 ms leading margin
        let trailing_margin = 2_400; // 100 ms trailing margin
        let pause_a = 4_320; // 180 ms internal pause
        let pause_b = 6_240; // 260 ms internal pause
        let clause_len = (min_len / 3).max(2_400);

        let mut samples = Vec::with_capacity(
            leading_margin + clause_len * 3 + pause_a + pause_b + trailing_margin,
        );
        // Leading low-level margin (must never be trimmed away)
        samples.resize(leading_margin, 0);

        let push_clause = |samples: &mut Vec<i16>, clause_id: usize| {
            let base_phase =
                ((voice_index + 1) * 131 + (clause_id + 1) * 53 + prompt.len() * 17) as i32;
            for i in 0..clause_len {
                let period = 41 + ((voice_index * 7 + clause_id * 5) % 29);
                let step = ((i as i32 + base_phase) % period as i32) - (period as i32 / 2);
                let ramp = (step * 700).clamp(-16_000, 16_000);
                // Break symmetry so sample order reversals or shifts are immediately caught.
                let asymmetry = ((i as i32 * 13 + base_phase) % 97) - 48;
                let value = (ramp + asymmetry).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                samples.push(if value.unsigned_abs() < 400 {
                    420
                } else {
                    value
                });
            }
        };

        push_clause(&mut samples, 0);
        samples.extend(std::iter::repeat_n(0i16, pause_a));
        push_clause(&mut samples, 1);
        samples.extend(std::iter::repeat_n(0i16, pause_b));
        push_clause(&mut samples, 2);
        samples.extend(std::iter::repeat_n(0i16, trailing_margin));
        samples
    }

    fn legacy_unbound_bytes(samples: &[i16]) -> Vec<u8> {
        let pcm = samples_to_le_bytes(samples);
        let mut out = sha256_hex(&pcm).into_bytes();
        out.extend_from_slice(&pcm);
        out
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn legacy_voice_ids_exact_order_at_24khz_and_no_migration() {
        let expected_order = [
            "af",
            "af_bella",
            "af_nicole",
            "af_sarah",
            "af_sky",
            "am_adam",
            "am_michael",
            "bf_emma",
            "bf_isabella",
            "bm_george",
            "bm_lewis",
        ];
        assert_eq!(LEGACY_VOICE_IDS, expected_order);
        assert_eq!(LEGACY_VOICE_NAMES.len(), LEGACY_VOICE_IDS.len());
        assert_eq!(SAMPLE_RATE, 24_000);

        let root = TempRoot::new("legacy_all_11");
        for (index, &voice_id) in expected_order.iter().enumerate() {
            assert_eq!(voice_id_by_index(index), Some(voice_id));
            assert_eq!(voice_index_by_id(voice_id), Some(index));

            for &prompt in &ALL_VOICE_CUES {
                let id = CueIdentity::fixed(index, DEFAULT_SPEED, SAMPLE_RATE, prompt)
                    .expect("preview/confirm identity valid for all 11 voices");
                assert_eq!(id.voice_id, voice_id);
                assert_eq!(id.model_version, "v0.19");
                assert_eq!(id.sample_rate, 24_000);
                assert_eq!(id.speed, 100);

                let pcm = synthetic_cue_pcm(index, prompt);
                write_cue(root.path(), &id, &pcm).expect("write validated cue");

                let req = CueRequest::standard(index, DEFAULT_SPEED, prompt);
                let res = resolve_cue_file(root.path(), &req).expect("resolve valid cue");
                match res {
                    CueResolution::CacheHit(clip) => {
                        assert_eq!(clip.identity, id);
                        assert_eq!(clip.sample_rate, 24_000);
                        assert_eq!(clip.samples, pcm);
                    }
                    other => panic!("expected CacheHit for {voice_id}/{prompt}, got {other:?}"),
                }
            }

            // Original-only cues are cacheable ONLY for index 0 ("af").
            for &prompt in &ORIGINAL_ONLY_CUES {
                if index == 0 {
                    let id = CueIdentity::fixed(0, DEFAULT_SPEED, SAMPLE_RATE, prompt)
                        .expect("original cue valid for af");
                    let pcm = synthetic_cue_pcm(0, prompt);
                    write_cue(root.path(), &id, &pcm).expect("write original cue");
                    let res = resolve_cue_file(
                        root.path(),
                        &CueRequest::standard(0, DEFAULT_SPEED, prompt),
                    )
                    .expect("resolve original cue");
                    assert!(matches!(res, CueResolution::CacheHit(_)));
                } else {
                    assert!(!is_cacheable_cue(index, prompt));
                    assert_eq!(
                        CueIdentity::fixed(index, DEFAULT_SPEED, SAMPLE_RATE, prompt),
                        Err(CueError::NotCacheablePrompt)
                    );
                    // Must live-render in the requested voice, never Original substitution!
                    let res = resolve_cue_file(
                        root.path(),
                        &CueRequest::standard(index, DEFAULT_SPEED, prompt),
                    )
                    .expect("resolve non-original request for original-only prompt");
                    match res {
                        CueResolution::LiveRender { target, reason } => {
                            assert_eq!(target.voice_index, index);
                            assert_eq!(target.voice_id, voice_id);
                            assert_eq!(target.sample_rate, 24_000);
                            assert_eq!(target.speed, DEFAULT_SPEED);
                            assert_eq!(target.text, prompt);
                            assert_eq!(reason, FallbackReason::NotCacheablePrompt);
                        }
                        other => panic!("expected LiveRender for {voice_id}, got {other:?}"),
                    }
                }
            }
        }

        // Strict non-migration: unknown, uppercase, or renamed IDs are rejected.
        for unknown in ["", "AF", "af_heart", "original", "v1_af", "bm_lewis_v2"] {
            assert_eq!(voice_index_by_id(unknown), None);
            assert_eq!(
                VoiceContinuity::from_persisted(&PersistedVoiceState {
                    voice_id: unknown.to_owned(),
                    speed: 100,
                    onboarded: true,
                }),
                Err(CueError::UnknownVoiceId(unknown.to_owned()))
            );
        }
        assert_eq!(voice_id_by_index(11), None);
        assert_eq!(
            resolve_cue_file(root.path(), &CueRequest::standard(11, 100, PREVIEW)),
            Err(CueError::UnknownVoiceIndex(11))
        );
    }

    #[test]
    fn swapped_valid_cues_rejected_and_fallback_stays_on_requested_voice() {
        let root = TempRoot::new("swapped_cues");

        // Prepare valid cues for all 11 voices, then swap every voice's PREVIEW with another voice's PREVIEW.
        let mut encoded_previews = Vec::new();
        for index in 0..LEGACY_VOICE_IDS.len() {
            let id = CueIdentity::fixed(index, DEFAULT_SPEED, SAMPLE_RATE, PREVIEW).unwrap();
            let pcm = synthetic_cue_pcm(index, PREVIEW);
            let bytes = encode_cue(&id, &pcm).unwrap();
            encoded_previews.push((id, bytes));
        }

        for index in 0..LEGACY_VOICE_IDS.len() {
            let donor = (index + 1) % LEGACY_VOICE_IDS.len();
            let target_path = encoded_previews[index].0.cache_path(root.path());
            fs::create_dir_all(target_path.parent().unwrap()).unwrap();
            // Place a completely valid clip from `donor` under `index`'s filename.
            fs::write(&target_path, &encoded_previews[donor].1).unwrap();

            let req = CueRequest::standard(index, DEFAULT_SPEED, PREVIEW);
            let res = resolve_cue_file(root.path(), &req).unwrap();
            match res {
                CueResolution::LiveRender { target, reason } => {
                    assert_eq!(target.voice_index, index);
                    assert_eq!(target.voice_id, LEGACY_VOICE_IDS[index]);
                    assert_eq!(target.text, PREVIEW);
                    assert_eq!(
                        reason,
                        FallbackReason::IdentityMismatch(IdentityMismatch::VoiceIndex {
                            expected: index,
                            found: donor,
                        })
                    );
                }
                other => panic!("swapped voice cue must fail closed, got {other:?}"),
            }
        }

        // Same voice, swapped prompt: CONFIRM placed at PREVIEW's filename for bf_emma (index 7).
        let emma_preview = CueIdentity::fixed(7, DEFAULT_SPEED, SAMPLE_RATE, PREVIEW).unwrap();
        let emma_confirm = CueIdentity::fixed(7, DEFAULT_SPEED, SAMPLE_RATE, CONFIRM).unwrap();
        let confirm_bytes = encode_cue(&emma_confirm, &synthetic_cue_pcm(7, CONFIRM)).unwrap();
        fs::write(emma_preview.cache_path(root.path()), &confirm_bytes).unwrap();

        let res = resolve_cue_file(root.path(), &CueRequest::standard(7, 100, PREVIEW)).unwrap();
        match res {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, 7);
                assert_eq!(target.voice_id, "bf_emma");
                assert_eq!(target.text, PREVIEW);
                assert_eq!(
                    reason,
                    FallbackReason::IdentityMismatch(IdentityMismatch::Prompt {
                        expected: PREVIEW.to_owned(),
                        found: CONFIRM.to_owned(),
                    })
                );
            }
            other => panic!("swapped prompt cue must fail closed, got {other:?}"),
        }

        // Original welcome swap: READY placed at HELLO's path.
        let hello_id = CueIdentity::fixed(0, DEFAULT_SPEED, SAMPLE_RATE, HELLO).unwrap();
        let ready_id = CueIdentity::fixed(0, DEFAULT_SPEED, SAMPLE_RATE, READY).unwrap();
        let ready_bytes = encode_cue(&ready_id, &synthetic_cue_pcm(0, READY)).unwrap();
        fs::write(hello_id.cache_path(root.path()), &ready_bytes).unwrap();

        let res = resolve_cue_file(root.path(), &CueRequest::standard(0, 100, HELLO)).unwrap();
        match res {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, 0);
                assert_eq!(target.voice_id, "af");
                assert_eq!(target.text, HELLO);
                assert_eq!(
                    reason,
                    FallbackReason::IdentityMismatch(IdentityMismatch::Prompt {
                        expected: HELLO.to_owned(),
                        found: READY.to_owned(),
                    })
                );
            }
            other => panic!("swapped welcome cue must fail closed, got {other:?}"),
        }
    }

    #[test]
    fn legacy_unbound_and_tampered_envelopes_fallback_to_same_voice() {
        let root = TempRoot::new("legacy_and_tampered");
        let voice_index = 9; // bm_george
        let id = CueIdentity::fixed(voice_index, DEFAULT_SPEED, SAMPLE_RATE, PREVIEW).unwrap();
        let pcm = synthetic_cue_pcm(voice_index, PREVIEW);
        let path = id.cache_path(root.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // 1. Pre-existing unbound 64-byte PCM-only checksum format (speaker.rs:190-226).
        fs::write(&path, legacy_unbound_bytes(&pcm)).unwrap();
        let req = CueRequest::standard(voice_index, DEFAULT_SPEED, PREVIEW);
        let res = resolve_cue_file(root.path(), &req).unwrap();
        match res {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "bm_george");
                assert_eq!(reason, FallbackReason::LegacyUnboundFormat);
            }
            other => panic!("legacy unbound clip must fall back, got {other:?}"),
        }

        // 2. Corrupted PCM bit in an otherwise valid envelope -> DigestMismatch.
        let mut valid_bytes = encode_cue(&id, &pcm).unwrap();
        let last = valid_bytes.len() - 1;
        valid_bytes[last] ^= 0x01;
        let res = resolve_cue_bytes(&req, &valid_bytes).unwrap();
        match res {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "bm_george");
                assert_eq!(reason, FallbackReason::DigestMismatch);
            }
            other => panic!("tampered PCM must fail digest check, got {other:?}"),
        }

        // 3. Re-signed envelope with wrong model version ("v0.20") -> IdentityMismatch.
        let pcm_bytes = samples_to_le_bytes(&pcm);
        let bad_version = "v0.20";
        let sample_count = pcm.len() as u32;
        let digest = compute_identity_digest(
            bad_version,
            voice_index as u16,
            "bm_george",
            SAMPLE_RATE,
            DEFAULT_SPEED,
            PREVIEW,
            sample_count,
            &pcm_bytes,
        );
        let mut forged = Vec::new();
        forged.extend_from_slice(&CUE_MAGIC);
        forged.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
        forged.extend_from_slice(&(voice_index as u16).to_le_bytes());
        forged.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        forged.extend_from_slice(&DEFAULT_SPEED.to_le_bytes());
        forged.extend_from_slice(&0u16.to_le_bytes());
        forged.extend_from_slice(&sample_count.to_le_bytes());
        forged.extend_from_slice(&(bad_version.len() as u16).to_le_bytes());
        forged.extend_from_slice(bad_version.as_bytes());
        forged.extend_from_slice(&("bm_george".len() as u16).to_le_bytes());
        forged.extend_from_slice(b"bm_george");
        forged.extend_from_slice(&(PREVIEW.len() as u32).to_le_bytes());
        forged.extend_from_slice(PREVIEW.as_bytes());
        forged.extend_from_slice(&digest);
        forged.extend_from_slice(&pcm_bytes);

        let res = resolve_cue_bytes(&req, &forged).unwrap();
        match res {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "bm_george");
                assert_eq!(
                    reason,
                    FallbackReason::IdentityMismatch(IdentityMismatch::ModelVersion {
                        expected: "v0.19".to_owned(),
                        found: "v0.20".to_owned(),
                    })
                );
            }
            other => panic!("wrong model version must fail closed, got {other:?}"),
        }

        // 4. Re-signed envelope with matching voice_index (9) but forged voice_id ("af") -> IdentityMismatch::VoiceId.
        let forged_id_digest = compute_identity_digest(
            MODEL_VERSION,
            voice_index as u16,
            "af",
            SAMPLE_RATE,
            DEFAULT_SPEED,
            PREVIEW,
            sample_count,
            &pcm_bytes,
        );
        let mut forged_voice_id = Vec::new();
        forged_voice_id.extend_from_slice(&CUE_MAGIC);
        forged_voice_id.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
        forged_voice_id.extend_from_slice(&(voice_index as u16).to_le_bytes());
        forged_voice_id.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        forged_voice_id.extend_from_slice(&DEFAULT_SPEED.to_le_bytes());
        forged_voice_id.extend_from_slice(&0u16.to_le_bytes());
        forged_voice_id.extend_from_slice(&sample_count.to_le_bytes());
        forged_voice_id.extend_from_slice(&(MODEL_VERSION.len() as u16).to_le_bytes());
        forged_voice_id.extend_from_slice(MODEL_VERSION.as_bytes());
        forged_voice_id.extend_from_slice(&("af".len() as u16).to_le_bytes());
        forged_voice_id.extend_from_slice(b"af");
        forged_voice_id.extend_from_slice(&(PREVIEW.len() as u32).to_le_bytes());
        forged_voice_id.extend_from_slice(PREVIEW.as_bytes());
        forged_voice_id.extend_from_slice(&forged_id_digest);
        forged_voice_id.extend_from_slice(&pcm_bytes);

        match resolve_cue_bytes(&req, &forged_voice_id).unwrap() {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "bm_george");
                assert_eq!(
                    reason,
                    FallbackReason::IdentityMismatch(IdentityMismatch::VoiceId {
                        expected: "bm_george",
                        found: "af".to_owned(),
                    })
                );
            }
            other => panic!("forged voice_id must fail closed, got {other:?}"),
        }

        // 5. Non-24kHz request -> UnsupportedSampleRate, still targeting bm_george.
        let req_16k = CueRequest {
            model_version: MODEL_VERSION,
            voice_index,
            speed: DEFAULT_SPEED,
            sample_rate: 16_000,
            text: PREVIEW,
        };
        let res = resolve_cue_file(root.path(), &req_16k).unwrap();
        match res {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "bm_george");
                assert_eq!(target.sample_rate, 16_000);
                assert_eq!(reason, FallbackReason::UnsupportedSampleRate(16_000));
            }
            other => panic!("non-24kHz request must live render, got {other:?}"),
        }
    }

    #[test]
    fn silent_and_truncated_clips_rejected_and_route_to_same_voice() {
        let voice_index = 4; // af_sky
        let id = CueIdentity::fixed(voice_index, DEFAULT_SPEED, SAMPLE_RATE, CONFIRM).unwrap();
        let req = CueRequest::standard(voice_index, DEFAULT_SPEED, CONFIRM);

        // 1. All-zero silent clip cannot be encoded.
        let silent = vec![0i16; min_usable_samples(CONFIRM) + 2_000];
        assert!(matches!(
            encode_cue(&id, &silent),
            Err(CueError::InvalidAudio(FallbackReason::SilentClip { .. }))
        ));

        // 2. Single loud click surrounded by silence is still rejected as silent/unusable.
        let mut click_only = vec![0i16; min_usable_samples(CONFIRM) + 2_000];
        click_only[1000] = 20_000;
        assert!(matches!(
            encode_cue(&id, &click_only),
            Err(CueError::InvalidAudio(FallbackReason::SilentClip {
                peak_abs: 20_000,
                active_samples: 1,
            }))
        ));

        // 3. Even if a signed envelope on disk contains silent PCM, resolve rejects it.
        let silent_bytes = samples_to_le_bytes(&silent);
        let sample_count = silent.len() as u32;
        let digest = compute_identity_digest(
            MODEL_VERSION,
            voice_index as u16,
            "af_sky",
            SAMPLE_RATE,
            DEFAULT_SPEED,
            CONFIRM,
            sample_count,
            &silent_bytes,
        );
        let mut signed_silent = Vec::new();
        signed_silent.extend_from_slice(&CUE_MAGIC);
        signed_silent.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
        signed_silent.extend_from_slice(&(voice_index as u16).to_le_bytes());
        signed_silent.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        signed_silent.extend_from_slice(&DEFAULT_SPEED.to_le_bytes());
        signed_silent.extend_from_slice(&0u16.to_le_bytes());
        signed_silent.extend_from_slice(&sample_count.to_le_bytes());
        signed_silent.extend_from_slice(&(MODEL_VERSION.len() as u16).to_le_bytes());
        signed_silent.extend_from_slice(MODEL_VERSION.as_bytes());
        signed_silent.extend_from_slice(&("af_sky".len() as u16).to_le_bytes());
        signed_silent.extend_from_slice(b"af_sky");
        signed_silent.extend_from_slice(&(CONFIRM.len() as u32).to_le_bytes());
        signed_silent.extend_from_slice(CONFIRM.as_bytes());
        signed_silent.extend_from_slice(&digest);
        signed_silent.extend_from_slice(&silent_bytes);

        match resolve_cue_bytes(&req, &signed_silent).unwrap() {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "af_sky");
                assert!(matches!(reason, FallbackReason::SilentClip { .. }));
            }
            other => panic!("signed silent cue must fall back to same voice, got {other:?}"),
        }

        // 4. Truncated PCM at encode time (too short for prompt).
        let short_pcm = vec![5_000i16; 600];
        assert!(matches!(
            encode_cue(&id, &short_pcm),
            Err(CueError::InvalidAudio(FallbackReason::TruncatedClip { .. }))
        ));

        // 5. File truncated mid-PCM payload -> TruncatedClip, falls back to af_sky.
        let valid_pcm = synthetic_cue_pcm(voice_index, CONFIRM);
        let valid_bytes = encode_cue(&id, &valid_pcm).unwrap();
        let truncated_bytes = &valid_bytes[..valid_bytes.len() - 512];
        match resolve_cue_bytes(&req, truncated_bytes).unwrap() {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "af_sky");
                assert!(matches!(reason, FallbackReason::TruncatedClip { .. }));
            }
            other => panic!("truncated file must fall back to same voice, got {other:?}"),
        }

        // 6. Odd trailing byte -> truncated or malformed, falls back to af_sky.
        let odd_truncated = &valid_bytes[..valid_bytes.len() - 1];
        match resolve_cue_bytes(&req, odd_truncated).unwrap() {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, voice_index);
                assert_eq!(target.voice_id, "af_sky");
                assert!(matches!(reason, FallbackReason::TruncatedClip { .. }));
            }
            other => panic!("odd-truncated file must fall back, got {other:?}"),
        }

        // 7. Oversized clip (> 12s / MAX_CUE_SAMPLES) rejected cleanly.
        let oversized = vec![2_000i16; MAX_CUE_SAMPLES + 1];
        assert_eq!(
            encode_cue(&id, &oversized),
            Err(CueError::InvalidAudio(FallbackReason::OversizedClip {
                sample_count: MAX_CUE_SAMPLES + 1,
                max_allowed: MAX_CUE_SAMPLES,
            }))
        );
    }

    #[test]
    fn changed_speed_bypasses_cache_and_preserves_same_voice() {
        let root = TempRoot::new("changed_speed");
        let voice_index = 5; // am_adam
        let id = CueIdentity::fixed(voice_index, DEFAULT_SPEED, SAMPLE_RATE, PREVIEW).unwrap();
        let pcm = synthetic_cue_pcm(voice_index, PREVIEW);
        write_cue(root.path(), &id, &pcm).unwrap();

        for speed in [70u16, 90, 99, 101, 120, 150] {
            let req = CueRequest::standard(voice_index, speed, PREVIEW);
            match resolve_cue_file(root.path(), &req).unwrap() {
                CueResolution::LiveRender { target, reason } => {
                    assert_eq!(target.voice_index, voice_index);
                    assert_eq!(target.voice_id, "am_adam");
                    assert_eq!(target.speed, speed);
                    assert_eq!(target.text, PREVIEW);
                    assert_eq!(
                        reason,
                        FallbackReason::NonDefaultSpeed {
                            requested_speed: speed
                        }
                    );
                }
                other => panic!("speed {speed} must bypass speed-100 cache, got {other:?}"),
            }
        }

        // Returning to speed 100 hits the validated cache again.
        let normal = CueRequest::standard(voice_index, DEFAULT_SPEED, PREVIEW);
        assert!(matches!(
            resolve_cue_file(root.path(), &normal).unwrap(),
            CueResolution::CacheHit(_)
        ));
    }

    #[test]
    fn exact_sample_order_and_natural_internal_pause_spans_preserved_without_retrimming() {
        let root = TempRoot::new("exact_order_and_pauses");
        let id = CueIdentity::fixed(0, DEFAULT_SPEED, SAMPLE_RATE, HELLO).unwrap();
        let original = synthetic_cue_pcm(0, HELLO);

        // Confirm leading/trailing silence margins exist and internal pause spans are present.
        assert_eq!(&original[..1_440], &vec![0i16; 1_440][..]);
        assert_eq!(&original[original.len() - 2_400..], &vec![0i16; 2_400][..]);
        let original_pauses = internal_pause_spans(&original, SAMPLE_RATE, 64, 100);
        assert_eq!(original_pauses.len(), 2);
        assert_eq!(original_pauses[0].duration_ms(SAMPLE_RATE), 180);
        assert_eq!(original_pauses[1].duration_ms(SAMPLE_RATE), 260);

        write_cue(root.path(), &id, &original).unwrap();
        let req = CueRequest::standard(0, DEFAULT_SPEED, HELLO);
        let CueResolution::CacheHit(clip) = resolve_cue_file(root.path(), &req).unwrap() else {
            panic!("expected CacheHit for HELLO");
        };

        // Exact wording, exact sample count, exact sample order, zero re-trimming.
        assert_eq!(clip.identity.prompt, HELLO);
        assert_eq!(clip.samples.len(), original.len());
        assert_eq!(clip.samples, original);
        assert_eq!(&clip.samples[..1_440], &vec![0i16; 1_440][..]);
        assert_eq!(
            &clip.samples[clip.samples.len() - 2_400..],
            &vec![0i16; 2_400][..]
        );

        let loaded_pauses = internal_pause_spans(&clip.samples, clip.sample_rate, 64, 100);
        assert_eq!(loaded_pauses, original_pauses);
    }

    #[test]
    fn no_new_cached_personal_text_or_altered_wording() {
        let root = TempRoot::new("no_personal_cache");
        let personal_prompts = [
            "Hello Canary, your summary is ready.",
            "Your calendar has two events tomorrow.",
            // Altered apostrophe (straight instead of curly ’) must NOT match HELLO or PREVIEW.
            "Hi, I'm BurnOS. I'm running on this computer. What can I help with?",
            "Here's how I sound. Would you like to keep this voice?",
            // Trailing whitespace alteration must NOT match.
            "Stopped. ",
        ];

        for prompt in personal_prompts {
            assert!(!is_cacheable_cue(0, prompt));
            assert_eq!(
                CueIdentity::fixed(0, DEFAULT_SPEED, SAMPLE_RATE, prompt),
                Err(CueError::NotCacheablePrompt)
            );
            let res = resolve_cue_file(root.path(), &CueRequest::standard(0, 100, prompt)).unwrap();
            match res {
                CueResolution::LiveRender { target, reason } => {
                    assert_eq!(target.voice_index, 0);
                    assert_eq!(target.voice_id, "af");
                    assert_eq!(target.text, prompt);
                    assert_eq!(reason, FallbackReason::NotCacheablePrompt);
                }
                other => panic!("personal/altered prompt must never hit cache, got {other:?}"),
            }
        }
        // Verify no cues directory or files were created.
        assert!(!root.path().join("cues").exists());
    }

    #[test]
    fn preview_cancel_keep_next_turn_restart_and_one_welcome_continuity() {
        let root = TempRoot::new("voice_continuity");

        // Populate verified cues for af (0), af_sarah (3), bf_emma (7), bm_lewis (10).
        let hello_id = CueIdentity::fixed(0, 100, SAMPLE_RATE, HELLO).unwrap();
        write_cue(root.path(), &hello_id, &synthetic_cue_pcm(0, HELLO)).unwrap();
        for idx in [0usize, 3, 7, 10] {
            for &prompt in &ALL_VOICE_CUES {
                let id = CueIdentity::fixed(idx, 100, SAMPLE_RATE, prompt).unwrap();
                write_cue(root.path(), &id, &synthetic_cue_pcm(idx, prompt)).unwrap();
            }
        }

        // --- Fresh first run: strictly one welcome ---
        let mut session = VoiceContinuity::from_persisted(&PersistedVoiceState::default()).unwrap();
        let first_welcome = session.request_welcome(false, false);
        match first_welcome {
            WelcomeAction::Speak(plan) => {
                assert_eq!(plan.voice_index, 0);
                assert_eq!(plan.voice_id, "af");
                assert_eq!(plan.text, HELLO);
                assert!(matches!(
                    plan.resolve(root.path()).unwrap(),
                    CueResolution::CacheHit(_)
                ));
            }
            other => panic!("expected first-run welcome, got {other:?}"),
        }
        // Re-triggering welcome in the same session must emit no extra greeting.
        assert_eq!(session.request_welcome(false, false), WelcomeAction::None);
        session.complete_onboarding();

        // --- Preview -> Cancel -> Next Turn -> Restart ---
        let preview_emma = session.start_preview(7).unwrap();
        assert_eq!(preview_emma.voice_index, 7);
        assert_eq!(preview_emma.voice_id, "bf_emma");
        assert_eq!(preview_emma.text, PREVIEW);
        assert!(preview_emma.is_preview);
        assert!(matches!(
            preview_emma.resolve(root.path()).unwrap(),
            CueResolution::CacheHit(clip) if clip.identity.voice_id == "bf_emma"
        ));
        // Persisted voice is still Original while previewing.
        assert_eq!(session.persisted_voice_id(), "af");

        let cancelled = session.cancel_preview();
        assert_eq!(cancelled.voice_index, 0);
        assert_eq!(cancelled.voice_id, "af");
        assert_eq!(cancelled.text, CANCEL_PREVIEW_REPLY);
        assert_eq!(session.preview_voice_index(), None);
        assert!(matches!(
            cancelled.resolve(root.path()).unwrap(),
            CueResolution::LiveRender { target, reason: FallbackReason::NotCacheablePrompt }
                if target.voice_id == "af"
        ));

        let next_turn = session.plan_turn("The local check passed.");
        assert_eq!(next_turn.voice_index, 0);
        assert_eq!(next_turn.voice_id, "af");

        // Restart after cancel -> stays on "af" and emits SilentReady (no extra welcome!).
        let mut after_cancel_restart = session.restart().unwrap();
        assert_eq!(after_cancel_restart.persisted_voice_id(), "af");
        assert_eq!(
            after_cancel_restart.request_welcome(false, false),
            WelcomeAction::SilentReady
        );
        assert_eq!(
            after_cancel_restart.request_welcome(false, false),
            WelcomeAction::None
        );

        // --- Preview -> Uncommitted Restart drops preview without leaking ---
        let _ = after_cancel_restart.start_preview(10).unwrap();
        assert_eq!(after_cancel_restart.preview_voice_index(), Some(10));
        let mut dropped_preview_restart = after_cancel_restart.restart().unwrap();
        assert_eq!(dropped_preview_restart.preview_voice_index(), None);
        assert_eq!(dropped_preview_restart.persisted_voice_id(), "af");

        // --- Preview -> Keep -> Confirmation -> Next Turn -> Restart ---
        let preview_sarah = dropped_preview_restart.start_preview(3).unwrap();
        assert_eq!(preview_sarah.voice_id, "af_sarah");
        let confirmed = dropped_preview_restart.keep_preview().unwrap();
        assert_eq!(confirmed.voice_index, 3);
        assert_eq!(confirmed.voice_id, "af_sarah");
        assert_eq!(confirmed.text, CONFIRM);
        assert!(matches!(
            confirmed.resolve(root.path()).unwrap(),
            CueResolution::CacheHit(clip) if clip.identity.voice_id == "af_sarah"
        ));

        let turn_sarah = dropped_preview_restart.plan_turn("Ready for the next step.");
        assert_eq!(turn_sarah.voice_id, "af_sarah");
        assert!(matches!(
            turn_sarah.resolve(root.path()).unwrap(),
            CueResolution::LiveRender { target, reason: FallbackReason::NotCacheablePrompt }
                if target.voice_id == "af_sarah"
        ));

        // Change speed -> previewing bm_lewis bypasses cache, still in bm_lewis (never af!).
        dropped_preview_restart.set_speed(120);
        let fast_preview = dropped_preview_restart.start_preview(10).unwrap();
        assert_eq!(fast_preview.voice_id, "bm_lewis");
        assert_eq!(fast_preview.speed, 120);
        match fast_preview.resolve(root.path()).unwrap() {
            CueResolution::LiveRender { target, reason } => {
                assert_eq!(target.voice_index, 10);
                assert_eq!(target.voice_id, "bm_lewis");
                assert_eq!(target.speed, 120);
                assert_eq!(
                    reason,
                    FallbackReason::NonDefaultSpeed {
                        requested_speed: 120
                    }
                );
            }
            other => panic!("speed-changed preview must live render in bm_lewis, got {other:?}"),
        }

        // Keep bm_lewis at speed 120 -> restart persists bm_lewis + speed 120, no extra welcome.
        let fast_confirm = dropped_preview_restart.keep_preview().unwrap();
        assert_eq!(fast_confirm.voice_id, "bm_lewis");
        assert_eq!(fast_confirm.speed, 120);
        let mut after_keep_restart = dropped_preview_restart.restart().unwrap();
        assert_eq!(after_keep_restart.persisted_voice_id(), "bm_lewis");
        assert_eq!(after_keep_restart.speed(), 120);
        assert_eq!(
            after_keep_restart.request_welcome(false, false),
            WelcomeAction::SilentReady
        );
        let turn_after_restart = after_keep_restart.plan_turn("Continuing after restart.");
        assert_eq!(turn_after_restart.voice_index, 10);
        assert_eq!(turn_after_restart.voice_id, "bm_lewis");
        assert_eq!(turn_after_restart.speed, 120);

        // Calling keep_preview with no active preview fails cleanly without altering voice.
        assert_eq!(
            after_keep_restart.keep_preview(),
            Err(CueError::NoActivePreview)
        );
        assert_eq!(after_keep_restart.persisted_voice_id(), "bm_lewis");

        // First-run welcome with a non-Original persisted voice live-renders in that voice (never Original).
        let mut non_original_first = VoiceContinuity::from_persisted(&PersistedVoiceState {
            voice_id: "bf_emma".to_owned(),
            speed: DEFAULT_SPEED,
            onboarded: false,
        })
        .unwrap();
        assert_eq!(
            non_original_first.request_welcome(false, true),
            WelcomeAction::None
        );
        match non_original_first.request_welcome(false, false) {
            WelcomeAction::Speak(plan) => {
                assert_eq!(plan.voice_index, 7);
                assert_eq!(plan.voice_id, "bf_emma");
                assert_eq!(plan.text, HELLO);
                match plan.resolve(root.path()).unwrap() {
                    CueResolution::LiveRender { target, reason } => {
                        assert_eq!(target.voice_index, 7);
                        assert_eq!(target.voice_id, "bf_emma");
                        assert_eq!(reason, FallbackReason::NotCacheablePrompt);
                    }
                    other => panic!("non-Original welcome must never substitute af, got {other:?}"),
                }
            }
            other => panic!("expected Speak welcome for bf_emma, got {other:?}"),
        }
        // Muted first-run suppresses spoken welcome cleanly.
        let mut muted_first =
            VoiceContinuity::from_persisted(&PersistedVoiceState::default()).unwrap();
        assert_eq!(
            muted_first.request_welcome(true, false),
            WelcomeAction::MutedNotice
        );
        assert_eq!(
            muted_first.request_welcome(false, false),
            WelcomeAction::None
        );
    }
}
