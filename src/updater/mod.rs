//! BurnOS 2.0 automatic update engine (C-12) and Hermes-style custom local
//! model configurations with instant voice undo (C-17).
//!
//! Strictly offline-first: no network request is ever performed unless
//! explicitly opted-in or requested by the user. Swaps operate strictly on
//! staged files with mandatory SHA-256 verification and reversible backups,
//! never launching the app bundle or touching OS privacy permissions.

pub mod local_models;
pub mod manifest;

#[cfg(test)]
mod tests;

pub use local_models::{
    ActiveModelChoice, ConfigFormat, DEFAULT_UNDO_CAPACITY, GenerationParams, ImportReport,
    LocalModelConfig, LocalModelRegistry, LocalServerKind, ModelParamPatch, ModelRole, ModelSource,
    SelectionChange, SpokenModelMatch, UndoReceipt, is_loopback_base_url, slugify_model_id,
    validate_server_base_url,
};
pub use manifest::{
    AssetPackageFormat, CURRENT_VERSION, InstalledVersion, MANIFEST_SCHEMA_VERSION,
    MAX_ASSET_BYTES, MAX_MANIFEST_BYTES, PreReleaseIdent, ReleaseAsset, ReleaseChannel,
    ReleaseManifest, SemVer, TargetPlatform, UpdateComparison, UpgradeReason, digests_equal,
    is_safe_filename, is_valid_sha256_hex, sha256_bytes, sha256_file, validate_https_url,
    verify_bytes_sha256, verify_file_sha256,
};

use crate::{
    Result,
    commands::polite,
    store::{atomic_write, now, sync_parent},
    tools::{normal, number},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

const PLAN_FILENAME: &str = "plan.json";
const POLICY_FILENAME: &str = "policy.json";

/// Injectable transport boundary for fetching manifests and downloading update
/// artifacts. Production builds stay strictly offline unless opted-in; tests
/// inject deterministic in-memory or fixture transports.
pub trait UpdateTransport: Send + Sync {
    /// Fetch raw JSON release manifest bytes from an HTTPS URL.
    fn fetch_manifest(&self, url: &str) -> Result<Vec<u8>>;

    /// Download the release artifact at `url` into `destination`, respecting `max_bytes`.
    /// Returns the number of bytes written.
    fn download_asset(&self, url: &str, destination: &Path, max_bytes: u64) -> Result<u64>;
}

/// Default zero-network transport that guarantees no sockets or OS network APIs are used.
#[derive(Clone, Copy, Debug, Default)]
pub struct OfflineTransport;

impl UpdateTransport for OfflineTransport {
    fn fetch_manifest(&self, _url: &str) -> Result<Vec<u8>> {
        Err("Updates are offline-only until explicitly enabled.".into())
    }

    fn download_asset(&self, _url: &str, _destination: &Path, _max_bytes: u64) -> Result<u64> {
        Err("Updates are offline-only until explicitly enabled.".into())
    }
}

/// Offline-first update policy. Both `network_opt_in` and `auto_check` default to `false`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePolicy {
    pub network_opt_in: bool,
    pub auto_check: bool,
    pub channel: ReleaseChannel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
}

impl Default for UpdatePolicy {
    fn default() -> Self {
        Self::offline_default()
    }
}

impl UpdatePolicy {
    /// Strictly offline-first default policy.
    pub const fn offline_default() -> Self {
        Self {
            network_opt_in: false,
            auto_check: false,
            channel: ReleaseChannel::Stable,
            manifest_url: None,
        }
    }

    pub fn set_manifest_url(&mut self, url: impl Into<String>) -> Result<()> {
        let candidate = url.into();
        validate_https_url(&candidate)?;
        self.manifest_url = Some(candidate);
        Ok(())
    }

    pub fn clear_manifest_url(&mut self) {
        self.manifest_url = None;
    }
}

/// Outcome of an update check request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckOutcome {
    /// Skipped without touching any transport because offline-first policy blocked background checks.
    OfflineSkipped,
    /// Manifest fetched (or supplied offline), strictly validated, and compared against the running build.
    Checked {
        manifest: Box<ReleaseManifest>,
        comparison: UpdateComparison,
    },
}

/// A verified release artifact sitting in the updater's staging area, ready for a swap plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedUpdate {
    pub version: String,
    pub build_id: String,
    pub build_number: u32,
    pub platform: TargetPlatform,
    pub staged_path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
    pub staged_at: u64,
}

/// Discrete step recorded inside a [`SwapPlan`] for inspection and auditability.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapStep {
    VerifyStagedSha256,
    EnsureBackupDirectory,
    MoveCurrentTargetToBackup,
    MoveStagedArtifactToTarget,
    VerifyInstalledTargetSha256,
    PersistSwappedPlan,
}

/// Discrete rollback step recorded inside a [`SwapPlan`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackStep {
    VerifyBackupIntegrity,
    QuarantineCurrentTarget,
    RestoreBackupToTarget,
    VerifyRestoredTargetSha256,
    PersistRolledBackPlan,
}

/// Lifecycle state of an atomic swap plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapState {
    Planned,
    BackedUp,
    Swapped,
    RolledBack,
    Failed { reason: String },
}

/// Reversible, persisted atomic swap and rollback plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwapPlan {
    pub plan_id: String,
    pub target_path: PathBuf,
    pub staged_path: PathBuf,
    pub backup_path: PathBuf,
    pub expected_sha256: String,
    pub expected_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_sha256: Option<String>,
    pub from_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_build_id: Option<String>,
    pub to_version: String,
    pub to_build_id: String,
    pub state: SwapState,
    pub steps: Vec<SwapStep>,
    pub rollback_steps: Vec<RollbackStep>,
}

/// Confirmation returned after an atomic staged swap completes and passes post-swap SHA-256 verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SwapReceipt {
    pub version: String,
    pub build_id: String,
    pub target_path: PathBuf,
    pub backup_path: PathBuf,
    pub verified_sha256: String,
    pub restart_required: bool,
}

/// Confirmation returned after rolling back to the backed-up target artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RollbackReceipt {
    pub restored_version: String,
    pub restored_build_id: Option<String>,
    pub target_path: PathBuf,
    pub verified_sha256: Option<String>,
}

/// Offline-first BurnOS automatic update coordinator.
#[derive(Clone, Debug)]
pub struct Updater {
    installed: InstalledVersion,
    staging_root: PathBuf,
    target_path: Option<PathBuf>,
    policy: UpdatePolicy,
    latest_manifest: Option<ReleaseManifest>,
    staged: Option<StagedUpdate>,
}

impl Updater {
    /// Create a new updater pinned to `installed` and `staging_root`.
    /// Loads persisted policy from `<staging_root>/policy.json` if present,
    /// otherwise uses strictly offline-first defaults.
    pub fn new(installed: InstalledVersion, staging_root: PathBuf) -> Self {
        let policy = load_policy_from_dir(&staging_root)
            .ok()
            .flatten()
            .unwrap_or_else(UpdatePolicy::offline_default);
        Self {
            installed,
            staging_root,
            target_path: None,
            policy,
            latest_manifest: None,
            staged: None,
        }
    }

    /// Create an updater bound to the currently compiled BurnOS binary identity.
    pub fn for_current_build(staging_root: PathBuf) -> Self {
        Self::new(InstalledVersion::current(), staging_root)
    }

    /// Configure an explicit binary target path for [`Self::install_staged_update`].
    pub fn with_target_path(mut self, target_path: PathBuf) -> Self {
        self.target_path = Some(target_path);
        self
    }

    /// Update the binary target path used by [`Self::install_staged_update`].
    pub fn set_target_path(&mut self, target_path: PathBuf) {
        self.target_path = Some(target_path);
    }

    pub fn installed(&self) -> &InstalledVersion {
        &self.installed
    }

    pub fn staging_root(&self) -> &Path {
        &self.staging_root
    }

    pub fn policy(&self) -> &UpdatePolicy {
        &self.policy
    }

    pub fn policy_mut(&mut self) -> &mut UpdatePolicy {
        &mut self.policy
    }

    /// Load the persisted [`UpdatePolicy`] from `<staging_root>/policy.json`, if present.
    pub fn load_policy(&self) -> Result<Option<UpdatePolicy>> {
        load_policy_from_dir(&self.staging_root)
    }

    /// Atomically persist the active [`UpdatePolicy`] to `<staging_root>/policy.json`.
    pub fn save_policy(&self) -> Result<()> {
        if let Some(url) = &self.policy.manifest_url {
            validate_https_url(url)?;
        }
        fs::create_dir_all(&self.staging_root)?;
        let policy_file = self.staging_root.join(POLICY_FILENAME);
        ensure_not_symlink(&policy_file)?;
        let bytes = serde_json::to_vec_pretty(&self.policy)
            .map_err(|err| format!("Failed to serialize update policy: {err}"))?;
        atomic_write(&policy_file, &bytes)
    }

    pub fn latest_manifest(&self) -> Option<&ReleaseManifest> {
        self.latest_manifest.as_ref()
    }

    pub fn staged(&self) -> Option<&StagedUpdate> {
        self.staged.as_ref()
    }

    /// Opt in or out of network update checks and persist the policy.
    /// Disabling also disables `auto_check`.
    pub fn set_network_opt_in(&mut self, enabled: bool) {
        self.policy.network_opt_in = enabled;
        if !enabled {
            self.policy.auto_check = false;
        }
        let _ = self.save_policy();
    }

    /// Enable or disable background automatic checks and persist the policy.
    pub fn set_auto_check(&mut self, enabled: bool) {
        if enabled {
            self.policy.network_opt_in = true;
            self.policy.auto_check = true;
        } else {
            self.policy.auto_check = false;
        }
        let _ = self.save_policy();
    }

    pub fn set_channel(&mut self, channel: ReleaseChannel) {
        self.policy.channel = channel;
        let _ = self.save_policy();
    }

    /// Background check entry point. Strictly a no-op returning [`CheckOutcome::OfflineSkipped`]
    /// without invoking `transport` unless both `network_opt_in` and `auto_check` are enabled.
    pub fn check_background(&mut self, transport: &dyn UpdateTransport) -> Result<CheckOutcome> {
        if !self.policy.network_opt_in || !self.policy.auto_check {
            return Ok(CheckOutcome::OfflineSkipped);
        }
        self.fetch_and_compare(transport)
    }

    /// Policy-gated update check. Returns [`CheckOutcome::OfflineSkipped`] without
    /// invoking `transport` when `network_opt_in` is false.
    pub fn check_now(&mut self, transport: &dyn UpdateTransport) -> Result<CheckOutcome> {
        if !self.policy.network_opt_in {
            return Ok(CheckOutcome::OfflineSkipped);
        }
        self.fetch_and_compare(transport)
    }

    /// Explicit user-requested one-shot update check (e.g. spoken "check for updates").
    /// Does not persistently enable `network_opt_in` or `auto_check`.
    pub fn check_explicit(&mut self, transport: &dyn UpdateTransport) -> Result<CheckOutcome> {
        self.fetch_and_compare(transport)
    }

    /// Pure offline/air-gapped verification of raw manifest bytes with zero network I/O.
    pub fn check_manifest_bytes(&mut self, raw: &[u8]) -> Result<CheckOutcome> {
        let manifest = ReleaseManifest::parse_json(raw)?;
        let comparison = manifest.compare_against(&self.installed, self.policy.channel)?;
        self.latest_manifest = Some(manifest.clone());
        Ok(CheckOutcome::Checked {
            manifest: Box::new(manifest),
            comparison,
        })
    }

    fn fetch_and_compare(&mut self, transport: &dyn UpdateTransport) -> Result<CheckOutcome> {
        let url = self
            .policy
            .manifest_url
            .as_deref()
            .ok_or("No update manifest URL is configured.")?;
        validate_https_url(url)?;
        let raw = transport.fetch_manifest(url)?;
        self.check_manifest_bytes(&raw)
    }

    /// Download and stage a verified release asset through `transport`.
    /// Requires explicit user consent, valid upgrade eligibility, and mandatory SHA-256 match.
    pub fn stage_update(
        &mut self,
        transport: &dyn UpdateTransport,
        manifest: &ReleaseManifest,
        explicit_user_consent: bool,
    ) -> Result<StagedUpdate> {
        if !explicit_user_consent {
            return Err("Downloading and staging an update requires explicit user consent.".into());
        }
        let (platform, asset) = self.eligible_asset(manifest)?;
        let build_number = manifest.build_number()?;
        let rev_short = &manifest.revision()?[..8];
        let stage_dir = self
            .staging_root
            .join("staging")
            .join(format!("{build_number}-{rev_short}"));
        fs::create_dir_all(&stage_dir)?;
        let final_path = stage_dir.join(&asset.filename);
        let partial_path = stage_dir.join(format!("{}.partial", asset.filename));
        ensure_not_symlink(&final_path)?;
        ensure_not_symlink(&partial_path)?;
        if partial_path.exists() {
            fs::remove_file(&partial_path)?;
        }

        let download_result = transport.download_asset(&asset.url, &partial_path, asset.size_bytes);
        let written = match download_result {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = fs::remove_file(&partial_path);
                return Err(err);
            }
        };
        if written != asset.size_bytes {
            let _ = fs::remove_file(&partial_path);
            return Err(format!(
                "Downloaded byte count ({written}) does not match manifest size ({}).",
                asset.size_bytes
            )
            .into());
        }
        if let Err(err) = verify_file_sha256(&partial_path, &asset.sha256, Some(asset.size_bytes)) {
            let _ = fs::remove_file(&partial_path);
            return Err(err);
        }
        fs::rename(&partial_path, &final_path)?;
        sync_parent(&final_path)?;

        let staged = StagedUpdate {
            version: manifest.version.clone(),
            build_id: manifest.build_id.clone(),
            build_number,
            platform,
            staged_path: final_path,
            sha256: asset.sha256.clone(),
            size_bytes: asset.size_bytes,
            staged_at: now(),
        };
        self.staged = Some(staged.clone());
        Ok(staged)
    }

    /// Air-gapped staging from an already-local artifact file with mandatory SHA-256 verification.
    pub fn stage_local_artifact(
        &mut self,
        manifest: &ReleaseManifest,
        artifact_path: &Path,
    ) -> Result<StagedUpdate> {
        let (platform, asset) = self.eligible_asset(manifest)?;
        verify_file_sha256(artifact_path, &asset.sha256, Some(asset.size_bytes))?;
        let build_number = manifest.build_number()?;
        let rev_short = &manifest.revision()?[..8];
        let stage_dir = self
            .staging_root
            .join("staging")
            .join(format!("{build_number}-{rev_short}"));
        fs::create_dir_all(&stage_dir)?;
        let final_path = stage_dir.join(&asset.filename);
        let partial_path = stage_dir.join(format!("{}.partial", asset.filename));
        ensure_not_symlink(&final_path)?;
        ensure_not_symlink(&partial_path)?;
        if partial_path.exists() {
            fs::remove_file(&partial_path)?;
        }
        if let Err(err) = copy_and_sync(artifact_path, &partial_path) {
            let _ = fs::remove_file(&partial_path);
            return Err(err);
        }
        if let Err(err) = verify_file_sha256(&partial_path, &asset.sha256, Some(asset.size_bytes)) {
            let _ = fs::remove_file(&partial_path);
            return Err(err);
        }
        fs::rename(&partial_path, &final_path)?;
        sync_parent(&final_path)?;

        let staged = StagedUpdate {
            version: manifest.version.clone(),
            build_id: manifest.build_id.clone(),
            build_number,
            platform,
            staged_path: final_path,
            sha256: asset.sha256.clone(),
            size_bytes: asset.size_bytes,
            staged_at: now(),
        };
        self.staged = Some(staged.clone());
        Ok(staged)
    }

    /// Build and atomically persist an inspectable swap + rollback plan before touching `target_path`.
    pub fn prepare_swap_plan(
        &self,
        staged: &StagedUpdate,
        target_path: &Path,
    ) -> Result<SwapPlan> {
        validate_swap_target_path(target_path)?;
        verify_file_sha256(&staged.staged_path, &staged.sha256, Some(staged.size_bytes))?;
        ensure_not_symlink(target_path)?;

        let backup_sha256 = if target_path.exists() {
            let meta = fs::symlink_metadata(target_path)?;
            if !meta.is_file() {
                return Err("Swap target path must be a regular file.".into());
            }
            Some(sha256_file(target_path)?)
        } else {
            None
        };

        let target_name = target_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|name| is_safe_filename(name))
            .ok_or("Swap target filename is invalid.")?;
        let plan_id = format!(
            "plan-{}-{}-{}",
            staged.build_number,
            &staged.sha256[..8],
            now()
        );
        let backup_dir = self.staging_root.join("backup").join(&plan_id);
        let backup_path = backup_dir.join(target_name);

        let plan = SwapPlan {
            plan_id,
            target_path: target_path.to_path_buf(),
            staged_path: staged.staged_path.clone(),
            backup_path,
            expected_sha256: staged.sha256.clone(),
            expected_size: staged.size_bytes,
            backup_sha256,
            from_version: self.installed.version.to_string(),
            from_build_id: self.installed.build_id.clone(),
            to_version: staged.version.clone(),
            to_build_id: staged.build_id.clone(),
            state: SwapState::Planned,
            steps: vec![
                SwapStep::VerifyStagedSha256,
                SwapStep::EnsureBackupDirectory,
                SwapStep::MoveCurrentTargetToBackup,
                SwapStep::MoveStagedArtifactToTarget,
                SwapStep::VerifyInstalledTargetSha256,
                SwapStep::PersistSwappedPlan,
            ],
            rollback_steps: vec![
                RollbackStep::VerifyBackupIntegrity,
                RollbackStep::QuarantineCurrentTarget,
                RollbackStep::RestoreBackupToTarget,
                RollbackStep::VerifyRestoredTargetSha256,
                RollbackStep::PersistRolledBackPlan,
            ],
        };
        self.persist_plan(&plan)?;
        Ok(plan)
    }

    /// Execute a prepared [`SwapPlan`] with pre-swap SHA-256 verification, atomic target replacement,
    /// post-swap SHA-256 verification, and automatic rollback if replacement fails mid-flight.
    ///
    /// Never launches the swapped binary or app bundle and never touches OS privacy permissions.
    pub fn apply_swap(&mut self, plan: &mut SwapPlan) -> Result<SwapReceipt> {
        if plan.state != SwapState::Planned {
            return Err(format!(
                "Swap plan '{}' is not in Planned state (current: {:?}).",
                plan.plan_id, plan.state
            )
            .into());
        }
        validate_swap_target_path(&plan.target_path)?;
        ensure_not_symlink(&plan.staged_path)?;
        ensure_not_symlink(&plan.target_path)?;
        ensure_not_symlink(&plan.backup_path)?;

        // Re-verify staged artifact right before mutating target_path.
        verify_file_sha256(
            &plan.staged_path,
            &plan.expected_sha256,
            Some(plan.expected_size),
        )?;

        if let Some(backup_parent) = plan.backup_path.parent() {
            fs::create_dir_all(backup_parent)?;
        }
        if plan.backup_path.exists() {
            return Err("Backup path already exists; refusing to overwrite prior backup.".into());
        }

        let target_parent = plan
            .target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or("Swap target must reside inside a directory.")?;
        fs::create_dir_all(target_parent)?;

        // Stage backup of existing target file if present.
        let had_existing_target = plan.target_path.exists();
        if had_existing_target {
            if let Some(expected_backup_hash) = &plan.backup_sha256 {
                verify_file_sha256(&plan.target_path, expected_backup_hash, None)?;
            }
            move_atomically(&plan.target_path, &plan.backup_path)?;
            plan.state = SwapState::BackedUp;
            self.persist_plan(plan)?;
        }

        // Atomically move verified staged payload into target_path.
        let install_result = (|| -> Result<()> {
            move_atomically(&plan.staged_path, &plan.target_path)?;
            verify_file_sha256(
                &plan.target_path,
                &plan.expected_sha256,
                Some(plan.expected_size),
            )?;
            Ok(())
        })();

        if let Err(err) = install_result {
            if had_existing_target && plan.backup_path.exists() {
                let restore_attempt = self.restore_backup_inner(plan);
                match restore_attempt {
                    Ok(()) => {
                        plan.state = SwapState::RolledBack;
                        let _ = self.persist_plan(plan);
                        return Err(format!(
                            "Swap failed ({err}); automatically rolled back to previous version."
                        )
                        .into());
                    }
                    Err(restore_err) => {
                        plan.state = SwapState::Failed {
                            reason: format!("swap: {err}; rollback: {restore_err}"),
                        };
                        let _ = self.persist_plan(plan);
                        return Err(format!(
                            "Swap failed ({err}) and automatic rollback failed ({restore_err})."
                        )
                        .into());
                    }
                }
            }
            plan.state = SwapState::Failed {
                reason: err.to_string(),
            };
            let _ = self.persist_plan(plan);
            return Err(err);
        }

        plan.state = SwapState::Swapped;
        self.persist_plan(plan)?;
        Ok(SwapReceipt {
            version: plan.to_version.clone(),
            build_id: plan.to_build_id.clone(),
            target_path: plan.target_path.clone(),
            backup_path: plan.backup_path.clone(),
            verified_sha256: plan.expected_sha256.clone(),
            restart_required: true,
        })
    }

    /// Prepare and execute an atomic swap for the currently staged update into
    /// `target_path`, clearing the staged handle once swapped.
    pub fn install_staged_update_at(&mut self, target_path: &Path) -> Result<SwapReceipt> {
        let staged = self
            .staged
            .clone()
            .ok_or("No update is staged yet. Check for or stage an update first.")?;
        let mut plan = self.prepare_swap_plan(&staged, target_path)?;
        let receipt = self.apply_swap(&mut plan)?;
        self.staged = None;
        Ok(receipt)
    }

    /// Prepare and execute an atomic swap for the currently staged update into
    /// the configured target path (or the running executable path if none was
    /// explicitly set via [`Self::with_target_path`]).
    pub fn install_staged_update(&mut self) -> Result<SwapReceipt> {
        if self.staged.is_none() {
            return Err("No update is staged yet. Check for or stage an update first.".into());
        }
        let target_path = match &self.target_path {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .map_err(|err| format!("Unable to locate current BurnOS executable: {err}"))?,
        };
        self.install_staged_update_at(&target_path)
    }

    /// Explicitly roll back a swapped (or interrupted BackedUp) plan to the verified backup file.
    pub fn rollback(&mut self, plan: &mut SwapPlan) -> Result<RollbackReceipt> {
        if !matches!(plan.state, SwapState::Swapped | SwapState::BackedUp) {
            return Err(format!(
                "Swap plan '{}' cannot be rolled back from state {:?}.",
                plan.plan_id, plan.state
            )
            .into());
        }
        self.restore_backup_inner(plan)?;
        plan.state = SwapState::RolledBack;
        self.persist_plan(plan)?;
        Ok(RollbackReceipt {
            restored_version: plan.from_version.clone(),
            restored_build_id: plan.from_build_id.clone(),
            target_path: plan.target_path.clone(),
            verified_sha256: plan.backup_sha256.clone(),
        })
    }

    /// Load the last persisted swap plan from `<staging_root>/plan.json`, if any.
    pub fn load_plan(&self) -> Result<Option<SwapPlan>> {
        let plan_file = self.staging_root.join(PLAN_FILENAME);
        if !plan_file.exists() {
            return Ok(None);
        }
        let meta = fs::symlink_metadata(&plan_file)?;
        if meta.is_symlink() || !meta.is_file() {
            return Err("Persisted swap plan must be a regular non-symlink file.".into());
        }
        let raw = fs::read(&plan_file)?;
        let plan: SwapPlan = serde_json::from_slice(&raw)
            .map_err(|err| format!("Invalid persisted swap plan JSON: {err}"))?;
        Ok(Some(plan))
    }

    fn restore_backup_inner(&self, plan: &SwapPlan) -> Result<()> {
        ensure_not_symlink(&plan.backup_path)?;
        ensure_not_symlink(&plan.target_path)?;
        if !plan.backup_path.exists() {
            return Err("Cannot roll back: backup file does not exist.".into());
        }
        if let Some(expected_backup_hash) = &plan.backup_sha256 {
            verify_file_sha256(&plan.backup_path, expected_backup_hash, None)?;
        }
        let quarantine = plan
            .target_path
            .with_extension(format!("rollback-old-{}", std::process::id()));
        ensure_not_symlink(&quarantine)?;
        if quarantine.exists() {
            let _ = fs::remove_file(&quarantine);
        }
        let moved_current = if plan.target_path.exists() {
            move_atomically(&plan.target_path, &quarantine)?;
            true
        } else {
            false
        };
        if let Err(err) = move_atomically(&plan.backup_path, &plan.target_path) {
            if moved_current && quarantine.exists() {
                let _ = move_atomically(&quarantine, &plan.target_path);
            }
            return Err(err);
        }
        if let Some(expected_backup_hash) = &plan.backup_sha256 {
            verify_file_sha256(&plan.target_path, expected_backup_hash, None)?;
        }
        if moved_current && quarantine.exists() {
            let _ = fs::remove_file(&quarantine);
        }
        Ok(())
    }

    fn persist_plan(&self, plan: &SwapPlan) -> Result<()> {
        fs::create_dir_all(&self.staging_root)?;
        let plan_file = self.staging_root.join(PLAN_FILENAME);
        ensure_not_symlink(&plan_file)?;
        let bytes = serde_json::to_vec_pretty(plan)
            .map_err(|err| format!("Failed to serialize swap plan: {err}"))?;
        atomic_write(&plan_file, &bytes)
    }

    fn eligible_asset<'a>(
        &self,
        manifest: &'a ReleaseManifest,
    ) -> Result<(TargetPlatform, &'a ReleaseAsset)> {
        let comparison = manifest.compare_against(&self.installed, self.policy.channel)?;
        match comparison {
            UpdateComparison::UpdateAvailable { platform, .. } => {
                let asset = manifest
                    .asset_for(platform)
                    .ok_or("No matching platform asset found in release manifest.")?;
                Ok((platform, asset))
            }
            UpdateComparison::UpToDate { version, .. } => {
                Err(format!("BurnOS {version} is already up to date.").into())
            }
            UpdateComparison::DowngradeBlocked {
                current_version,
                target_version,
                ..
            } => Err(format!(
                "Downgrade blocked ({current_version} -> {target_version})."
            )
            .into()),
            UpdateComparison::BuildTooOld {
                current_build,
                min_supported_build,
            } => Err(format!(
                "Build {current_build} is older than minimum supported upgrade build {min_supported_build}."
            )
            .into()),
            UpdateComparison::ChannelMismatch {
                subscribed,
                manifest: manifest_ch,
            } => Err(format!(
                "Release channel mismatch (subscribed to {subscribed}, manifest is {manifest_ch})."
            )
            .into()),
            UpdateComparison::NoAssetForPlatform { platform } => {
                Err(format!("No release asset published for {platform}.").into())
            }
            UpdateComparison::UnsupportedPlatform => {
                Err("Current platform is not a supported BurnOS release target.".into())
            }
        }
    }
}

fn load_policy_from_dir(staging_root: &Path) -> Result<Option<UpdatePolicy>> {
    let policy_file = staging_root.join(POLICY_FILENAME);
    if !policy_file.exists() {
        return Ok(None);
    }
    let meta = fs::symlink_metadata(&policy_file)?;
    if meta.is_symlink() || !meta.is_file() {
        return Err("Persisted update policy must be a regular non-symlink file.".into());
    }
    let raw = fs::read(&policy_file)?;
    let policy: UpdatePolicy = serde_json::from_slice(&raw)
        .map_err(|err| format!("Invalid persisted update policy JSON: {err}"))?;
    if let Some(url) = &policy.manifest_url {
        validate_https_url(url)?;
    }
    Ok(Some(policy))
}

fn ensure_not_symlink(target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_symlink() => Err("Refusing to operate on a symbolic link.".into()),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn validate_swap_target_path(target_path: &Path) -> Result<()> {
    if target_path.as_os_str().is_empty() {
        return Err("Swap target path must not be empty.".into());
    }
    if target_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Swap target path must not contain '..' traversal.".into());
    }
    if target_path.file_name().is_none() {
        return Err("Swap target path must name a file, not a root directory.".into());
    }
    Ok(())
}

fn copy_and_sync(src: &Path, dst: &Path) -> Result<()> {
    let mut reader = File::open(src)?;
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut writer = open.open(dst)?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
    }
    writer.sync_all()?;
    Ok(())
}

fn move_atomically(src: &Path, dst: &Path) -> Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => {
            sync_parent(dst)?;
            Ok(())
        }
        Err(_) => {
            // Cross-device fallback: write temp sibling in destination directory, fsync, rename, unlink source.
            let sibling = dst.with_extension(format!("swap-tmp-{}", std::process::id()));
            ensure_not_symlink(&sibling)?;
            if sibling.exists() {
                let _ = fs::remove_file(&sibling);
            }
            if let Err(err) = copy_and_sync(src, &sibling) {
                let _ = fs::remove_file(&sibling);
                return Err(err);
            }
            if let Err(err) = fs::rename(&sibling, dst) {
                let _ = fs::remove_file(&sibling);
                return Err(err.into());
            }
            sync_parent(dst)?;
            fs::remove_file(src)?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Natural Voice Command Parser & Executor for Updates and Custom Local Models
// ---------------------------------------------------------------------------

/// Voice command covering both automatic updates (C-12) and custom local model configs + undo (C-17).
#[derive(Clone, Debug, PartialEq)]
pub enum VoiceCommand {
    Update(UpdateVoiceCommand),
    LocalModel(LocalModelVoiceCommand),
}

/// Spoken commands for the BurnOS automatic updater.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateVoiceCommand {
    CheckForUpdates,
    ShowVersion,
    InstallUpdate,
    RollbackUpdate,
    SetAutoUpdate { enabled: bool },
    SetChannel { channel: ReleaseChannel },
}

/// Spoken commands for Hermes-style custom local model configurations and instant voice undo.
#[derive(Clone, Debug, PartialEq)]
pub enum LocalModelVoiceCommand {
    ListModels,
    ModelStatus,
    AddGgufModel {
        gguf_path: String,
        label: Option<String>,
        role: Option<ModelRole>,
    },
    AddServerModel {
        server: LocalServerKind,
        model_id: String,
        base_url: Option<String>,
        role: Option<ModelRole>,
    },
    SelectModel {
        role: ModelRole,
        query: String,
    },
    UseBuiltIn {
        role: ModelRole,
    },
    RemoveModel {
        query: String,
    },
    SetTemperature {
        value: f32,
        target: Option<String>,
    },
    SetTopP {
        value: f32,
        target: Option<String>,
    },
    SetContextLength {
        tokens: u32,
        target: Option<String>,
    },
    SetSystemPrompt {
        prompt: String,
        target: Option<String>,
    },
    ClearSystemPrompt {
        target: Option<String>,
    },
    ExportConfig {
        format: ConfigFormat,
    },
    Undo,
    Redo,
}

/// Parse a natural spoken utterance into an updater or custom local model command.
///
/// Rejects negations (`"do not ..."`, `"don't ..."`) and reported mentions (`"she said ..."`)
/// so ordinary conversation never triggers unintended updates or model changes.
pub fn parse_voice_command(input: &str) -> Option<VoiceCommand> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = normal(trimmed);
    if normalized.is_empty() || is_negated_or_reported(&normalized) {
        return None;
    }
    let clean = polite(&normalized).trim();
    if clean.is_empty() {
        return None;
    }

    if let Some(cmd) = parse_update_command(clean) {
        return Some(VoiceCommand::Update(cmd));
    }
    if let Some(cmd) = parse_local_model_command(clean, trimmed) {
        return Some(VoiceCommand::LocalModel(cmd));
    }
    None
}

fn is_negated_or_reported(norm: &str) -> bool {
    [
        "do not ",
        "dont ",
        "never ",
        "stop ",
        "she said ",
        "he said ",
        "they said ",
        "someone said ",
        "should i ",
        "would you recommend ",
        "what happens if ",
        "how do i ",
        "how to ",
    ]
    .iter()
    .any(|prefix| norm.starts_with(prefix))
}

fn parse_update_command(clean: &str) -> Option<UpdateVoiceCommand> {
    match clean {
        "check for updates"
        | "check for update"
        | "check updates"
        | "check update"
        | "check for a new version"
        | "check for new version"
        | "check if there is an update"
        | "check if theres an update"
        | "is there an update"
        | "is there a new update"
        | "is there a new version"
        | "are there any updates"
        | "any updates available"
        | "look for updates" => return Some(UpdateVoiceCommand::CheckForUpdates),

        "show version"
        | "what version is this"
        | "what version is installed"
        | "what version of burnos is this"
        | "what version am i running"
        | "what build is this"
        | "what build am i running"
        | "update status"
        | "show update status" => return Some(UpdateVoiceCommand::ShowVersion),

        "install update"
        | "install the update"
        | "apply update"
        | "apply the update"
        | "update burnos"
        | "upgrade burnos"
        | "download update"
        | "download the update"
        | "stage update"
        | "stage the update" => return Some(UpdateVoiceCommand::InstallUpdate),

        "rollback update"
        | "rollback the update"
        | "roll back update"
        | "roll back the update"
        | "revert update"
        | "revert the update"
        | "undo update"
        | "undo the update"
        | "restore previous version"
        | "restore the previous version"
        | "go back to previous version"
        | "go back to the previous version" => return Some(UpdateVoiceCommand::RollbackUpdate),

        "enable automatic updates"
        | "enable auto updates"
        | "enable auto update"
        | "turn on automatic updates"
        | "turn on auto updates"
        | "turn automatic updates on"
        | "turn auto updates on"
        | "opt in to updates"
        | "opt into updates" => return Some(UpdateVoiceCommand::SetAutoUpdate { enabled: true }),

        "disable automatic updates"
        | "disable auto updates"
        | "disable auto update"
        | "turn off automatic updates"
        | "turn off auto updates"
        | "turn automatic updates off"
        | "turn auto updates off"
        | "opt out of updates"
        | "stay offline for updates"
        | "keep updates offline" => {
            return Some(UpdateVoiceCommand::SetAutoUpdate { enabled: false });
        }
        _ => {}
    }

    // Channel switching: "switch to beta updates", "use stable update channel", "set update channel to alpha"
    if let Some(rest) = clean
        .strip_prefix("set update channel to ")
        .or_else(|| clean.strip_prefix("set the update channel to "))
        .or_else(|| clean.strip_prefix("switch update channel to "))
        .or_else(|| clean.strip_prefix("switch to "))
        .or_else(|| clean.strip_prefix("use "))
    {
        let trimmed_channel = rest
            .strip_prefix("the ")
            .unwrap_or(rest)
            .strip_suffix(" update channel")
            .or_else(|| rest.strip_prefix("the ").unwrap_or(rest).strip_suffix(" updates"))
            .or_else(|| rest.strip_prefix("the ").unwrap_or(rest).strip_suffix(" channel"));
        if let Some(ch_str) = trimmed_channel.or_else(|| {
            clean
                .contains("update channel")
                .then_some(rest.strip_prefix("the ").unwrap_or(rest))
        }) && let Some(channel) = ReleaseChannel::parse(ch_str)
        {
            return Some(UpdateVoiceCommand::SetChannel { channel });
        }
    }

    None
}

fn parse_local_model_command(clean: &str, raw_original: &str) -> Option<LocalModelVoiceCommand> {
    // 1. Instant voice undo / redo
    if matches!(
        clean,
        "undo"
            | "undo that"
            | "undo last change"
            | "undo model"
            | "undo model change"
            | "undo the model change"
            | "undo last model change"
            | "undo local model"
            | "undo local model change"
            | "revert model"
            | "revert model change"
            | "revert the model change"
            | "go back to previous model"
            | "go back to the previous model"
            | "switch back to previous model"
            | "switch back to the previous model"
            | "switch back"
    ) {
        return Some(LocalModelVoiceCommand::Undo);
    }
    if matches!(
        clean,
        "redo"
            | "redo that"
            | "redo model"
            | "redo model change"
            | "redo the model change"
            | "redo local model"
    ) {
        return Some(LocalModelVoiceCommand::Redo);
    }

    // 2. Listing & status
    if matches!(
        clean,
        "list custom models"
            | "show custom models"
            | "list my custom models"
            | "show my custom models"
            | "list local model configs"
            | "show local model configs"
            | "list custom local models"
            | "show custom local models"
            | "what custom models do i have"
    ) {
        return Some(LocalModelVoiceCommand::ListModels);
    }
    if matches!(
        clean,
        "custom model status"
            | "local model status"
            | "local model config status"
            | "which custom model is active"
            | "what custom model am i using"
            | "which custom models am i using"
    ) {
        return Some(LocalModelVoiceCommand::ModelStatus);
    }

    // 3. Export TOML / JSON
    if matches!(
        clean,
        "export models to toml"
            | "export local models to toml"
            | "export custom models to toml"
            | "export models as toml"
            | "export custom models as toml"
            | "export local models as toml"
            | "export custom models"
            | "export local model config"
            | "export local models"
    ) {
        return Some(LocalModelVoiceCommand::ExportConfig {
            format: ConfigFormat::Toml,
        });
    }
    if matches!(
        clean,
        "export models to json"
            | "export local models to json"
            | "export custom models to json"
            | "export models as json"
            | "export custom models as json"
            | "export local models as json"
    ) {
        return Some(LocalModelVoiceCommand::ExportConfig {
            format: ConfigFormat::Json,
        });
    }

    // 4. Reset to built-in model (Chat / Agent / Both)
    if let Some(role) = parse_builtin_reset(clean) {
        return Some(LocalModelVoiceCommand::UseBuiltIn { role });
    }

    // 5. Add GGUF model (preserves original case for file paths)
    if let Some(cmd) = parse_add_gguf(clean, raw_original) {
        return Some(cmd);
    }

    // 6. Add OpenAI-compatible local server model (Ollama, llama.cpp, LM Studio, vLLM, custom)
    if let Some(cmd) = parse_add_server(clean, raw_original) {
        return Some(cmd);
    }

    // 7. Remove custom model
    for prefix in [
        "remove custom model ",
        "delete custom model ",
        "forget custom model ",
        "remove local model ",
        "delete local model ",
    ] {
        if let Some(tail) = clean.strip_prefix(prefix) {
            let query = tail.trim();
            if !query.is_empty() {
                return Some(LocalModelVoiceCommand::RemoveModel {
                    query: query.to_owned(),
                });
            }
        }
    }

    // 8. Parameter tweaks: temperature, top-p, context length, system prompt
    if let Some(cmd) = parse_param_command(clean, raw_original) {
        return Some(cmd);
    }

    // 9. Select active model for Chat / Agent / Both
    if let Some(cmd) = parse_select_model(clean) {
        return Some(cmd);
    }

    None
}

fn parse_builtin_reset(clean: &str) -> Option<ModelRole> {
    match clean {
        "use built in model"
        | "use the built in model"
        | "use built-in model"
        | "use the built-in model"
        | "use builtin model"
        | "reset models"
        | "reset custom models"
        | "reset local models"
        | "reset models to default"
        | "reset custom models to default" => Some(ModelRole::Both),

        "use built in model for chat"
        | "use the built in model for chat"
        | "use built-in model for chat"
        | "use builtin model for chat"
        | "reset chat model"
        | "reset chat model to default"
        | "reset chat model to built in"
        | "reset chat model to built-in" => Some(ModelRole::Chat),

        "use built in model for agent"
        | "use built in model for agents"
        | "use the built in model for agents"
        | "use built-in model for agents"
        | "use builtin model for agents"
        | "reset agent model"
        | "reset agent model to default"
        | "reset agent model to built in"
        | "reset agent model to built-in" => Some(ModelRole::Agent),

        _ => None,
    }
}

fn strip_trailing_role(text: &str) -> (&str, Option<ModelRole>) {
    for (suffix, role) in [
        (" for chat and agents", ModelRole::Both),
        (" for both", ModelRole::Both),
        (" for conversation", ModelRole::Chat),
        (" for chat", ModelRole::Chat),
        (" for agents", ModelRole::Agent),
        (" for agent", ModelRole::Agent),
        (" for work", ModelRole::Agent),
    ] {
        if let Some(head) = text.strip_suffix(suffix) {
            return (head.trim(), Some(role));
        }
    }
    (text.trim(), None)
}

fn strip_trailing_role_ci(raw: &str) -> (&str, Option<ModelRole>) {
    let lower = raw.to_ascii_lowercase();
    for (suffix, role) in [
        (" for chat and agents", ModelRole::Both),
        (" for both", ModelRole::Both),
        (" for conversation", ModelRole::Chat),
        (" for chat", ModelRole::Chat),
        (" for agents", ModelRole::Agent),
        (" for agent", ModelRole::Agent),
        (" for work", ModelRole::Agent),
    ] {
        if lower.ends_with(suffix) {
            let cut = raw.len() - suffix.len();
            return (raw[..cut].trim(), Some(role));
        }
    }
    (raw.trim(), None)
}

fn extract_raw_after_prefix<'a>(raw_original: &'a str, marker: &str) -> Option<&'a str> {
    let trimmed = raw_original
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim();
    let lower = trimmed.to_ascii_lowercase();
    let idx = lower.find(marker)?;
    let mut tail = trimmed[idx + marker.len()..].trim();
    let lower_tail = tail.to_ascii_lowercase();
    for polite_end in [" please", " now"] {
        if lower_tail.ends_with(polite_end) {
            tail = tail[..tail.len() - polite_end.len()].trim();
            break;
        }
    }
    Some(tail)
}

fn parse_add_gguf(clean: &str, raw_original: &str) -> Option<LocalModelVoiceCommand> {
    let markers = [
        "add gguf model ",
        "add local gguf model ",
        "add local gguf ",
        "add gguf ",
        "register gguf model ",
        "register gguf ",
        "load gguf model ",
        "load local gguf ",
    ];
    let marker = markers.iter().copied().find(|m| clean.starts_with(m))?;
    let raw_tail = extract_raw_after_prefix(raw_original, marker)
        .unwrap_or_else(|| clean.strip_prefix(marker).unwrap_or(""));
    let (without_role, role) = strip_trailing_role_ci(raw_tail);
    let lower_tail = without_role.to_ascii_lowercase();
    let (gguf_path, label) = if let Some(idx) = lower_tail.rfind(" as ") {
        let p = without_role[..idx].trim();
        let lbl = without_role[idx + 4..].trim();
        (p, (!lbl.is_empty()).then(|| lbl.to_owned()))
    } else {
        (without_role.trim(), None)
    };
    if gguf_path.is_empty() {
        return None;
    }
    Some(LocalModelVoiceCommand::AddGgufModel {
        gguf_path: gguf_path.to_owned(),
        label,
        role,
    })
}

fn infer_server_kind_from_url(base_url: Option<&str>, fallback: LocalServerKind) -> LocalServerKind {
    if fallback != LocalServerKind::CustomOpenAi {
        return fallback;
    }
    let Some(url) = base_url else {
        return fallback;
    };
    let Ok(uri) = iri_string::types::UriAbsoluteStr::new(url) else {
        return fallback;
    };
    let Some(authority) = uri.authority_str() else {
        return fallback;
    };
    let port_str = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once("]:").map(|(_, p)| p)
    } else {
        authority.rsplit_once(':').map(|(_, p)| p)
    };
    match port_str {
        Some("11434") => LocalServerKind::Ollama,
        Some("8080") => LocalServerKind::LlamaCpp,
        Some("1234") => LocalServerKind::LmStudio,
        Some("8000") => LocalServerKind::Vllm,
        _ => fallback,
    }
}

fn parse_add_server(clean: &str, raw_original: &str) -> Option<LocalModelVoiceCommand> {
    let verbs = ["add ", "register ", "connect ", "configure ", "set up "];
    let verb = verbs.iter().copied().find(|v| clean.starts_with(v))?;
    let after_verb = clean.strip_prefix(verb)?;

    let server_prefixes = [
        ("an ollama model called ", LocalServerKind::Ollama),
        ("ollama model called ", LocalServerKind::Ollama),
        ("an ollama model ", LocalServerKind::Ollama),
        ("ollama model ", LocalServerKind::Ollama),
        ("ollama ", LocalServerKind::Ollama),
        ("a llama.cpp model called ", LocalServerKind::LlamaCpp),
        ("llama.cpp model called ", LocalServerKind::LlamaCpp),
        ("llama.cpp model ", LocalServerKind::LlamaCpp),
        ("a llama cpp model called ", LocalServerKind::LlamaCpp),
        ("llama cpp model called ", LocalServerKind::LlamaCpp),
        ("llama cpp model ", LocalServerKind::LlamaCpp),
        ("llamacpp model called ", LocalServerKind::LlamaCpp),
        ("llamacpp model ", LocalServerKind::LlamaCpp),
        ("llama-cpp model called ", LocalServerKind::LlamaCpp),
        ("llama-cpp model ", LocalServerKind::LlamaCpp),
        ("an lm studio model called ", LocalServerKind::LmStudio),
        ("lm studio model called ", LocalServerKind::LmStudio),
        ("lm studio model ", LocalServerKind::LmStudio),
        ("lmstudio model called ", LocalServerKind::LmStudio),
        ("lmstudio model ", LocalServerKind::LmStudio),
        ("lm-studio model called ", LocalServerKind::LmStudio),
        ("lm-studio model ", LocalServerKind::LmStudio),
        ("a vllm model called ", LocalServerKind::Vllm),
        ("vllm model called ", LocalServerKind::Vllm),
        ("vllm model ", LocalServerKind::Vllm),
        ("v l l m model called ", LocalServerKind::Vllm),
        ("v l l m model ", LocalServerKind::Vllm),
        ("a custom server model called ", LocalServerKind::CustomOpenAi),
        ("custom server model called ", LocalServerKind::CustomOpenAi),
        ("custom server model ", LocalServerKind::CustomOpenAi),
        ("a local server model called ", LocalServerKind::CustomOpenAi),
        ("local server model called ", LocalServerKind::CustomOpenAi),
        ("local server model ", LocalServerKind::CustomOpenAi),
        (
            "an openai compatible model called ",
            LocalServerKind::CustomOpenAi,
        ),
        (
            "openai compatible model called ",
            LocalServerKind::CustomOpenAi,
        ),
        ("openai compatible model ", LocalServerKind::CustomOpenAi),
        ("a local model called ", LocalServerKind::CustomOpenAi),
        ("local model called ", LocalServerKind::CustomOpenAi),
        ("a local model ", LocalServerKind::CustomOpenAi),
        ("local model ", LocalServerKind::CustomOpenAi),
        ("a custom model called ", LocalServerKind::CustomOpenAi),
        ("custom model called ", LocalServerKind::CustomOpenAi),
        ("a custom model ", LocalServerKind::CustomOpenAi),
        ("custom model ", LocalServerKind::CustomOpenAi),
    ];

    let (server_prefix, raw_server) = server_prefixes
        .iter()
        .copied()
        .find(|(p, _)| after_verb.starts_with(p))?;
    let full_marker = format!("{verb}{server_prefix}");
    let raw_tail = extract_raw_after_prefix(raw_original, &full_marker)
        .unwrap_or_else(|| after_verb.strip_prefix(server_prefix).unwrap_or(""));
    let (without_role, role) = strip_trailing_role_ci(raw_tail);

    let lower_tail = without_role.to_ascii_lowercase();
    let (model_id, base_url) = if let Some(idx) = lower_tail.find(" at ") {
        let m = without_role[..idx].trim();
        let u = without_role[idx + 4..].trim();
        (m, (!u.is_empty()).then(|| u.to_owned()))
    } else if let Some(idx) = lower_tail.find(" on ") {
        let m = without_role[..idx].trim();
        let u = without_role[idx + 4..].trim();
        if u.starts_with("http://") || u.starts_with("https://") {
            (m, Some(u.to_owned()))
        } else {
            (without_role.trim(), None)
        }
    } else {
        (without_role.trim(), None)
    };
    if model_id.is_empty() {
        return None;
    }
    let server = infer_server_kind_from_url(base_url.as_deref(), raw_server);
    Some(LocalModelVoiceCommand::AddServerModel {
        server,
        model_id: model_id.to_owned(),
        base_url,
        role,
    })
}

fn split_optional_target(rest: &str) -> (&str, Option<String>) {
    for sep in [" for ", " on "] {
        if let Some((left, right)) = rest.rsplit_once(sep) {
            let t = right.trim();
            if !t.is_empty() && !matches!(t, "chat" | "agent" | "agents" | "both") {
                return (left.trim(), Some(t.to_owned()));
            }
        }
    }
    (rest.trim(), None)
}

fn parse_param_command(clean: &str, raw_original: &str) -> Option<LocalModelVoiceCommand> {
    // Temperature: "set temperature to 0.2", "set model temperature to zero point three for coder"
    for prefix in [
        "set temperature to ",
        "set model temperature to ",
        "change temperature to ",
    ] {
        if let Some(rest) = clean.strip_prefix(prefix) {
            let (val_str, target) = split_optional_target(rest);
            let value = parse_spoken_f32(val_str)?;
            return Some(LocalModelVoiceCommand::SetTemperature { value, target });
        }
    }

    // Top-p: "set top p to 0.9", "set top-p to 0.85"
    for prefix in [
        "set top p to ",
        "set top-p to ",
        "set top_p to ",
        "set model top p to ",
        "change top p to ",
    ] {
        if let Some(rest) = clean.strip_prefix(prefix) {
            let (val_str, target) = split_optional_target(rest);
            let value = parse_spoken_f32(val_str)?;
            return Some(LocalModelVoiceCommand::SetTopP { value, target });
        }
    }

    // Context length: "set context length to 32768", "set context window to 32k"
    for prefix in [
        "set context length to ",
        "set context window to ",
        "set context to ",
        "set max context to ",
        "change context length to ",
    ] {
        if let Some(rest) = clean.strip_prefix(prefix) {
            let (val_str, target) = split_optional_target(rest);
            let tokens = parse_spoken_context_tokens(val_str)?;
            return Some(LocalModelVoiceCommand::SetContextLength { tokens, target });
        }
    }

    // Clear system prompt
    if matches!(
        clean,
        "clear system prompt" | "clear the system prompt" | "remove system prompt"
    ) {
        return Some(LocalModelVoiceCommand::ClearSystemPrompt { target: None });
    }
    for prefix in [
        "clear system prompt for ",
        "clear the system prompt for ",
        "remove system prompt for ",
    ] {
        if let Some(target) = clean.strip_prefix(prefix) {
            let t = target.trim();
            if !t.is_empty() {
                return Some(LocalModelVoiceCommand::ClearSystemPrompt {
                    target: Some(t.to_owned()),
                });
            }
        }
    }

    // Set system prompt (preserve original casing/punctuation from raw_original)
    for prefix in [
        "set system prompt to ",
        "set the system prompt to ",
        "change system prompt to ",
    ] {
        if clean.starts_with(prefix) {
            let raw_tail = extract_raw_after_prefix(raw_original, prefix)
                .unwrap_or_else(|| clean.strip_prefix(prefix).unwrap_or(""));
            let prompt = raw_tail.trim();
            if !prompt.is_empty() {
                return Some(LocalModelVoiceCommand::SetSystemPrompt {
                    prompt: prompt.to_owned(),
                    target: None,
                });
            }
        }
    }

    None
}

fn parse_select_model(clean: &str) -> Option<LocalModelVoiceCommand> {
    let prefixes = [
        ("use custom chat model ", ModelRole::Chat),
        ("use custom conversation model ", ModelRole::Chat),
        ("switch custom chat model to ", ModelRole::Chat),
        ("switch chat model to ", ModelRole::Chat),
        ("set chat model to ", ModelRole::Chat),
        ("use custom agent model ", ModelRole::Agent),
        ("switch custom agent model to ", ModelRole::Agent),
        ("switch agent model to ", ModelRole::Agent),
        ("set agent model to ", ModelRole::Agent),
        ("use custom model ", ModelRole::Both),
        ("switch custom model to ", ModelRole::Both),
        ("switch local model to ", ModelRole::Both),
        ("set local model to ", ModelRole::Both),
        ("use local model ", ModelRole::Both),
    ];

    for (prefix, default_role) in prefixes {
        if let Some(rest) = clean.strip_prefix(prefix) {
            let (body, trailing_role) = if default_role == ModelRole::Both {
                strip_trailing_role(rest)
            } else {
                (rest.trim(), None)
            };
            let query = body.strip_prefix("to ").unwrap_or(body).trim();
            if !query.is_empty() {
                return Some(LocalModelVoiceCommand::SelectModel {
                    role: trailing_role.unwrap_or(default_role),
                    query: query.to_owned(),
                });
            }
        }
    }

    // Natural phrasing: "use <model> for chat" / "use <model> for agents"
    if let Some(rest) = clean
        .strip_prefix("use ")
        .or_else(|| clean.strip_prefix("switch to "))
    {
        let (body, trailing_role) = strip_trailing_role(rest);
        if let Some(role) = trailing_role {
            let query = body.strip_prefix("the ").unwrap_or(body).trim();
            if !query.is_empty()
                && !matches!(
                    query,
                    "built in model" | "built-in model" | "builtin model" | "default model"
                )
            {
                return Some(LocalModelVoiceCommand::SelectModel {
                    role,
                    query: query.to_owned(),
                });
            }
        }
    }

    None
}

fn parse_spoken_f32(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if let Ok(v) = s.parse::<f32>() {
        return v.is_finite().then_some(v);
    }
    // Spoken decimal forms: "zero point three", "point seven", "one point two"
    if let Some(frac_words) = s.strip_prefix("point ") {
        let frac = spoken_decimal_digits(frac_words)?;
        return format!("0.{frac}").parse::<f32>().ok();
    }
    if let Some((whole_str, frac_words)) = s.split_once(" point ") {
        let whole = number(whole_str)?;
        let frac = spoken_decimal_digits(frac_words)?;
        return format!("{whole}.{frac}").parse::<f32>().ok();
    }
    number(s).map(|n| n as f32)
}

fn spoken_decimal_digits(words: &str) -> Option<String> {
    let mut digits = String::new();
    for part in words.split_whitespace() {
        let d = number(part)?;
        digits.push_str(&d.to_string());
    }
    (!digits.is_empty()).then_some(digits)
}

fn parse_spoken_context_tokens(raw: &str) -> Option<u32> {
    let s = raw
        .trim()
        .strip_suffix(" tokens")
        .unwrap_or(raw.trim())
        .trim();
    if let Some(prefix) = s.strip_suffix('k').or_else(|| s.strip_suffix('K')) {
        let k = prefix.trim().parse::<u32>().ok()?;
        return k.checked_mul(1024);
    }
    if let Ok(v) = s.parse::<u32>() {
        return Some(v);
    }
    number(s).and_then(|n| u32::try_from(n).ok())
}

/// Execute a parsed [`LocalModelVoiceCommand`] directly against a [`LocalModelRegistry`],
/// returning a concise voice-friendly response string.
pub fn execute_local_model_command(
    registry: &mut LocalModelRegistry,
    command: &LocalModelVoiceCommand,
) -> Result<String> {
    match command {
        LocalModelVoiceCommand::ListModels => {
            let models = registry.list();
            if models.is_empty() {
                return Ok(
                    "No custom local models configured. Chat and agents use built-in Qwen3 0.6B."
                        .into(),
                );
            }
            let lines: Vec<String> = models
                .iter()
                .enumerate()
                .map(|(i, m)| format!("{}. {} ({})", i + 1, m.label, m.id))
                .collect();
            Ok(lines.join("\n"))
        }
        LocalModelVoiceCommand::ModelStatus => Ok(registry.status_summary()),
        LocalModelVoiceCommand::AddGgufModel {
            gguf_path,
            label,
            role,
        } => {
            let stem = Path::new(gguf_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("local-gguf");
            let display = label.clone().unwrap_or_else(|| stem.to_owned());
            let id = slugify_model_id(&display);
            let cfg = LocalModelConfig::gguf(id.clone(), display.clone(), gguf_path);
            if let Some(r) = role {
                registry.register_and_select(cfg, *r)?;
                Ok(format!(
                    "Added GGUF model {display} and selected it for {}. Say undo to go back.",
                    r.label()
                ))
            } else {
                registry.register(cfg)?;
                Ok(format!(
                    "Added GGUF model {display} ({id}). Say undo to remove it."
                ))
            }
        }
        LocalModelVoiceCommand::AddServerModel {
            server,
            model_id,
            base_url,
            role,
        } => {
            let resolved_url = match base_url {
                Some(u) => u.clone(),
                None => server
                    .default_base_url()
                    .ok_or("A custom OpenAI-compatible server requires an explicit base URL.")?
                    .to_owned(),
            };
            let display = format!("{} {}", server.display_name(), model_id);
            let id = slugify_model_id(&format!("{}-{}", server.as_str(), model_id));
            let cfg = LocalModelConfig::openai_server(
                id.clone(),
                display.clone(),
                *server,
                resolved_url,
                model_id.clone(),
            );
            if let Some(r) = role {
                registry.register_and_select(cfg, *r)?;
                Ok(format!(
                    "Added {display} and selected it for {}. Say undo to go back.",
                    r.label()
                ))
            } else {
                registry.register(cfg)?;
                Ok(format!("Added {display} ({id}). Say undo to remove it."))
            }
        }
        LocalModelVoiceCommand::SelectModel { role, query } => match registry.resolve_spoken(query) {
            SpokenModelMatch::BuiltIn => {
                registry.select(*role, ActiveModelChoice::BuiltIn)?;
                Ok(format!(
                    "Switched {} to built-in Qwen3 0.6B. Say undo to go back.",
                    role.label()
                ))
            }
            SpokenModelMatch::Exact(found) => {
                let id = found.id.clone();
                let label = found.label.clone();
                registry.select(*role, ActiveModelChoice::Custom(id))?;
                Ok(format!(
                    "Switched {} to {label}. Say undo to go back.",
                    role.label()
                ))
            }
            SpokenModelMatch::Ambiguous(candidates) => {
                let names: Vec<&str> = candidates.iter().map(|m| m.label.as_str()).collect();
                Err(format!(
                    "Multiple models matched '{query}': {}. Please be more specific.",
                    names.join(", ")
                )
                .into())
            }
            SpokenModelMatch::NotFound => {
                Err(format!("No custom local model matched '{query}'.").into())
            }
        },
        LocalModelVoiceCommand::UseBuiltIn { role } => {
            registry.select(*role, ActiveModelChoice::BuiltIn)?;
            Ok(format!(
                "Switched {} back to built-in Qwen3 0.6B. Say undo to go back.",
                role.label()
            ))
        }
        LocalModelVoiceCommand::RemoveModel { query } => match registry.resolve_spoken(query) {
            SpokenModelMatch::Exact(found) => {
                let id = found.id.clone();
                let removed = registry.remove(&id)?;
                Ok(format!(
                    "Removed custom model {}. Say undo to restore it.",
                    removed.label
                ))
            }
            SpokenModelMatch::BuiltIn => {
                Err("The built-in Qwen3 0.6B model cannot be removed.".into())
            }
            SpokenModelMatch::Ambiguous(candidates) => {
                let names: Vec<&str> = candidates.iter().map(|m| m.label.as_str()).collect();
                Err(format!("Multiple models matched '{query}': {}.", names.join(", ")).into())
            }
            SpokenModelMatch::NotFound => {
                Err(format!("No custom local model matched '{query}'.").into())
            }
        },
        LocalModelVoiceCommand::SetTemperature { value, target } => {
            let id = resolve_param_target(registry, target.as_deref())?;
            let updated = registry.update_params(
                &id,
                ModelParamPatch {
                    temperature: Some(*value),
                    ..Default::default()
                },
            )?;
            Ok(format!(
                "Set temperature for {} to {:.2}. Say undo to revert.",
                updated.label, updated.params.temperature
            ))
        }
        LocalModelVoiceCommand::SetTopP { value, target } => {
            let id = resolve_param_target(registry, target.as_deref())?;
            let updated = registry.update_params(
                &id,
                ModelParamPatch {
                    top_p: Some(*value),
                    ..Default::default()
                },
            )?;
            Ok(format!(
                "Set top-p for {} to {:.2}. Say undo to revert.",
                updated.label, updated.params.top_p
            ))
        }
        LocalModelVoiceCommand::SetContextLength { tokens, target } => {
            let id = resolve_param_target(registry, target.as_deref())?;
            let updated = registry.update_params(
                &id,
                ModelParamPatch {
                    context_length: Some(*tokens),
                    ..Default::default()
                },
            )?;
            Ok(format!(
                "Set context length for {} to {} tokens. Say undo to revert.",
                updated.label, updated.params.context_length
            ))
        }
        LocalModelVoiceCommand::SetSystemPrompt { prompt, target } => {
            let id = resolve_param_target(registry, target.as_deref())?;
            let updated = registry.update_params(
                &id,
                ModelParamPatch {
                    system_prompt: Some(Some(prompt.clone())),
                    ..Default::default()
                },
            )?;
            Ok(format!(
                "Updated system prompt for {}. Say undo to revert.",
                updated.label
            ))
        }
        LocalModelVoiceCommand::ClearSystemPrompt { target } => {
            let id = resolve_param_target(registry, target.as_deref())?;
            let updated = registry.update_params(
                &id,
                ModelParamPatch {
                    system_prompt: Some(None),
                    ..Default::default()
                },
            )?;
            Ok(format!(
                "Cleared system prompt for {}. Say undo to revert.",
                updated.label
            ))
        }
        LocalModelVoiceCommand::ExportConfig { format } => match format {
            ConfigFormat::Toml => registry.export_toml(),
            ConfigFormat::Json => registry.export_json(),
        },
        LocalModelVoiceCommand::Undo => match registry.undo() {
            Some(receipt) => Ok(format!(
                "Undid: {}. {}",
                receipt.description,
                registry.status_summary()
            )),
            None => Ok("There is no local model change to undo.".into()),
        },
        LocalModelVoiceCommand::Redo => match registry.redo() {
            Some(receipt) => Ok(format!(
                "Redid: {}. {}",
                receipt.description,
                registry.status_summary()
            )),
            None => Ok("There is no local model change to redo.".into()),
        },
    }
}

fn resolve_param_target(registry: &LocalModelRegistry, target: Option<&str>) -> Result<String> {
    if let Some(query) = target {
        return match registry.resolve_spoken(query) {
            SpokenModelMatch::Exact(m) => Ok(m.id.clone()),
            SpokenModelMatch::BuiltIn => {
                Err("Select a custom local model to edit generation parameters.".into())
            }
            SpokenModelMatch::Ambiguous(candidates) => {
                let names: Vec<&str> = candidates.iter().map(|m| m.label.as_str()).collect();
                Err(format!("Multiple models matched '{query}': {}.", names.join(", ")).into())
            }
            SpokenModelMatch::NotFound => {
                Err(format!("No custom local model matched '{query}'.").into())
            }
        };
    }
    if let Some(chat) = registry.active_chat() {
        return Ok(chat.id.clone());
    }
    if let Some(agent) = registry.active_agent() {
        return Ok(agent.id.clone());
    }
    Err("No active custom local model selected. Name a model or select one first.".into())
}
