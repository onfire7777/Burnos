//! Durable, cross-platform (macOS + Windows) checkpoint persistence, locking,
//! startup recovery scanning, and corrupt/incompatible checkpoint quarantine.
//!
//! Uses only existing Rust stdlib + BurnOS crate primitives (`#![forbid(unsafe_code)]`).

use crate::{
    continuity::contract::{
        CheckpointEnvelope, ContinuityError, ContractResult, JobCheckpoint, JobId,
        MAX_CHECKPOINT_BYTES, QuarantinedCheckpoint, checkpoint_file_path, checkpoints_dir,
        quarantine_dir, quarantine_file_path, temp_checkpoint_path,
    },
    store::{now, private_dir},
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

#[cfg(test)]
/// Deterministic persistence-failure fault injection modes for Rust tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageFaultMode {
    /// Normal durable persistence.
    #[default]
    None,
    /// Fail the next `usize` checkpoint write attempts before writing any bytes.
    FailNextWrites(usize),
    /// Write a truncated `.partial` temp file and fail before atomic rename for the next `usize` writes,
    /// leaving the existing committed checkpoint intact and a leftover `.partial` artifact on disk.
    FailAfterPartialWrite(usize),
}

#[derive(Debug, Default)]
pub(crate) struct FaultController {
    fail_before_write: AtomicUsize,
    fail_after_partial: AtomicUsize,
}

impl FaultController {
    #[cfg(test)]
    pub(crate) fn set_mode(&self, mode: StorageFaultMode) {
        match mode {
            StorageFaultMode::None => {
                self.fail_before_write.store(0, Ordering::Release);
                self.fail_after_partial.store(0, Ordering::Release);
            }
            StorageFaultMode::FailNextWrites(n) => {
                self.fail_before_write.store(n, Ordering::Release);
                self.fail_after_partial.store(0, Ordering::Release);
            }
            StorageFaultMode::FailAfterPartialWrite(n) => {
                self.fail_before_write.store(0, Ordering::Release);
                self.fail_after_partial.store(n, Ordering::Release);
            }
        }
    }

    fn take_before_write(&self) -> bool {
        decrement_if_nonzero(&self.fail_before_write)
    }

    fn take_after_partial(&self) -> bool {
        decrement_if_nonzero(&self.fail_after_partial)
    }
}

fn decrement_if_nonzero(counter: &AtomicUsize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    while current > 0 {
        match counter.compare_exchange_weak(
            current,
            current - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

/// Raw results from scanning the on-disk checkpoints directory at startup.
pub(crate) struct StartupScan {
    pub checkpoints: BTreeMap<JobId, JobCheckpoint>,
    pub quarantined: Vec<QuarantinedCheckpoint>,
    pub cleaned_partials: usize,
    pub highest_seen_id: u64,
}

/// Owns the exclusive continuity storage lock and performs durable atomic checkpoint I/O.
pub(crate) struct CheckpointStore {
    profile_dir: PathBuf,
    _lock: File,
    faults: std::sync::Arc<FaultController>,
}

impl CheckpointStore {
    /// Open or initialize the continuity storage layout under `profile_dir`,
    /// acquire an exclusive process lock, clean leftover `.partial` files,
    /// quarantine corrupt/incompatible checkpoints, and load valid ones.
    pub(crate) fn open(
        profile_dir: &Path,
        faults: std::sync::Arc<FaultController>,
    ) -> ContractResult<(Self, StartupScan)> {
        ensure_dir(profile_dir)?;
        let continuity_root = profile_dir.join("continuity");
        ensure_dir(&continuity_root)?;

        let lock_path = continuity_root.join("backend.lock");
        let lock = open_lock_file(&lock_path)?;
        lock.try_lock()
            .map_err(|_| ContinuityError::PersistenceFailure {
                detail:
                    "Continuity checkpoint storage is already locked by another active backend."
                        .into(),
            })?;

        let cp_dir = checkpoints_dir(profile_dir);
        let q_dir = quarantine_dir(profile_dir);
        ensure_dir(&cp_dir)?;
        ensure_dir(&q_dir)?;

        let canonical_profile =
            profile_dir
                .canonicalize()
                .map_err(|_| ContinuityError::PersistenceFailure {
                    detail: "Cannot resolve the private profile.".into(),
                })?;
        let scan = scan_checkpoints_dir(&canonical_profile)?;
        let store = Self {
            profile_dir: canonical_profile,
            _lock: lock,
            faults,
        };
        Ok((store, scan))
    }

    pub(crate) fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    /// Validate, seal, fsync, and atomically replace the checkpoint file for `checkpoint.job_id`.
    pub(crate) fn write_checkpoint(&self, checkpoint: &JobCheckpoint) -> ContractResult<()> {
        validate_record(checkpoint)?;
        let envelope = CheckpointEnvelope::seal(checkpoint)?;
        let bytes = envelope.to_json_bytes()?;

        if self.faults.take_before_write() {
            return Err(ContinuityError::PersistenceFailure {
                detail: "Injected persistence failure before checkpoint write.".into(),
            });
        }

        let target = checkpoint_file_path(&self.profile_dir, checkpoint.job_id);
        let parent = target
            .parent()
            .ok_or_else(|| ContinuityError::PersistenceFailure {
                detail: "Checkpoint target path is missing a parent directory.".into(),
            })?;
        ensure_dir(parent)?;

        let tmp = temp_checkpoint_path(&target);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .map_err(|e| ContinuityError::PersistenceFailure {
                detail: format!("Failed to create temporary checkpoint file: {e}"),
            })?;

        if self.faults.take_after_partial() {
            let truncated_len = (bytes.len() / 2).max(1).min(bytes.len());
            let _ = file.write_all(&bytes[..truncated_len]);
            let _ = file.sync_all();
            drop(file);
            // Intentionally leave the `.partial` file behind without renaming to simulate
            // a hard power loss / interrupted write; the previous committed file remains intact.
            return Err(ContinuityError::PersistenceFailure {
                detail: "Injected interrupted checkpoint write before atomic replace.".into(),
            });
        }

        let write_result = (|| -> std::io::Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            atomic_replace(&tmp, &target)?;
            sync_parent_dir(parent)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(ContinuityError::PersistenceFailure {
                detail: format!(
                    "Failed to durably persist checkpoint for job {}: {err}",
                    checkpoint.job_id
                ),
            });
        }

        Ok(())
    }

    /// Read, integrity-verify, and validate a single checkpoint directly from disk.
    pub(crate) fn read_checkpoint(&self, job_id: JobId) -> ContractResult<JobCheckpoint> {
        let path = checkpoint_file_path(&self.profile_dir, job_id);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ContinuityError::JobNotFound(job_id));
            }
            Err(e) => {
                return Err(ContinuityError::PersistenceFailure {
                    detail: format!("Failed to stat checkpoint for job {job_id}: {e}"),
                });
            }
        };
        if meta.is_symlink() || !meta.is_file() {
            return Err(ContinuityError::CheckpointCorrupt {
                job_id: Some(job_id),
                detail: "Checkpoint path is not a regular file.".into(),
            });
        }

        let bytes = read_bounded_bytes(&path, MAX_CHECKPOINT_BYTES).map_err(|detail| {
            ContinuityError::CheckpointCorrupt {
                job_id: Some(job_id),
                detail,
            }
        })?;
        let checkpoint = CheckpointEnvelope::open_json_bytes(&bytes)
            .map_err(|err| attach_job_id(err, job_id))?;
        if checkpoint.job_id != job_id {
            return Err(ContinuityError::CheckpointCorrupt {
                job_id: Some(job_id),
                detail: format!(
                    "Checkpoint payload job_id ({}) does not match expected job {job_id}.",
                    checkpoint.job_id
                ),
            });
        }
        validate_record(&checkpoint)?;
        Ok(checkpoint)
    }
}

// V1 permits partial histories for other executors. This sequential executor
// requires an exact completed prefix, plus at most the in-flight effect fence.
fn validate_record(cp: &JobCheckpoint) -> ContractResult<()> {
    use super::{JobState, MAX_SUMMARY_BYTES, contains_sensitive_material as sensitive, safe_plan};
    let corrupt = || ContinuityError::CheckpointCorrupt {
        job_id: Some(cp.job_id),
        detail: "Invalid progress, unsafe fields, or inconsistent receipts.".into(),
    };
    let next = cp.next_step_index as usize;
    if cp.checkpoint_seq >= u64::MAX / 8
        || cp.attempt.get() == u64::MAX
        || cp.completed_steps.len() != next
        || next > cp.steps.len()
        || (next == cp.steps.len() && cp.state != JobState::Completed)
        || cp.workspace_label.trim().is_empty()
        || cp.workspace_label.len() > 256
        || cp.workspace_fingerprint.len() != 64
        || !cp
            .workspace_fingerprint
            .bytes()
            .all(|c| c.is_ascii_hexdigit())
        || !safe_plan(&cp.goal, &cp.workspace_label, &cp.steps)
        || sensitive(&cp.last_progress_message)
        || cp
            .result_summary
            .iter()
            .chain(&cp.failure_reason)
            .any(|s| s.len() > MAX_SUMMARY_BYTES || sensitive(s))
    {
        return Err(corrupt());
    }
    let mut keys = std::collections::BTreeSet::new();
    for (index, (receipt, step)) in cp.completed_steps.iter().zip(&cp.steps).enumerate() {
        if receipt.step_index as usize != index
            || receipt.step_id != step.step_id
            || receipt.label != step.label
            || receipt.effect_kind != step.effect_kind
            || receipt.effect_key != step.effect_key
            || receipt.effect_committed != step.effect_kind.has_side_effect()
            || receipt.output_summary.len() > MAX_SUMMARY_BYTES
            || sensitive(&receipt.output_summary)
            || receipt
                .evidence
                .iter()
                .any(|s| s.len() > 256 || sensitive(s))
        {
            return Err(corrupt());
        }
        if receipt.effect_committed
            && !keys.insert(receipt.effect_key.as_deref().ok_or_else(corrupt)?)
        {
            return Err(corrupt());
        }
    }
    if let Some((_, step)) = cp.next_pending_step()
        && step.effect_kind.has_side_effect()
        && let Some(key) = super::unresolved_effect(cp)
    {
        keys.insert(key);
    }
    if keys.len() != cp.committed_effect_keys.len()
        || cp
            .committed_effect_keys
            .iter()
            .any(|key| !keys.remove(key.as_str()))
    {
        return Err(corrupt());
    }
    Ok(())
}

fn ensure_dir(path: &Path) -> ContractResult<()> {
    private_dir(path).map_err(|_| ContinuityError::PersistenceFailure {
        detail: "Private profile directory unavailable.".into(),
    })?;
    if !fs::symlink_metadata(path).is_ok_and(|m| crate::platform::folders::ordinary_dir(&m)) {
        return Err(ContinuityError::PersistenceFailure {
            detail: "Refusing linked storage directory.".into(),
        });
    }
    Ok(())
}

fn open_lock_file(path: &Path) -> ContractResult<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| ContinuityError::PersistenceFailure {
            detail: format!("Failed to open continuity lock file: {e}"),
        })
}

fn attach_job_id(err: ContinuityError, job_id: JobId) -> ContinuityError {
    match err {
        ContinuityError::CheckpointCorrupt {
            job_id: None,
            detail,
        } => ContinuityError::CheckpointCorrupt {
            job_id: Some(job_id),
            detail,
        },
        ContinuityError::CheckpointIncompatibleVersion {
            job_id: None,
            found,
            supported,
        } => ContinuityError::CheckpointIncompatibleVersion {
            job_id: Some(job_id),
            found,
            supported,
        },
        other => other,
    }
}

fn read_bounded_bytes(path: &Path, max_bytes: usize) -> std::result::Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("Failed to open checkpoint file: {e}"))?;
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read checkpoint file: {e}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "Checkpoint file exceeds maximum allowed size ({max_bytes} bytes)."
        ));
    }
    Ok(bytes)
}

fn atomic_replace(tmp: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        // On Windows, `fs::rename` uses atomic replace semantics on NTFS,
        // but antivirus/indexer scanners can briefly cause transient sharing violations.
        let mut last_err = None;
        for attempt in 0..6u64 {
            match fs::rename(tmp, target) {
                Ok(()) => return Ok(()),
                Err(err)
                    if err.kind() == std::io::ErrorKind::PermissionDenied
                        || matches!(err.raw_os_error(), Some(5 | 32)) =>
                {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(10 * (attempt + 1)));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Failed to atomically replace checkpoint file on Windows",
            )
        }))
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, target)
    }
}

fn sync_parent_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

fn parse_job_id_from_name(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("job-")?;
    let digits = rest.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&n| n > 0)
}

fn parse_job_id_from_quarantine_name(name: &str) -> Option<u64> {
    // Format: `<stamp>-job-<digits>.json...quarantine`
    let (_, tail) = name.split_once("job-")?;
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&n| n > 0)
}

fn unique_quarantine_dest(profile_dir: &Path, original_name: &str, stamp: u64) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let base = quarantine_file_path(profile_dir, original_name, stamp);
    if fs::symlink_metadata(&base).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return base;
    }
    let stem = base
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("corrupt.quarantine");
    let stem_no_ext = stem.strip_suffix(".quarantine").unwrap_or(stem);
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dest = quarantine_dir(profile_dir).join(format!("{stem_no_ext}-{seq}.quarantine"));
        if fs::symlink_metadata(&dest).is_err() {
            return dest;
        }
    }
}

fn quarantine_entry(
    profile_dir: &Path,
    src: &Path,
    original_name: &str,
    reason: String,
    is_regular_file: bool,
) -> QuarantinedCheckpoint {
    let dest = unique_quarantine_dest(profile_dir, original_name, now());
    let moved = if is_regular_file {
        fs::rename(src, &dest).is_ok()
    } else {
        // Symlinks or non-regular entries are removed without following them.
        let _ = fs::remove_file(src);
        false
    };
    if moved {
        let _ = sync_parent_dir(&quarantine_dir(profile_dir));
        let _ = sync_parent_dir(&checkpoints_dir(profile_dir));
    }
    let quarantine_filename = if moved {
        dest.file_name().and_then(|s| s.to_str()).map(str::to_owned)
    } else {
        None
    };
    QuarantinedCheckpoint {
        original_filename: original_name.to_owned(),
        quarantine_filename,
        reason,
    }
}

fn scan_checkpoints_dir(profile_dir: &Path) -> ContractResult<StartupScan> {
    let cp_dir = checkpoints_dir(profile_dir);
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let dir_iter = fs::read_dir(&cp_dir).map_err(|e| ContinuityError::PersistenceFailure {
        detail: format!("Failed to read checkpoints directory: {e}"),
    })?;
    for item in dir_iter {
        let item = item.map_err(|e| ContinuityError::PersistenceFailure {
            detail: format!("Failed to read checkpoint directory entry: {e}"),
        })?;
        let name = item.file_name().to_string_lossy().into_owned();
        entries.push((name, item.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut checkpoints = BTreeMap::new();
    let mut quarantined = Vec::new();
    let mut cleaned_partials = 0usize;
    let mut highest_seen_id = 0u64;

    for (name, path) in entries {
        if let Some(id_hint) = parse_job_id_from_name(&name) {
            highest_seen_id = highest_seen_id.max(id_hint);
        }

        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                quarantined.push(QuarantinedCheckpoint {
                    original_filename: name,
                    quarantine_filename: None,
                    reason: format!("Failed to inspect checkpoint entry: {e}"),
                });
                continue;
            }
        };

        if name.ends_with(".partial") {
            if (meta.is_file() || meta.is_symlink()) && fs::remove_file(&path).is_ok() {
                cleaned_partials += 1;
            }
            continue;
        }

        if meta.is_symlink() {
            quarantined.push(quarantine_entry(
                profile_dir,
                &path,
                &name,
                "Refused symlink inside checkpoints directory.".into(),
                false,
            ));
            continue;
        }

        if !meta.is_file() {
            quarantined.push(QuarantinedCheckpoint {
                original_filename: name,
                quarantine_filename: None,
                reason: "Expected a regular checkpoint file.".into(),
            });
            continue;
        }

        let bytes = match read_bounded_bytes(&path, MAX_CHECKPOINT_BYTES) {
            Ok(bytes) => bytes,
            Err(reason) => {
                quarantined.push(quarantine_entry(profile_dir, &path, &name, reason, true));
                continue;
            }
        };

        let cp = match CheckpointEnvelope::open_json_bytes(&bytes).and_then(|cp| {
            validate_record(&cp)?;
            Ok(cp)
        }) {
            Ok(cp) => cp,
            Err(err) => {
                quarantined.push(quarantine_entry(
                    profile_dir,
                    &path,
                    &name,
                    err.to_string(),
                    true,
                ));
                continue;
            }
        };

        highest_seen_id = highest_seen_id.max(cp.job_id.get());

        let expected_name = format!("job-{:020}.json", cp.job_id.get());
        if name != expected_name {
            quarantined.push(quarantine_entry(
                profile_dir,
                &path,
                &name,
                format!(
                    "Checkpoint filename '{}' does not match canonical name '{}' for job {}.",
                    name, expected_name, cp.job_id
                ),
                true,
            ));
            continue;
        }

        if checkpoints.contains_key(&cp.job_id) {
            quarantined.push(quarantine_entry(
                profile_dir,
                &path,
                &name,
                format!("Duplicate checkpoint file for job {}.", cp.job_id),
                true,
            ));
            continue;
        }

        checkpoints.insert(cp.job_id, cp);
    }

    // Also inspect quarantined filenames so newly allocated job IDs never collide with
    // previously quarantined jobs.
    if let Ok(q_iter) = fs::read_dir(quarantine_dir(profile_dir)) {
        for item in q_iter.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if let Some(id_hint) = parse_job_id_from_quarantine_name(&name) {
                highest_seen_id = highest_seen_id.max(id_hint);
            }
        }
    }

    if cleaned_partials > 0 {
        let _ = sync_parent_dir(&cp_dir);
    }

    Ok(StartupScan {
        checkpoints,
        quarantined,
        cleaned_partials,
        highest_seen_id,
    })
}
