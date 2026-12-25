//! Comprehensive unit and integration tests for C-12 (Automatic Updates) and
//! C-17 (Hermes-style Custom Local Model Configs and Voice Undo).

use super::*;
use crate::store::fixture;
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const REV_OLD: &str = "1111111111111111111111111111111111111111";
const REV_NEW: &str = "abcdef0123456789abcdef0123456789abcdef01";

fn temp_dir() -> Result<PathBuf> {
    let dir = fixture();
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn make_build_id(num: u32, rev: &str) -> String {
    format!("BurnOS2:{num}:{rev}!")
}

fn sample_manifest_json(
    version: &str,
    build_num: u32,
    channel: ReleaseChannel,
    mac_payload: &[u8],
    win_payload: &[u8],
    min_supported_build: Option<u32>,
) -> Vec<u8> {
    let manifest = ReleaseManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        version: version.to_owned(),
        build_id: make_build_id(build_num, REV_NEW),
        channel,
        published_at: 1_766_600_000,
        min_supported_build,
        release_notes: "Faster local voice and improved agent routing.".to_owned(),
        assets: vec![
            ReleaseAsset {
                platform: TargetPlatform::MacOsArm64,
                url: "https://releases.burnos.invalid/v2/burnos-macos-arm64.bin".to_owned(),
                sha256: sha256_bytes(mac_payload),
                size_bytes: mac_payload.len() as u64,
                filename: "burnos-macos-arm64.bin".to_owned(),
                format: AssetPackageFormat::RawBinary,
                signature: Some("ed25519:deadbeef0123456789".to_owned()),
            },
            ReleaseAsset {
                platform: TargetPlatform::WindowsX64,
                url: "https://releases.burnos.invalid/v2/burnos-windows-x64.exe".to_owned(),
                sha256: sha256_bytes(win_payload),
                size_bytes: win_payload.len() as u64,
                filename: "burnos-windows-x64.exe".to_owned(),
                format: AssetPackageFormat::RawBinary,
                signature: None,
            },
        ],
    };
    serde_json::to_vec_pretty(&manifest).expect("serialize test manifest")
}

struct MockTransport {
    manifests: Mutex<HashMap<String, Vec<u8>>>,
    assets: Mutex<HashMap<String, Vec<u8>>>,
    manifest_calls: AtomicUsize,
    download_calls: AtomicUsize,
}

impl MockTransport {
    fn new() -> Self {
        Self {
            manifests: Mutex::new(HashMap::new()),
            assets: Mutex::new(HashMap::new()),
            manifest_calls: AtomicUsize::new(0),
            download_calls: AtomicUsize::new(0),
        }
    }

    fn with_manifest(self, url: &str, bytes: Vec<u8>) -> Self {
        self.manifests
            .lock()
            .unwrap()
            .insert(url.to_owned(), bytes);
        self
    }

    fn with_asset(self, url: &str, bytes: Vec<u8>) -> Self {
        self.assets.lock().unwrap().insert(url.to_owned(), bytes);
        self
    }

    fn manifest_calls(&self) -> usize {
        self.manifest_calls.load(Ordering::SeqCst)
    }

    fn download_calls(&self) -> usize {
        self.download_calls.load(Ordering::SeqCst)
    }
}

impl UpdateTransport for MockTransport {
    fn fetch_manifest(&self, url: &str) -> Result<Vec<u8>> {
        self.manifest_calls.fetch_add(1, Ordering::SeqCst);
        self.manifests
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| format!("Mock manifest not found for {url}").into())
    }

    fn download_asset(&self, url: &str, destination: &Path, max_bytes: u64) -> Result<u64> {
        self.download_calls.fetch_add(1, Ordering::SeqCst);
        let bytes = self
            .assets
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| format!("Mock asset not found for {url}"))?;
        if bytes.len() as u64 > max_bytes {
            return Err("Mock download exceeded max_bytes.".into());
        }
        fs::write(destination, &bytes)?;
        Ok(bytes.len() as u64)
    }
}

// ===========================================================================
// 1. SemVer, Build ID, Manifest Validation & SHA-256 Tests
// ===========================================================================

#[test]
fn semver_strict_parsing_and_precedence() {
    let ordered = [
        "2.0.0-alpha.1",
        "2.0.0-alpha.2",
        "2.0.0-alpha.beta",
        "2.0.0-beta.1",
        "2.0.0-rc.1",
        "2.0.0",
        "2.0.1",
        "2.1.0",
        "3.0.0-alpha.1",
        "3.0.0",
    ];
    let parsed: Vec<SemVer> = ordered
        .iter()
        .map(|s| SemVer::parse(s).expect(s))
        .collect();
    for pair in parsed.windows(2) {
        assert!(pair[0] < pair[1], "{} should be < {}", pair[0], pair[1]);
    }

    // Build metadata is preserved for display but ignored for equality/ordering (SemVer §10).
    let a = SemVer::parse("2.0.0+build.100").unwrap();
    let b = SemVer::parse("2.0.0+build.200").unwrap();
    assert_eq!(a, b);
    assert_eq!(a.to_string(), "2.0.0+build.100");
    assert!(SemVer::parse("2.0.0-alpha.1").unwrap().is_prerelease());
    assert!(!a.is_prerelease());

    for bad in [
        "",
        "v2.0.0",
        "2.0",
        "2.0.0.1",
        "02.0.0",
        "2.00.0",
        "2.0.0-01",
        "2.0.0-",
        "2.0.0+",
        "2.0.0-alpha..1",
        "2.0.0 ",
        "2.0.0\n",
    ] {
        assert!(SemVer::parse(bad).is_err(), "should reject {bad:?}");
    }
}

#[test]
fn manifest_validation_rejects_malformed_and_unsafe_inputs() {
    let mac_bytes = b"burnos-macos-binary-v2";
    let win_bytes = b"burnos-windows-binary-v2";
    let valid = sample_manifest_json(
        "2.0.1",
        20040,
        ReleaseChannel::Stable,
        mac_bytes,
        win_bytes,
        Some(20030),
    );
    let parsed = ReleaseManifest::parse_json(&valid).expect("valid manifest");
    assert_eq!(parsed.build_number().unwrap(), 20040);
    assert_eq!(parsed.revision().unwrap(), REV_NEW);
    assert!(parsed.asset_for(TargetPlatform::MacOsArm64).is_some());
    assert!(parsed.asset_for(TargetPlatform::WindowsX64).is_some());

    // Reject unknown JSON field
    let mut raw_val: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    raw_val["injected"] = serde_json::json!(true);
    assert!(ReleaseManifest::parse_json(&serde_json::to_vec(&raw_val).unwrap()).is_err());

    // Reject oversized manifest
    let oversized = vec![b' '; MAX_MANIFEST_BYTES + 1];
    assert!(ReleaseManifest::parse_json(&oversized).is_err());

    // Reject wrong schema version
    let mut bad_schema = parsed.clone();
    bad_schema.schema_version = 99;
    assert!(bad_schema.validate().is_err());

    // Reject bad build ID
    let mut bad_build = parsed.clone();
    bad_build.build_id = "BurnOS2:0040:deadbeef!".to_owned();
    assert!(bad_build.validate().is_err());

    // Reject leaked credential in release notes
    let mut bad_notes = parsed.clone();
    bad_notes.release_notes = "Uses api_key=sk-1234567890abcdef".to_owned();
    assert!(bad_notes.validate().is_err());

    // Reject HTTP (non-HTTPS) asset URL
    let mut bad_http = parsed.clone();
    bad_http.assets[0].url = "http://releases.burnos.invalid/v2/app.bin".to_owned();
    assert!(bad_http.validate().is_err());

    // Reject credentials embedded in HTTPS URL
    let mut bad_userinfo = parsed.clone();
    bad_userinfo.assets[0].url = "https://user:pass@releases.burnos.invalid/v2/app.bin".to_owned();
    assert!(bad_userinfo.validate().is_err());

    // Reject uppercase or short SHA-256
    let mut bad_sha = parsed.clone();
    bad_sha.assets[0].sha256 = bad_sha.assets[0].sha256.to_ascii_uppercase();
    assert!(bad_sha.validate().is_err());
    bad_sha.assets[0].sha256 = "abcd".to_owned();
    assert!(bad_sha.validate().is_err());

    // Reject unsafe filename traversal
    let mut bad_name = parsed.clone();
    bad_name.assets[0].filename = "../escape.bin".to_owned();
    assert!(bad_name.validate().is_err());

    // Reject duplicate target platform entries
    let mut dup = parsed.clone();
    dup.assets[1].platform = TargetPlatform::MacOsArm64;
    assert!(dup.validate().is_err());

    // Reject min_supported_build > manifest build number
    let mut bad_min = parsed;
    bad_min.min_supported_build = Some(20041);
    assert!(bad_min.validate().is_err());
}

#[test]
fn comparison_matrix_semver_build_id_channels_and_platforms() {
    let mac = b"mac-payload";
    let win = b"win-payload";
    let manifest_bytes = sample_manifest_json(
        "2.0.1",
        20040,
        ReleaseChannel::Stable,
        mac,
        win,
        Some(20030),
    );
    let manifest = ReleaseManifest::parse_json(&manifest_bytes).unwrap();

    // 1. Newer SemVer -> UpdateAvailable(NewerSemVer)
    let older_ver = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )
    .unwrap();
    assert!(matches!(
        manifest
            .compare_against(&older_ver, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::UpdateAvailable {
            reason: UpgradeReason::NewerSemVer,
            platform: TargetPlatform::MacOsArm64,
            target_build: 20040,
            ..
        }
    ));

    // 2. Equal SemVer + higher numeric build ID -> UpdateAvailable(NewerBuildNumber)
    let older_build = InstalledVersion::from_parts(
        "2.0.1",
        Some(&make_build_id(20039, REV_OLD)),
        Some(TargetPlatform::WindowsX64),
    )
    .unwrap();
    assert!(matches!(
        manifest
            .compare_against(&older_build, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::UpdateAvailable {
            reason: UpgradeReason::NewerBuildNumber,
            platform: TargetPlatform::WindowsX64,
            ..
        }
    ));

    // 3. Equal SemVer + equal numeric build ID -> UpToDate
    let same = InstalledVersion::from_parts(
        "2.0.1",
        Some(&make_build_id(20040, REV_NEW)),
        Some(TargetPlatform::MacOsArm64),
    )
    .unwrap();
    assert!(matches!(
        manifest
            .compare_against(&same, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::UpToDate {
            build: Some(20040),
            ..
        }
    ));

    // 4. Higher installed build ID -> DowngradeBlocked even if SemVer claims higher
    let newer_build = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20050, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )
    .unwrap();
    assert!(matches!(
        manifest
            .compare_against(&newer_build, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::DowngradeBlocked { .. }
    ));

    // 5. Higher installed SemVer -> DowngradeBlocked
    let newer_ver = InstalledVersion::from_parts(
        "2.1.0",
        Some(&make_build_id(20040, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )
    .unwrap();
    assert!(matches!(
        manifest
            .compare_against(&newer_ver, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::DowngradeBlocked { .. }
    ));

    // 6. Unmarked dev build at equal SemVer -> MarkedReleaseOverDevBuild
    let dev_build = InstalledVersion::from_parts(
        "2.0.1",
        None,
        Some(TargetPlatform::MacOsArm64),
    )
    .unwrap();
    assert!(matches!(
        manifest
            .compare_against(&dev_build, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::UpdateAvailable {
            reason: UpgradeReason::MarkedReleaseOverDevBuild,
            ..
        }
    ));

    // 7. Build too old for direct upgrade -> BuildTooOld
    let ancient = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20010, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )
    .unwrap();
    assert_eq!(
        manifest
            .compare_against(&ancient, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::BuildTooOld {
            current_build: 20010,
            min_supported_build: 20030,
        }
    );

    // 8. Channel filtering: Stable subscription rejects Beta manifest; Beta accepts Beta
    let beta_bytes = sample_manifest_json(
        "2.1.0-beta.1",
        20045,
        ReleaseChannel::Beta,
        mac,
        win,
        None,
    );
    let beta_manifest = ReleaseManifest::parse_json(&beta_bytes).unwrap();
    assert_eq!(
        beta_manifest
            .compare_against(&older_ver, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::ChannelMismatch {
            subscribed: ReleaseChannel::Stable,
            manifest: ReleaseChannel::Beta,
        }
    );
    assert!(
        beta_manifest
            .compare_against(&older_ver, ReleaseChannel::Beta)
            .unwrap()
            .is_update_available()
    );

    // 9. Missing platform asset -> NoAssetForPlatform
    let mut mac_only = manifest;
    mac_only
        .assets
        .retain(|a| a.platform == TargetPlatform::MacOsArm64);
    assert_eq!(
        mac_only
            .compare_against(&older_build, ReleaseChannel::Stable)
            .unwrap(),
        UpdateComparison::NoAssetForPlatform {
            platform: TargetPlatform::WindowsX64,
        }
    );
}

#[test]
fn sha256_verification_catches_corruption_size_mismatch_and_symlinks() -> Result<()> {
    let dir = temp_dir()?;
    let payload = b"BurnOS verified payload bytes";
    let expected = sha256_bytes(payload);
    verify_bytes_sha256(payload, &expected)?;
    assert!(verify_bytes_sha256(b"BurnOS tampered payload bytes", &expected).is_err());

    let artifact = dir.join("payload.bin");
    fs::write(&artifact, payload)?;
    assert_eq!(
        verify_file_sha256(&artifact, &expected, Some(payload.len() as u64))?,
        payload.len() as u64
    );
    assert!(verify_file_sha256(&artifact, &expected, Some(payload.len() as u64 + 1)).is_err());

    #[cfg(unix)]
    {
        let link = dir.join("payload-link.bin");
        std::os::unix::fs::symlink(&artifact, &link)?;
        assert!(verify_file_sha256(&link, &expected, None).is_err());
        assert!(sha256_file(&link).is_err());
    }

    fs::remove_dir_all(dir)?;
    Ok(())
}

// ===========================================================================
// 2. Offline-First Policy, Staging, Atomic Swap & Rollback Tests
// ===========================================================================

#[test]
fn updater_is_strictly_offline_first_until_opted_in_or_explicitly_requested() -> Result<()> {
    let dir = temp_dir()?;
    let installed = InstalledVersion::from_parts(
        "2.0.0-alpha.1",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )?;
    let url = "https://releases.burnos.invalid/v2/manifest.json";
    let mac = b"mac-v2-binary";
    let win = b"win-v2-binary";
    let manifest_bytes = sample_manifest_json("2.0.1", 20040, ReleaseChannel::Stable, mac, win, None);

    let transport = MockTransport::new()
        .with_manifest(url, manifest_bytes.clone())
        .with_asset("https://releases.burnos.invalid/v2/burnos-macos-arm64.bin", mac.to_vec());

    let mut updater = Updater::new(installed, dir.join("updates"));
    updater.policy_mut().set_manifest_url(url)?;
    assert!(!updater.policy().network_opt_in);
    assert!(!updater.policy().auto_check);

    // OfflineTransport never succeeds
    assert!(OfflineTransport.fetch_manifest(url).is_err());
    assert!(OfflineTransport.download_asset(url, &dir.join("x"), 100).is_err());

    // Background check and policy-gated check_now MUST NOT touch transport
    assert_eq!(
        updater.check_background(&transport)?,
        CheckOutcome::OfflineSkipped
    );
    assert_eq!(
        updater.check_now(&transport)?,
        CheckOutcome::OfflineSkipped
    );
    assert_eq!(transport.manifest_calls(), 0);
    assert_eq!(transport.download_calls(), 0);

    // Pure offline manifest check works with zero network transport calls
    let offline_checked = updater.check_manifest_bytes(&manifest_bytes)?;
    assert!(matches!(
        offline_checked,
        CheckOutcome::Checked {
            comparison: UpdateComparison::UpdateAvailable { .. },
            ..
        }
    ));
    assert_eq!(transport.manifest_calls(), 0);

    // Explicit one-shot user check hits transport once without persisting opt-in
    let explicit = updater.check_explicit(&transport)?;
    assert!(matches!(explicit, CheckOutcome::Checked { .. }));
    assert_eq!(transport.manifest_calls(), 1);
    assert!(!updater.policy().network_opt_in);
    assert!(!updater.policy().auto_check);

    // Opting in enables check_now; enabling auto_check enables check_background
    updater.set_network_opt_in(true);
    assert!(updater.check_now(&transport).is_ok());
    assert_eq!(transport.manifest_calls(), 2);
    assert_eq!(
        updater.check_background(&transport)?,
        CheckOutcome::OfflineSkipped
    );
    assert_eq!(transport.manifest_calls(), 2);

    updater.set_auto_check(true);
    assert!(matches!(
        updater.check_background(&transport)?,
        CheckOutcome::Checked { .. }
    ));
    assert_eq!(transport.manifest_calls(), 3);

    // Turning network_opt_in off disables auto_check too
    updater.set_network_opt_in(false);
    assert!(!updater.policy().auto_check);
    assert_eq!(
        updater.check_background(&transport)?,
        CheckOutcome::OfflineSkipped
    );
    assert_eq!(transport.manifest_calls(), 3);

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn staging_enforces_user_consent_and_mandatory_sha256_cleanup() -> Result<()> {
    let dir = temp_dir()?;
    let installed = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )?;
    let url = "https://releases.burnos.invalid/v2/manifest.json";
    let good_mac = b"good-mac-binary-v2";
    let bad_mac = b"evil-mac-binary-v2";
    let win = b"win-binary-v2";
    let manifest_bytes =
        sample_manifest_json("2.0.1", 20040, ReleaseChannel::Stable, good_mac, win, None);
    let manifest = ReleaseManifest::parse_json(&manifest_bytes)?;

    let tampered_transport = MockTransport::new()
        .with_manifest(url, manifest_bytes)
        .with_asset(
            "https://releases.burnos.invalid/v2/burnos-macos-arm64.bin",
            bad_mac.to_vec(),
        );

    let mut updater = Updater::new(installed, dir.join("updates"));

    // Without explicit consent, transport is never invoked
    assert!(updater.stage_update(&tampered_transport, &manifest, false).is_err());
    assert_eq!(tampered_transport.download_calls(), 0);

    // With consent, corrupted payload fails SHA-256 and leaves no partial or final staged file
    let err = updater
        .stage_update(&tampered_transport, &manifest, true)
        .unwrap_err();
    assert!(err.to_string().contains("SHA-256"), "{err}");
    assert_eq!(tampered_transport.download_calls(), 1);
    assert!(updater.staged().is_none());
    let stage_dir = dir
        .join("updates/staging")
        .join(format!("20040-{}", &REV_NEW[..8]));
    assert!(!stage_dir.join("burnos-macos-arm64.bin").exists());
    assert!(!stage_dir.join("burnos-macos-arm64.bin.partial").exists());

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn staged_atomic_swap_plan_persistence_and_rollback_end_to_end() -> Result<()> {
    let dir = temp_dir()?;
    let install_dir = dir.join("install");
    fs::create_dir_all(&install_dir)?;
    let target_bin = install_dir.join("burnos");
    let v1_bytes = b"BurnOS-2.0.0-build-20038-original-binary";
    let v2_bytes = b"BurnOS-2.0.1-build-20040-upgraded-binary-payload";
    let win_bytes = b"BurnOS-2.0.1-windows-binary";
    fs::write(&target_bin, v1_bytes)?;
    let v1_hash = sha256_bytes(v1_bytes);
    let v2_hash = sha256_bytes(v2_bytes);

    let installed = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )?;
    let manifest_url = "https://releases.burnos.invalid/v2/manifest.json";
    let manifest_bytes =
        sample_manifest_json("2.0.1", 20040, ReleaseChannel::Stable, v2_bytes, win_bytes, None);
    let transport = MockTransport::new()
        .with_manifest(manifest_url, manifest_bytes)
        .with_asset(
            "https://releases.burnos.invalid/v2/burnos-macos-arm64.bin",
            v2_bytes.to_vec(),
        );

    let staging_root = dir.join("updates");
    let mut updater = Updater::new(installed.clone(), staging_root.clone());
    updater.policy_mut().set_manifest_url(manifest_url)?;

    // Check -> Stage -> Prepare Plan -> Inspect persisted Plan -> Apply Swap
    let CheckOutcome::Checked { manifest, comparison } = updater.check_explicit(&transport)? else {
        panic!("expected Checked outcome");
    };
    assert!(comparison.is_update_available());

    let staged = updater.stage_update(&transport, &manifest, true)?;
    assert_eq!(staged.sha256, v2_hash);
    assert_eq!(staged.size_bytes, v2_bytes.len() as u64);

    let mut plan = updater.prepare_swap_plan(&staged, &target_bin)?;
    assert_eq!(plan.state, SwapState::Planned);
    assert_eq!(plan.backup_sha256.as_deref(), Some(v1_hash.as_str()));
    assert!(!plan.steps.is_empty());
    assert!(!plan.rollback_steps.is_empty());
    assert_eq!(updater.load_plan()?, Some(plan.clone()));

    let receipt = updater.apply_swap(&mut plan)?;
    assert_eq!(receipt.version, "2.0.1");
    assert_eq!(receipt.verified_sha256, v2_hash);
    assert!(receipt.restart_required);
    assert_eq!(plan.state, SwapState::Swapped);
    assert_eq!(fs::read(&target_bin)?, v2_bytes);
    assert_eq!(fs::read(&plan.backup_path)?, v1_bytes);

    // Simulate restart by opening a fresh Updater instance, loading plan.json, and rolling back
    let mut restarted = Updater::new(installed, staging_root);
    let mut persisted_plan = restarted.load_plan()?.expect("persisted swap plan");
    assert_eq!(persisted_plan.state, SwapState::Swapped);

    let rollback = restarted.rollback(&mut persisted_plan)?;
    assert_eq!(rollback.restored_version, "2.0.0");
    assert_eq!(rollback.verified_sha256.as_deref(), Some(v1_hash.as_str()));
    assert_eq!(persisted_plan.state, SwapState::RolledBack);
    assert_eq!(fs::read(&target_bin)?, v1_bytes);

    // Second rollback on already RolledBack plan is refused
    assert!(restarted.rollback(&mut persisted_plan).is_err());

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn swap_detects_toctou_tampering_before_touching_installed_binary() -> Result<()> {
    let dir = temp_dir()?;
    let target_bin = dir.join("burnos");
    let v1_bytes = b"original-v1-binary";
    let v2_bytes = b"upgraded-v2-binary";
    fs::write(&target_bin, v1_bytes)?;

    let local_v2 = dir.join("offline-v2.bin");
    fs::write(&local_v2, v2_bytes)?;

    let installed = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )?;
    let manifest_bytes =
        sample_manifest_json("2.0.1", 20040, ReleaseChannel::Stable, v2_bytes, v2_bytes, None);
    let manifest = ReleaseManifest::parse_json(&manifest_bytes)?;

    let mut updater = Updater::new(installed, dir.join("updates"));
    let staged = updater.stage_local_artifact(&manifest, &local_v2)?;
    let mut plan = updater.prepare_swap_plan(&staged, &target_bin)?;

    // Tamper with the staged file between prepare_swap_plan and apply_swap
    fs::write(&plan.staged_path, b"TAMPERED-v2-binary")?;
    let err = updater.apply_swap(&mut plan).unwrap_err();
    assert!(err.to_string().contains("SHA-256"), "{err}");
    // Original binary was never touched or overwritten
    assert_eq!(fs::read(&target_bin)?, v1_bytes);
    assert_eq!(plan.state, SwapState::Planned);

    fs::remove_dir_all(dir)?;
    Ok(())
}

// ===========================================================================
// 3. Hermes Custom Local Model Configs + TOML/JSON + Voice Undo Tests (C-17)
// ===========================================================================

#[test]
fn local_model_registry_supports_gguf_and_all_openai_compatible_local_servers() -> Result<()> {
    let dir = temp_dir()?;
    let gguf_file = dir.join("Qwen3-8B-Q4_K_M.gguf");
    let gguf_bytes = b"GGUF\x03\0\0\0custom-local-weights-header-check";
    fs::write(&gguf_file, gguf_bytes)?;
    let gguf_sha = sha256_bytes(gguf_bytes);

    let gguf_cfg = LocalModelConfig::gguf("qwen3-local", "Qwen3 8B GGUF", &gguf_file)
        .with_sha256(&gguf_sha)
        .with_context_length(16384)
        .with_temperature(0.4)
        .with_top_p(0.92)
        .with_system_prompt("Be concise and accurate.")
        .with_tags(["fast", "offline"]);
    assert_eq!(gguf_cfg.verify_gguf_on_disk()?, gguf_bytes.len() as u64);
    assert!(gguf_cfg.source.is_strictly_local());
    assert!(gguf_cfg.source.chat_completions_url().is_none());

    let ollama_cfg = LocalModelConfig::ollama("ollama-qwen3", "Ollama Qwen3", "qwen3:8b")
        .with_context_length(32768)
        .with_temperature(0.6);
    assert_eq!(
        ollama_cfg.source.chat_completions_url().as_deref(),
        Some("http://127.0.0.1:11434/v1/chat/completions")
    );
    assert_eq!(
        ollama_cfg.source.models_url().as_deref(),
        Some("http://127.0.0.1:11434/v1/models")
    );
    assert!(ollama_cfg.source.is_strictly_local());

    let llama_cfg = LocalModelConfig::llama_cpp("llama-coder", "llama.cpp Coder", "qwen2.5-coder")
        .with_base_url("http://localhost:8088/v1");
    assert!(llama_cfg.source.is_strictly_local());

    let lmstudio_cfg = LocalModelConfig::lm_studio("lmstudio-mistral", "LM Studio Mistral", "mistral-7b")
        .with_top_p(0.85);
    assert_eq!(
        lmstudio_cfg.source.chat_completions_url().as_deref(),
        Some("http://127.0.0.1:1234/v1/chat/completions")
    );

    let vllm_cfg = LocalModelConfig::vllm("vllm-deepseek", "vLLM DeepSeek", "deepseek-r1-distill")
        .with_base_url("http://[::1]:8000/v1")
        .with_api_key_env("VLLM_LOCAL_TOKEN");
    assert!(vllm_cfg.source.is_strictly_local());

    let lan_cfg = LocalModelConfig::openai_server(
        "lan-box",
        "Workstation GPU",
        LocalServerKind::CustomOpenAi,
        "https://gpu-box.lan.invalid:8443/v1",
        "qwen3-32b",
    );
    assert!(!lan_cfg.source.is_strictly_local());

    let mut reg = LocalModelRegistry::new();
    for cfg in [gguf_cfg, ollama_cfg, llama_cfg, lmstudio_cfg, vllm_cfg, lan_cfg] {
        assert!(reg.register(cfg)?);
    }
    assert_eq!(reg.len(), 6);

    // Separate Chat vs Agent active selectors work independently
    reg.select(ModelRole::Chat, ActiveModelChoice::Custom("qwen3-local".into()))?;
    reg.select(ModelRole::Agent, ActiveModelChoice::Custom("vllm-deepseek".into()))?;
    assert_eq!(reg.active_chat().unwrap().id, "qwen3-local");
    assert_eq!(reg.active_agent().unwrap().id, "vllm-deepseek");

    // Removing active Chat model resets ONLY Chat to BuiltIn, preserving Agent
    reg.remove("qwen3-local")?;
    assert_eq!(reg.active_chat_choice(), &ActiveModelChoice::BuiltIn);
    assert_eq!(reg.active_agent().unwrap().id, "vllm-deepseek");

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn local_model_validation_blocks_unsafe_paths_urls_secrets_and_bad_params() {
    let bad_configs = [
        // Reserved ID
        LocalModelConfig::ollama("built_in", "Invalid", "qwen3:8b"),
        // Parent traversal in GGUF path
        LocalModelConfig::gguf("bad-gguf", "Bad", "../outside/model.gguf"),
        // Non-.gguf extension
        LocalModelConfig::gguf("bad-ext", "Bad", "/models/weights.bin"),
        // Non-http/https scheme
        LocalModelConfig::openai_server(
            "bad-scheme",
            "Bad",
            LocalServerKind::CustomOpenAi,
            "file:///etc/passwd",
            "x",
        ),
        // Embedded credentials in server URL
        LocalModelConfig::openai_server(
            "bad-creds",
            "Bad",
            LocalServerKind::Ollama,
            "http://user:secret@127.0.0.1:11434/v1",
            "qwen3:8b",
        ),
        // Raw API key passed in api_key_env instead of env var name
        LocalModelConfig::ollama("bad-env", "Bad", "qwen3:8b").with_api_key_env("sk-live-secret"),
        // Secret inside system prompt
        LocalModelConfig::ollama("bad-prompt", "Bad", "qwen3:8b")
            .with_system_prompt("Use Authorization: Bearer sk-1234567890abcdef"),
        // Out-of-range temperature
        LocalModelConfig::ollama("bad-temp", "Bad", "qwen3:8b").with_temperature(2.5),
        LocalModelConfig::ollama("nan-temp", "Bad", "qwen3:8b").with_temperature(f32::NAN),
        // Out-of-range top_p
        LocalModelConfig::ollama("bad-topp", "Bad", "qwen3:8b").with_top_p(0.0),
        // Out-of-range context length
        LocalModelConfig::ollama("bad-ctx", "Bad", "qwen3:8b").with_context_length(64),
    ];

    let mut reg = LocalModelRegistry::new();
    for cfg in bad_configs {
        assert!(
            reg.register(cfg.clone()).is_err(),
            "expected validation failure for {}",
            cfg.id
        );
    }
    assert!(reg.is_empty());
}

#[test]
fn toml_and_json_roundtrip_export_import_and_file_persistence() -> Result<()> {
    let dir = temp_dir()?;
    let mut reg = LocalModelRegistry::new();
    reg.register(
        LocalModelConfig::gguf("local-gguf", "My Local \"Qwen3\"", "/models/Qwen3-4B.gguf")
            .with_sha256("a".repeat(64))
            .with_context_length(16384)
            .with_temperature(0.5)
            .with_top_p(0.95)
            .with_system_prompt("Line 1 with \"quotes\" and \\backslash\\\nLine 2: concise.")
            .with_tags(["offline", "fast"]),
    )?;
    reg.register(
        LocalModelConfig::ollama("ollama-coder", "Ollama Coder", "qwen2.5-coder:14b")
            .with_context_length(65536)
            .with_temperature(0.2)
            .with_top_p(0.85)
            .with_api_key_env("OLLAMA_TOKEN"),
    )?;
    reg.select(ModelRole::Chat, ActiveModelChoice::Custom("local-gguf".into()))?;
    reg.select(ModelRole::Agent, ActiveModelChoice::Custom("ollama-coder".into()))?;

    // TOML round-trip (serialized by export_toml, parsed by toml::from_str!)
    let toml_text = reg.export_toml()?;
    let from_toml = LocalModelRegistry::import_toml(&toml_text)?;
    assert_eq!(from_toml.list(), reg.list());
    assert_eq!(from_toml.active_chat_choice(), reg.active_chat_choice());
    assert_eq!(from_toml.active_agent_choice(), reg.active_agent_choice());

    // JSON round-trip
    let json_text = reg.export_json()?;
    let from_json = LocalModelRegistry::import_json(&json_text)?;
    assert_eq!(from_json.list(), reg.list());
    assert_eq!(from_json.active_chat_choice(), reg.active_chat_choice());
    assert_eq!(from_json.active_agent_choice(), reg.active_agent_choice());

    // Atomic file save/load for both .toml and .json
    let toml_file = dir.join("local-models.toml");
    let json_file = dir.join("local-models.json");
    reg.save_to_file(&toml_file)?;
    reg.save_to_file(&json_file)?;
    assert_eq!(LocalModelRegistry::load_from_file(&toml_file)?.list(), reg.list());
    assert_eq!(LocalModelRegistry::load_from_file(&json_file)?.list(), reg.list());

    // Reject dangling active selector in imported TOML
    let dangling_toml = r#"
schema_version = 1

[active]
chat = "does-not-exist"
agent = "built_in"
"#;
    assert!(LocalModelRegistry::import_toml(dangling_toml).is_err());

    // Undoable merge_from_toml
    let mut target = LocalModelRegistry::new();
    let report = target.merge_from_toml(&toml_text)?;
    assert_eq!(report.added, 2);
    assert!(report.chat_changed && report.agent_changed);
    assert_eq!(target.len(), 2);
    let undone = target.undo().expect("undo import");
    assert!(undone.description.contains("TOML"));
    assert!(target.is_empty());
    assert_eq!(target.active_chat_choice(), &ActiveModelChoice::BuiltIn);
    assert_eq!(target.active_agent_choice(), &ActiveModelChoice::BuiltIn);

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn bounded_undo_stack_and_redo_for_instant_voice_undo() -> Result<()> {
    let mut reg = LocalModelRegistry::with_undo_capacity(3);
    assert_eq!(reg.undo_capacity(), 3);
    assert!(!reg.can_undo());
    assert!(reg.undo().is_none());

    // 5 mutations with capacity 3 -> oldest 2 evicted, newest 3 preserved
    reg.register(LocalModelConfig::ollama("m1", "Model One", "qwen3:4b"))?; // 1
    reg.register(LocalModelConfig::lm_studio("m2", "Model Two", "mistral"))?; // 2
    reg.select(ModelRole::Chat, ActiveModelChoice::Custom("m1".into()))?; // 3
    reg.select(ModelRole::Agent, ActiveModelChoice::Custom("m2".into()))?; // 4
    reg.update_params(
        "m2",
        ModelParamPatch {
            temperature: Some(0.15),
            context_length: Some(32768),
            ..Default::default()
        },
    )?; // 5

    // No-op selection does not push duplicate undo entry
    let noop = reg.select(ModelRole::Agent, ActiveModelChoice::Custom("m2".into()))?;
    assert!(!noop.changed);
    assert_eq!(reg.undo_depth(), 3);

    // Undo #1: reverts params on m2
    let u1 = reg.undo().unwrap();
    assert_eq!(u1.remaining_undo, 2);
    assert_eq!(u1.remaining_redo, 1);
    assert!((reg.get("m2").unwrap().params.temperature - 0.7).abs() < 1e-6);
    assert_eq!(reg.get("m2").unwrap().params.context_length, 8192);

    // Undo #2: reverts Agent selection back to BuiltIn while Chat stays m1
    let u2 = reg.undo().unwrap();
    assert_eq!(u2.active_chat, ActiveModelChoice::Custom("m1".into()));
    assert_eq!(u2.active_agent, ActiveModelChoice::BuiltIn);

    // Undo #3: reverts Chat selection back to BuiltIn
    let u3 = reg.undo().unwrap();
    assert_eq!(u3.active_chat, ActiveModelChoice::BuiltIn);
    assert_eq!(u3.remaining_undo, 0);
    // Stack exhausted because oldest 2 register operations were evicted by capacity=3
    assert!(reg.undo().is_none());
    assert_eq!(reg.len(), 2);

    // Redo restores Chat -> m1
    let r1 = reg.redo().unwrap();
    assert_eq!(r1.active_chat, ActiveModelChoice::Custom("m1".into()));
    assert_eq!(r1.remaining_redo, 2);

    // Any fresh mutation clears the redo stack
    reg.select(ModelRole::Both, ActiveModelChoice::Custom("m2".into()))?;
    assert!(!reg.can_redo());
    Ok(())
}

// ===========================================================================
// 4. Natural Voice Command Parsing & Voice Session Integration Tests
// ===========================================================================

#[test]
fn parse_voice_command_handles_updates_and_rejects_negations() {
    assert_eq!(
        parse_voice_command("Could you check for updates please?"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::CheckForUpdates))
    );
    assert_eq!(
        parse_voice_command("Is there a new version?"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::CheckForUpdates))
    );
    assert_eq!(
        parse_voice_command("What version is installed?"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::ShowVersion))
    );
    assert_eq!(
        parse_voice_command("Install the update"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::InstallUpdate))
    );
    assert_eq!(
        parse_voice_command("Roll back the update"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::RollbackUpdate))
    );
    assert_eq!(
        parse_voice_command("Undo the update"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::RollbackUpdate))
    );
    assert_eq!(
        parse_voice_command("Enable automatic updates"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::SetAutoUpdate {
            enabled: true
        }))
    );
    assert_eq!(
        parse_voice_command("Stay offline for updates"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::SetAutoUpdate {
            enabled: false
        }))
    );
    assert_eq!(
        parse_voice_command("Switch to beta updates"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::SetChannel {
            channel: ReleaseChannel::Beta
        }))
    );
    assert_eq!(
        parse_voice_command("Set update channel to stable"),
        Some(VoiceCommand::Update(UpdateVoiceCommand::SetChannel {
            channel: ReleaseChannel::Stable
        }))
    );

    // Negations, reported speech, and unrelated chat must NOT parse as commands
    for ignored in [
        "Do not check for updates",
        "Don't install the update",
        "Never enable automatic updates",
        "She said install the update",
        "Should I update BurnOS?",
        "How do I roll back an update?",
        "What is the weather in Boston?",
    ] {
        assert_eq!(parse_voice_command(ignored), None, "should ignore: {ignored}");
    }
}

#[test]
fn parse_voice_command_handles_custom_local_models_and_voice_undo() {
    assert_eq!(
        parse_voice_command("Show my custom models"),
        Some(VoiceCommand::LocalModel(LocalModelVoiceCommand::ListModels))
    );
    assert_eq!(
        parse_voice_command("Add Ollama model Qwen3:8B for agents please."),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::Ollama,
                model_id: "Qwen3:8B".to_owned(),
                base_url: None,
                role: Some(ModelRole::Agent),
            }
        ))
    );
    assert_eq!(
        parse_voice_command(
            "Connect LM Studio model mistral-7b at http://127.0.0.1:1234/v1 for chat"
        ),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::LmStudio,
                model_id: "mistral-7b".to_owned(),
                base_url: Some("http://127.0.0.1:1234/v1".to_owned()),
                role: Some(ModelRole::Chat),
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Add GGUF model /models/Qwen3-8B.gguf as Local Coder for agents"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddGgufModel {
                gguf_path: "/models/Qwen3-8B.gguf".to_owned(),
                label: Some("Local Coder".to_owned()),
                role: Some(ModelRole::Agent),
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Switch chat model to Ollama Coder"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::SelectModel {
                role: ModelRole::Chat,
                query: "ollama coder".to_owned(),
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Set temperature to zero point two"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::SetTemperature {
                value: 0.2,
                target: None,
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Set top p to 0.85 for coder"),
        Some(VoiceCommand::LocalModel(LocalModelVoiceCommand::SetTopP {
            value: 0.85,
            target: Some("coder".to_owned()),
        }))
    );
    assert_eq!(
        parse_voice_command("Set context window to 32k"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::SetContextLength {
                tokens: 32768,
                target: None,
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Set system prompt to Answer in one crisp sentence."),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::SetSystemPrompt {
                prompt: "Answer in one crisp sentence".to_owned(),
                target: None,
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Export custom models to TOML"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::ExportConfig {
                format: ConfigFormat::Toml
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Export local models as JSON"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::ExportConfig {
                format: ConfigFormat::Json
            }
        ))
    );
    assert_eq!(
        parse_voice_command("Undo the model change"),
        Some(VoiceCommand::LocalModel(LocalModelVoiceCommand::Undo))
    );
    assert_eq!(
        parse_voice_command("Undo"),
        Some(VoiceCommand::LocalModel(LocalModelVoiceCommand::Undo))
    );
    assert_eq!(
        parse_voice_command("Redo"),
        Some(VoiceCommand::LocalModel(LocalModelVoiceCommand::Redo))
    );
}

#[test]
fn voice_pipeline_end_to_end_custom_models_and_instant_undo() -> Result<()> {
    let mut reg = LocalModelRegistry::new();

    let run = |reg: &mut LocalModelRegistry, spoken: &str| -> Result<String> {
        let Some(VoiceCommand::LocalModel(cmd)) = parse_voice_command(spoken) else {
            return Err(format!("Failed to parse voice command: {spoken}").into());
        };
        execute_local_model_command(reg, &cmd)
    };

    // 1. Add Ollama model directly for agents (atomic undo step)
    let r1 = run(&mut reg, "Add Ollama model qwen3:8b for agents")?;
    assert!(r1.contains("agents") && r1.contains("undo"), "{r1}");
    assert_eq!(reg.active_chat_choice(), &ActiveModelChoice::BuiltIn);
    assert_eq!(reg.active_agent().unwrap().id, "ollama-qwen3-8b");

    // 2. Add GGUF model directly for chat
    let r2 = run(
        &mut reg,
        "Add GGUF model /models/FastChat.gguf as Fast Chat for chat",
    )?;
    assert!(r2.contains("chat"), "{r2}");
    assert_eq!(reg.active_chat().unwrap().id, "fast-chat");
    assert_eq!(reg.active_agent().unwrap().id, "ollama-qwen3-8b");

    // 3. Tweak temperature & context length on active chat model via voice
    run(&mut reg, "Set temperature to zero point three")?;
    run(&mut reg, "Set context window to 16k")?;
    let chat_model = reg.active_chat().unwrap();
    assert!((chat_model.params.temperature - 0.3).abs() < 1e-6);
    assert_eq!(chat_model.params.context_length, 16384);

    // 4. Export to TOML via voice and validate it parses cleanly
    let exported_toml = run(&mut reg, "Export custom models to TOML")?;
    let reloaded = LocalModelRegistry::import_toml(&exported_toml)?;
    assert_eq!(reloaded.len(), 2);
    assert_eq!(reloaded.active_chat().unwrap().id, "fast-chat");
    assert_eq!(reloaded.active_agent().unwrap().id, "ollama-qwen3-8b");

    // 5. Voice undo unwinds context length -> temperature -> GGUF add+select -> Ollama add+select
    let u1 = run(&mut reg, "Undo")?;
    assert!(u1.contains("Undid"), "{u1}");
    assert_eq!(reg.active_chat().unwrap().params.context_length, 8192);

    run(&mut reg, "Undo that")?;
    assert!((reg.active_chat().unwrap().params.temperature - 0.7).abs() < 1e-6);

    run(&mut reg, "Undo model change")?;
    assert_eq!(reg.active_chat_choice(), &ActiveModelChoice::BuiltIn);
    assert!(reg.get("fast-chat").is_none());
    assert_eq!(reg.active_agent().unwrap().id, "ollama-qwen3-8b");

    run(&mut reg, "Undo")?;
    assert!(reg.is_empty());
    assert_eq!(reg.active_agent_choice(), &ActiveModelChoice::BuiltIn);

    // Redo brings Ollama agent model right back
    run(&mut reg, "Redo")?;
    assert_eq!(reg.active_agent().unwrap().id, "ollama-qwen3-8b");

    Ok(())
}

#[test]
fn installed_version_current_and_downgrade_staging_gate() -> Result<()> {
    let current = InstalledVersion::current();
    assert_eq!(current.version, SemVer::current());
    assert!(current.summary().contains("BurnOS"));

    let dir = temp_dir()?;
    let installed = InstalledVersion::from_parts(
        "2.1.0",
        Some(&make_build_id(20050, REV_NEW)),
        Some(TargetPlatform::MacOsArm64),
    )?;
    let old_payload = b"old-v2.0.0-binary";
    let older_manifest_bytes = sample_manifest_json(
        "2.0.0",
        20038,
        ReleaseChannel::Stable,
        old_payload,
        old_payload,
        None,
    );
    let older_manifest = ReleaseManifest::parse_json(&older_manifest_bytes)?;
    let transport = MockTransport::new().with_asset(
        "https://releases.burnos.invalid/v2/burnos-macos-arm64.bin",
        old_payload.to_vec(),
    );
    let mut updater = Updater::new(installed, dir.join("updates"));
    let err = updater
        .stage_update(&transport, &older_manifest, true)
        .unwrap_err();
    assert!(err.to_string().contains("Downgrade blocked"), "{err}");
    assert_eq!(transport.download_calls(), 0);

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn spoken_model_resolution_covers_id_label_ordinal_partial_ambiguity_and_builtin() -> Result<()> {
    let mut reg = LocalModelRegistry::new();
    reg.register(LocalModelConfig::ollama("alpha-coder", "Alpha Coder", "qwen2.5-coder:7b"))?;
    reg.register(LocalModelConfig::vllm("beta-coder", "Beta Coder", "deepseek-coder"))?;

    assert_eq!(reg.resolve_spoken("built-in"), SpokenModelMatch::BuiltIn);
    assert_eq!(reg.resolve_spoken("default model"), SpokenModelMatch::BuiltIn);
    assert!(matches!(
        reg.resolve_spoken("alpha-coder"),
        SpokenModelMatch::Exact(m) if m.id == "alpha-coder"
    ));
    assert!(matches!(
        reg.resolve_spoken("Beta Coder"),
        SpokenModelMatch::Exact(m) if m.id == "beta-coder"
    ));
    assert!(matches!(
        reg.resolve_spoken("one"),
        SpokenModelMatch::Exact(m) if m.id == "alpha-coder"
    ));
    assert!(matches!(
        reg.resolve_spoken("number 2"),
        SpokenModelMatch::Exact(m) if m.id == "beta-coder"
    ));
    assert!(matches!(
        reg.resolve_spoken("deepseek"),
        SpokenModelMatch::Exact(m) if m.id == "beta-coder"
    ));
    assert!(matches!(
        reg.resolve_spoken("coder"),
        SpokenModelMatch::Ambiguous(list) if list.len() == 2
    ));
    assert_eq!(reg.resolve_spoken("nonexistent-model"), SpokenModelMatch::NotFound);
    Ok(())
}

#[test]
fn interrupted_backed_up_plan_recovers_cleanly_via_rollback() -> Result<()> {
    let dir = temp_dir()?;
    let target_bin = dir.join("burnos");
    let v1_bytes = b"BurnOS-v1-before-crash";
    let v2_bytes = b"BurnOS-v2-staged";
    fs::write(&target_bin, v1_bytes)?;
    let local_v2 = dir.join("v2.bin");
    fs::write(&local_v2, v2_bytes)?;

    let installed = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::WindowsX64),
    )?;
    let manifest_bytes =
        sample_manifest_json("2.0.1", 20040, ReleaseChannel::Stable, v2_bytes, v2_bytes, None);
    let manifest = ReleaseManifest::parse_json(&manifest_bytes)?;

    let mut updater = Updater::new(installed, dir.join("updates"));
    let staged = updater.stage_local_artifact(&manifest, &local_v2)?;
    let mut plan = updater.prepare_swap_plan(&staged, &target_bin)?;

    // Simulate a crash right after moving target -> backup (state = BackedUp, target absent)
    fs::create_dir_all(plan.backup_path.parent().unwrap())?;
    fs::rename(&target_bin, &plan.backup_path)?;
    plan.state = SwapState::BackedUp;
    assert!(!target_bin.exists());

    let receipt = updater.rollback(&mut plan)?;
    assert_eq!(receipt.restored_version, "2.0.0");
    assert_eq!(plan.state, SwapState::RolledBack);
    assert_eq!(fs::read(&target_bin)?, v1_bytes);

    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn validate_server_base_url_restricts_plaintext_http_to_loopback() {
    for allowed in [
        "http://127.0.0.1:11434/v1",
        "http://localhost:8080/v1",
        "http://[::1]:8000/v1",
        "https://llm.example.com/v1",
        "https://10.0.0.5:8443/v1",
    ] {
        assert!(
            validate_server_base_url(allowed).is_ok(),
            "expected valid URL: {allowed}"
        );
    }
    for rejected in [
        "http://169.254.169.254/latest/meta-data",
        "http://10.0.0.5:8080/v1",
        "http://192.168.1.50:11434/v1",
        "http://example.com:8080/v1",
        "http://0.0.0.0:11434/v1",
        "http://user:pass@127.0.0.1:11434/v1",
        "ftp://127.0.0.1:11434/v1",
    ] {
        assert!(
            validate_server_base_url(rejected).is_err(),
            "expected rejection for non-loopback/unsafe URL: {rejected}"
        );
    }
}

#[test]
fn parse_add_server_handles_natural_local_and_custom_model_phrases_with_port_inference() {
    assert_eq!(
        parse_voice_command("add a local model called llama3 at http://127.0.0.1:11434/v1"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::Ollama,
                model_id: "llama3".into(),
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                role: None,
            }
        ))
    );
    assert_eq!(
        parse_voice_command("add local model called Qwen3-8B at http://127.0.0.1:8080/v1 for chat"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::LlamaCpp,
                model_id: "Qwen3-8B".into(),
                base_url: Some("http://127.0.0.1:8080/v1".into()),
                role: Some(ModelRole::Chat),
            }
        ))
    );
    assert_eq!(
        parse_voice_command("add local model mistral at http://127.0.0.1:1234/v1"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::LmStudio,
                model_id: "mistral".into(),
                base_url: Some("http://127.0.0.1:1234/v1".into()),
                role: None,
            }
        ))
    );
    assert_eq!(
        parse_voice_command("add a custom model called coder at http://127.0.0.1:8000/v1"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::Vllm,
                model_id: "coder".into(),
                base_url: Some("http://127.0.0.1:8000/v1".into()),
                role: None,
            }
        ))
    );
    assert_eq!(
        parse_voice_command("add custom model called private-llm at https://llm.example.com/v1"),
        Some(VoiceCommand::LocalModel(
            LocalModelVoiceCommand::AddServerModel {
                server: LocalServerKind::CustomOpenAi,
                model_id: "private-llm".into(),
                base_url: Some("https://llm.example.com/v1".into()),
                role: None,
            }
        ))
    );
}

#[test]
fn updater_persists_policy_and_install_staged_update_executes_atomic_swap() -> Result<()> {
    let dir = temp_dir()?;
    let updates_dir = dir.join("updates");
    let target_bin = dir.join("burnos");
    let v1_bytes = b"BurnOS-v1-original";
    let v2_bytes = b"BurnOS-v2-upgraded";
    fs::write(&target_bin, v1_bytes)?;
    let local_v2 = dir.join("v2.bin");
    fs::write(&local_v2, v2_bytes)?;

    let installed = InstalledVersion::from_parts(
        "2.0.0",
        Some(&make_build_id(20038, REV_OLD)),
        Some(TargetPlatform::MacOsArm64),
    )?;

    // Policy toggles persist to <dir>/policy.json and survive reload.
    {
        let mut updater = Updater::new(installed.clone(), updates_dir.clone());
        assert!(!updater.policy().network_opt_in);
        assert_eq!(updater.policy().channel, ReleaseChannel::Stable);
        updater.set_auto_check(true);
        updater.set_channel(ReleaseChannel::Beta);
        assert!(updates_dir.join("policy.json").is_file());
    }
    let mut reloaded = Updater::new(installed, updates_dir.clone()).with_target_path(target_bin.clone());
    assert!(reloaded.policy().network_opt_in);
    assert!(reloaded.policy().auto_check);
    assert_eq!(reloaded.policy().channel, ReleaseChannel::Beta);

    // Turning auto-check off persists cleanly.
    reloaded.set_network_opt_in(false);
    let reloaded2 = Updater::new(reloaded.installed().clone(), updates_dir.clone());
    assert!(!reloaded2.policy().network_opt_in);
    assert!(!reloaded2.policy().auto_check);
    assert_eq!(reloaded2.policy().channel, ReleaseChannel::Beta);

    // install_staged_update fails cleanly when nothing is staged.
    assert!(reloaded.install_staged_update().is_err());

    // Stage local artifact and swap via install_staged_update().
    let manifest_bytes = sample_manifest_json(
        "2.0.1",
        20040,
        ReleaseChannel::Beta,
        v2_bytes,
        v2_bytes,
        None,
    );
    let manifest = ReleaseManifest::parse_json(&manifest_bytes)?;
    reloaded.stage_local_artifact(&manifest, &local_v2)?;
    let receipt = reloaded.install_staged_update()?;
    assert_eq!(receipt.version, "2.0.1");
    assert_eq!(receipt.target_path, target_bin);
    assert_eq!(fs::read(&target_bin)?, v2_bytes);
    assert!(reloaded.staged().is_none());
    let persisted_plan = reloaded.load_plan()?.expect("swap plan persisted");
    assert_eq!(persisted_plan.state, SwapState::Swapped);

    fs::remove_dir_all(dir)?;
    Ok(())
}
