//! Strict release manifest parsing, SemVer and BurnOS build ID comparison,
//! platform asset selection, and mandatory SHA-256 verification.
//!
//! No network I/O occurs here; manifest bytes and downloaded artifacts are
//! validated strictly offline before any swap plan is created or applied.

use crate::{Result, platform::build, privacy};
use iri_string::types::UriAbsoluteStr;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    collections::BTreeSet,
    fmt,
    fs::{self, File},
    io::Read,
    path::Path,
};

/// Current release manifest schema version supported by this binary.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted release manifest payload size (256 KiB).
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Maximum accepted single update asset size (2 GiB).
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum accepted release notes text length (16 KiB).
pub const MAX_RELEASE_NOTES_BYTES: usize = 16 * 1024;

/// Crate SemVer string compiled into this binary.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Pre-release identifier inside a SemVer 2.0.0 version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreReleaseIdent {
    Numeric(u64),
    AlphaNumeric(String),
}

impl fmt::Display for PreReleaseIdent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(n) => write!(f, "{n}"),
            Self::AlphaNumeric(s) => f.write_str(s),
        }
    }
}

impl Ord for PreReleaseIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // SemVer 2.0.0 §11.4.3: numeric identifiers always have lower precedence.
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Strict SemVer 2.0.0 version (`MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]`).
#[derive(Clone, Debug, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreReleaseIdent>,
    pub build_meta: Option<String>,
}

impl SemVer {
    /// Parse a strict SemVer 2.0.0 string with no leading `v` or whitespace.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() || raw.len() > 128 || !raw.is_ascii() {
            return Err("Invalid semantic version length or encoding.".into());
        }
        let (without_build, build_meta) = match raw.split_once('+') {
            Some((left, meta)) => {
                validate_build_meta(meta)?;
                (left, Some(meta.to_owned()))
            }
            None => (raw, None),
        };
        let (core, pre_str) = match without_build.split_once('-') {
            Some((left, pre)) => (left, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parse_core_num(parts.next().ok_or("Missing major version.")?)?;
        let minor = parse_core_num(parts.next().ok_or("Missing minor version.")?)?;
        let patch = parse_core_num(parts.next().ok_or("Missing patch version.")?)?;
        if parts.next().is_some() {
            return Err("Semantic version must have exactly three numeric core parts.".into());
        }
        let mut pre = Vec::new();
        if let Some(pre_str) = pre_str {
            if pre_str.is_empty() {
                return Err("Empty pre-release suffix in semantic version.".into());
            }
            for seg in pre_str.split('.') {
                pre.push(parse_prerelease_ident(seg)?);
            }
        }
        Ok(Self {
            major,
            minor,
            patch,
            pre,
            build_meta,
        })
    }

    /// Return the semantic version compiled into this BurnOS binary.
    pub fn current() -> Self {
        Self::parse(CURRENT_VERSION).expect("CARGO_PKG_VERSION is valid SemVer")
    }

    /// True when this version carries pre-release identifiers.
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl PartialEq for SemVer {
    /// SemVer 2.0.0 §10: build metadata does not affect version equality or precedence.
    fn eq(&self, other: &Self) -> bool {
        self.major == other.major
            && self.minor == other.minor
            && self.patch == other.patch
            && self.pre == other.pre
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A normal release has higher precedence than a pre-release.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (i, ident) in self.pre.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                write!(f, "{ident}")?;
            }
        }
        if let Some(meta) = &self.build_meta {
            write!(f, "+{meta}")?;
        }
        Ok(())
    }
}

fn parse_core_num(part: &str) -> Result<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Version core components must be ASCII digits.".into());
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err("Version core components must not have leading zeros.".into());
    }
    part.parse::<u64>()
        .map_err(|_| "Version core number overflow.".into())
}

fn parse_prerelease_ident(seg: &str) -> Result<PreReleaseIdent> {
    if seg.is_empty()
        || !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("Invalid pre-release identifier in semantic version.".into());
    }
    if seg.bytes().all(|b| b.is_ascii_digit()) {
        if seg.len() > 1 && seg.starts_with('0') {
            return Err("Numeric pre-release identifier must not have leading zeros.".into());
        }
        let n = seg
            .parse::<u64>()
            .map_err(|_| "Numeric pre-release identifier overflow.")?;
        Ok(PreReleaseIdent::Numeric(n))
    } else {
        Ok(PreReleaseIdent::AlphaNumeric(seg.to_owned()))
    }
}

fn validate_build_meta(meta: &str) -> Result<()> {
    if meta.is_empty() {
        return Err("Empty build metadata in semantic version.".into());
    }
    for seg in meta.split('.') {
        if seg.is_empty()
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("Invalid build metadata segment in semantic version.".into());
        }
    }
    Ok(())
}

/// Supported BurnOS desktop release targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum TargetPlatform {
    #[serde(rename = "macos-arm64")]
    MacOsArm64,
    #[serde(rename = "windows-x64")]
    WindowsX64,
}

impl TargetPlatform {
    /// Detect the compile-time target platform if it is a supported release pair.
    pub const fn current() -> Option<Self> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Some(Self::MacOsArm64)
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            Some(Self::WindowsX64)
        }
        #[cfg(not(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "windows", target_arch = "x86_64")
        )))]
        {
            None
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "macos-arm64",
            Self::WindowsX64 => "windows-x64",
        }
    }

    pub const fn rust_target(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "aarch64-apple-darwin",
            Self::WindowsX64 => "x86_64-pc-windows-gnullvm",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "macOS Apple Silicon",
            Self::WindowsX64 => "Windows x64",
        }
    }
}

impl fmt::Display for TargetPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Update release channel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseChannel {
    #[default]
    Stable,
    Beta,
    Alpha,
}

impl ReleaseChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Alpha => "alpha",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" | "release" | "production" => Some(Self::Stable),
            "beta" | "preview" => Some(Self::Beta),
            "alpha" | "nightly" | "canary" => Some(Self::Alpha),
            _ => None,
        }
    }

    /// True if a manifest published on `manifest_channel` is eligible under `self`.
    pub const fn accepts(self, manifest_channel: Self) -> bool {
        match self {
            Self::Stable => matches!(manifest_channel, Self::Stable),
            Self::Beta => matches!(manifest_channel, Self::Stable | Self::Beta),
            Self::Alpha => true,
        }
    }
}

impl fmt::Display for ReleaseChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Packaging format of a downloadable release artifact.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetPackageFormat {
    #[default]
    RawBinary,
    AppBundleArchive,
    WindowsPortableZip,
}

/// Running BurnOS installation identity (SemVer + embedded `BurnOS2:<num>:<rev>!` ID).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstalledVersion {
    pub version: SemVer,
    pub build_id: Option<String>,
    pub build_number: Option<u32>,
    pub revision: Option<String>,
    pub platform: Option<TargetPlatform>,
}

impl InstalledVersion {
    /// Inspect the currently compiled BurnOS binary (`CARGO_PKG_VERSION` + `platform::build::ID`).
    pub fn current() -> Self {
        let parsed = build::current();
        Self {
            version: SemVer::current(),
            build_id: build::ID.and_then(|raw| build::Build::parse(raw).map(|_| raw.to_owned())),
            build_number: parsed.map(|b| b.number),
            revision: parsed.map(|b| b.revision.to_owned()),
            platform: TargetPlatform::current(),
        }
    }

    /// Construct a validated installation identity from explicit parts (useful for testing and staging).
    pub fn from_parts(
        version: &str,
        build_id: Option<&str>,
        platform: Option<TargetPlatform>,
    ) -> Result<Self> {
        let semver = SemVer::parse(version)?;
        let (owned_id, build_number, revision) = match build_id {
            Some(raw) => {
                let parsed = build::Build::parse(raw)
                    .ok_or("Invalid BurnOS build ID format (expected BurnOS2:<number>:<40-hex>!).")?;
                (
                    Some(raw.to_owned()),
                    Some(parsed.number),
                    Some(parsed.revision.to_owned()),
                )
            }
            None => (None, None, None),
        };
        Ok(Self {
            version: semver,
            build_id: owned_id,
            build_number,
            revision,
            platform,
        })
    }

    /// Voice-friendly summary of the installed build.
    pub fn summary(&self) -> String {
        let platform_label = self
            .platform
            .map(TargetPlatform::label)
            .unwrap_or("unknown platform");
        match self.build_number {
            Some(num) => format!("BurnOS {} (build {num}) on {platform_label}", self.version),
            None => format!(
                "BurnOS {} (unmarked development build) on {platform_label}",
                self.version
            ),
        }
    }
}

/// Single platform release artifact entry inside a [`ReleaseManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAsset {
    pub platform: TargetPlatform,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub filename: String,
    #[serde(default)]
    pub format: AssetPackageFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl ReleaseAsset {
    /// Strictly validate URL, SHA-256 digest, size bounds, filename safety, and optional signature.
    pub fn validate(&self) -> Result<()> {
        validate_https_url(&self.url)?;
        if !is_valid_sha256_hex(&self.sha256) {
            return Err("Release asset requires a 64-character lowercase hex SHA-256 digest.".into());
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_ASSET_BYTES {
            return Err("Release asset size is zero or exceeds the 2 GiB safety limit.".into());
        }
        if !is_safe_filename(&self.filename) {
            return Err("Release asset filename is unsafe or malformed.".into());
        }
        if let Some(sig) = &self.signature {
            if sig.is_empty()
                || sig.len() > 2048
                || !sig
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=_-:.".contains(&b))
            {
                return Err("Release asset signature contains unsupported characters.".into());
            }
        }
        Ok(())
    }
}

/// Signed/verified BurnOS release manifest document.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    pub build_id: String,
    #[serde(default)]
    pub channel: ReleaseChannel,
    pub published_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_build: Option<u32>,
    #[serde(default)]
    pub release_notes: String,
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseManifest {
    /// Parse and strictly validate a JSON release manifest payload.
    pub fn parse_json(raw: &[u8]) -> Result<Self> {
        if raw.is_empty() {
            return Err("Release manifest payload is empty.".into());
        }
        if raw.len() > MAX_MANIFEST_BYTES {
            return Err("Release manifest exceeds the 256 KiB size limit.".into());
        }
        let manifest: Self = serde_json::from_slice(raw)
            .map_err(|err| format!("Invalid release manifest JSON: {err}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Parse and strictly validate a UTF-8 JSON release manifest string.
    pub fn parse_str(raw: &str) -> Result<Self> {
        Self::parse_json(raw.as_bytes())
    }

    /// Validate schema version, SemVer, BurnOS build ID, release notes, and every asset.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "Unsupported release manifest schema version {} (expected {}).",
                self.schema_version, MANIFEST_SCHEMA_VERSION
            )
            .into());
        }
        let _semver = SemVer::parse(&self.version)?;
        let parsed_build = build::Build::parse(&self.build_id)
            .ok_or("Release manifest build_id must match BurnOS2:<number>:<40-hex>!.")?;
        if self.published_at == 0 {
            return Err("Release manifest published_at timestamp must be non-zero.".into());
        }
        if let Some(min_build) = self.min_supported_build {
            if min_build == 0 || min_build > parsed_build.number {
                return Err("Release manifest min_supported_build is invalid.".into());
            }
        }
        if self.release_notes.len() > MAX_RELEASE_NOTES_BYTES {
            return Err("Release notes exceed the 16 KiB limit.".into());
        }
        if self
            .release_notes
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err("Release notes contain illegal control characters.".into());
        }
        if privacy::sensitive(&self.release_notes) {
            return Err("Release notes were rejected because they contain sensitive credential syntax.".into());
        }
        if self.assets.is_empty() {
            return Err("Release manifest must declare at least one platform asset.".into());
        }
        let mut seen_platforms = BTreeSet::new();
        for asset in &self.assets {
            asset.validate()?;
            if !seen_platforms.insert(asset.platform) {
                return Err(format!(
                    "Release manifest declares duplicate assets for {}.",
                    asset.platform
                )
                .into());
            }
        }
        Ok(())
    }

    /// Return parsed SemVer for this manifest.
    pub fn semver(&self) -> Result<SemVer> {
        SemVer::parse(&self.version)
    }

    /// Return parsed BurnOS numeric build number and 40-hex commit revision.
    pub fn build(&self) -> Option<build::Build<'_>> {
        build::Build::parse(&self.build_id)
    }

    /// Numeric BurnOS build ID (validated during [`Self::validate`]).
    pub fn build_number(&self) -> Result<u32> {
        self.build()
            .map(|b| b.number)
            .ok_or_else(|| "Manifest build_id is invalid.".into())
    }

    /// Lowercase 40-character Git revision embedded in the build ID.
    pub fn revision(&self) -> Result<&str> {
        self.build()
            .map(|b| b.revision)
            .ok_or_else(|| "Manifest build_id is invalid.".into())
    }

    /// Look up the asset matching `platform`.
    pub fn asset_for(&self, platform: TargetPlatform) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|a| a.platform == platform)
    }

    /// Compare this manifest against `installed` under the configured `channel`.
    pub fn compare_against(
        &self,
        installed: &InstalledVersion,
        channel: ReleaseChannel,
    ) -> Result<UpdateComparison> {
        self.validate()?;
        if !channel.accepts(self.channel) {
            return Ok(UpdateComparison::ChannelMismatch {
                subscribed: channel,
                manifest: self.channel,
            });
        }
        let target_version = self.semver()?;
        let target_build = self.build_number()?;
        if let (Some(current_build), Some(min_build)) =
            (installed.build_number, self.min_supported_build)
        {
            if current_build < min_build {
                return Ok(UpdateComparison::BuildTooOld {
                    current_build,
                    min_supported_build: min_build,
                });
            }
        }
        let platform = match installed.platform {
            Some(p) => p,
            None => return Ok(UpdateComparison::UnsupportedPlatform),
        };
        if self.asset_for(platform).is_none() {
            return Ok(UpdateComparison::NoAssetForPlatform { platform });
        }

        // Prevent build-ID rollback even if SemVer claims to be newer.
        if let Some(current_build) = installed.build_number {
            if target_build < current_build {
                return Ok(UpdateComparison::DowngradeBlocked {
                    current_version: installed.version.clone(),
                    target_version,
                    current_build: Some(current_build),
                    target_build,
                });
            }
        }

        match target_version.cmp(&installed.version) {
            Ordering::Less => Ok(UpdateComparison::DowngradeBlocked {
                current_version: installed.version.clone(),
                target_version,
                current_build: installed.build_number,
                target_build,
            }),
            Ordering::Greater => Ok(UpdateComparison::UpdateAvailable {
                current_version: installed.version.clone(),
                target_version,
                current_build: installed.build_number,
                target_build,
                platform,
                reason: UpgradeReason::NewerSemVer,
            }),
            Ordering::Equal => match installed.build_number {
                Some(current_build) if target_build > current_build => {
                    Ok(UpdateComparison::UpdateAvailable {
                        current_version: installed.version.clone(),
                        target_version,
                        current_build: Some(current_build),
                        target_build,
                        platform,
                        reason: UpgradeReason::NewerBuildNumber,
                    })
                }
                Some(current_build) => Ok(UpdateComparison::UpToDate {
                    version: installed.version.clone(),
                    build: Some(current_build),
                }),
                None => Ok(UpdateComparison::UpdateAvailable {
                    current_version: installed.version.clone(),
                    target_version,
                    current_build: None,
                    target_build,
                    platform,
                    reason: UpgradeReason::MarkedReleaseOverDevBuild,
                }),
            },
        }
    }
}

/// Why a candidate release qualifies as an upgrade.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpgradeReason {
    NewerSemVer,
    NewerBuildNumber,
    MarkedReleaseOverDevBuild,
}

/// Outcome of comparing a validated [`ReleaseManifest`] against [`InstalledVersion`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateComparison {
    UpdateAvailable {
        current_version: SemVer,
        target_version: SemVer,
        current_build: Option<u32>,
        target_build: u32,
        platform: TargetPlatform,
        reason: UpgradeReason,
    },
    UpToDate {
        version: SemVer,
        build: Option<u32>,
    },
    DowngradeBlocked {
        current_version: SemVer,
        target_version: SemVer,
        current_build: Option<u32>,
        target_build: u32,
    },
    BuildTooOld {
        current_build: u32,
        min_supported_build: u32,
    },
    ChannelMismatch {
        subscribed: ReleaseChannel,
        manifest: ReleaseChannel,
    },
    NoAssetForPlatform {
        platform: TargetPlatform,
    },
    UnsupportedPlatform,
}

impl UpdateComparison {
    pub fn is_update_available(&self) -> bool {
        matches!(self, Self::UpdateAvailable { .. })
    }
}

/// Validate that a URL is strictly HTTPS, well-formed, and carries no embedded credentials.
pub fn validate_https_url(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(char::is_control) {
        return Err("URL is empty, too long, or contains control characters.".into());
    }
    if privacy::sensitive(raw) {
        return Err("URL must not contain credentials or tokens.".into());
    }
    let uri = UriAbsoluteStr::new(raw).map_err(|_| "Malformed absolute URL.")?;
    if !uri.scheme_str().eq_ignore_ascii_case("https") {
        return Err("Release update URLs must use HTTPS.".into());
    }
    let authority = uri
        .authority_str()
        .ok_or("Release update URL must have a valid host.")?;
    if authority.is_empty() || authority.contains('@') {
        return Err("Release update URL must not contain userinfo credentials.".into());
    }
    Ok(())
}

/// True when `hex` is a strict 64-character lowercase ASCII hexadecimal SHA-256 string.
pub fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// True when `name` is a single safe asset filename with no path separators or traversal.
pub fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !name.ends_with(['.', ' '])
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Compute lowercase hex SHA-256 of a regular file (refusing symlinks).
pub fn sha256_file(file_path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(file_path)?;
    if meta.is_symlink() || !meta.is_file() {
        return Err("SHA-256 target must be a regular non-symlink file.".into());
    }
    let mut input = File::open(file_path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Constant-time comparison of two lowercase hex SHA-256 strings.
pub fn digests_equal(actual: &str, expected: &str) -> bool {
    if actual.len() != 64 || expected.len() != 64 {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in actual.as_bytes().iter().zip(expected.as_bytes().iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Verify an in-memory payload against an expected lowercase SHA-256 hex digest.
pub fn verify_bytes_sha256(bytes: &[u8], expected_hex: &str) -> Result<()> {
    if !is_valid_sha256_hex(expected_hex) {
        return Err("Expected SHA-256 digest must be 64 lowercase hex characters.".into());
    }
    let actual = sha256_bytes(bytes);
    if !digests_equal(&actual, expected_hex) {
        return Err(format!(
            "SHA-256 verification failed (expected {}..., got {}...).",
            &expected_hex[..12],
            &actual[..12]
        )
        .into());
    }
    Ok(())
}

/// Verify a regular non-symlink file on disk against mandatory SHA-256 and optional exact byte length.
pub fn verify_file_sha256(
    file_path: &Path,
    expected_hex: &str,
    expected_size: Option<u64>,
) -> Result<u64> {
    if !is_valid_sha256_hex(expected_hex) {
        return Err("Expected SHA-256 digest must be 64 lowercase hex characters.".into());
    }
    let meta = fs::symlink_metadata(file_path)?;
    if meta.is_symlink() || !meta.is_file() {
        return Err("Artifact must be a regular non-symlink file.".into());
    }
    let actual_size = meta.len();
    if actual_size == 0 || actual_size > MAX_ASSET_BYTES {
        return Err("Artifact file size is outside allowed bounds.".into());
    }
    if let Some(expected) = expected_size {
        if actual_size != expected {
            return Err(format!(
                "Artifact size mismatch (expected {expected} bytes, got {actual_size} bytes)."
            )
            .into());
        }
    }
    let actual_hash = sha256_file(file_path)?;
    if !digests_equal(&actual_hash, expected_hex) {
        return Err(format!(
            "Artifact SHA-256 verification failed (expected {}..., got {}...).",
            &expected_hex[..12],
            &actual_hash[..12]
        )
        .into());
    }
    Ok(actual_size)
}
