//! Scheduled jobs and cron automations by voice for BurnOS 2.0.
//!
//! Pure-Rust, non-blocking scheduler with atomic JSON persistence designed to tick
//! directly inside `Harness::poll()`. Provides 5-field cron parsing and calendar math,
//! natural-language schedule/voice parsing, offline catch-up policies, duplicate
//! suppression, and deterministic clock-driven testing.
#![deny(unsafe_code)]

pub mod cron;
pub mod natural;
#[cfg(test)]
mod tests;

pub use cron::{CronError, CronExpr, DateTime};
pub use natural::{
    JobRef, ParseError, ScheduleSpec, VoiceCommand, parse_contextual_voice_command,
    parse_contextual_voice_command_with_offset, parse_natural_schedule,
    parse_natural_schedule_with_offset, parse_voice_command, parse_voice_command_with_offset,
};

use crate::Result;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

const STORE_VERSION: u32 = 1;
const STORE_FILENAME: &str = "schedules.json";
const MAX_STORE_BYTES: usize = 2 * 1024 * 1024;
const MAX_CRON_COUNT_WALK: u64 = 256;

/// Returns the host system's current local UTC offset in seconds east of UTC
/// (e.g., `-28800` for PST / UTC-8, `+7200` for CEST / UTC+2).
///
/// Falls back to `0` (UTC) if the OS timezone query fails or on unsupported platforms.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn local_utc_offset_secs() -> i32 {
    let Ok(now): std::result::Result<libc::time_t, _> = crate::store::now().try_into() else {
        return 0;
    };
    let mut parts = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `localtime_r` writes into our stack-allocated `libc::tm` buffer
    // without touching shared static storage, returning null on failure.
    let parts = unsafe {
        if libc::localtime_r(&now, parts.as_mut_ptr()).is_null() {
            return 0;
        }
        parts.assume_init()
    };
    i32::try_from(parts.tm_gmtoff).unwrap_or(0)
}

/// Returns the host system's current local UTC offset in seconds east of UTC
/// using Win32 `GetTimeZoneInformation`.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn local_utc_offset_secs() -> i32 {
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: windows_sys::Win32::Foundation::SYSTEMTIME,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: windows_sys::Win32::Foundation::SYSTEMTIME,
        daylight_bias: i32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTimeZoneInformation(lp_time_zone_information: *mut TimeZoneInformation) -> u32;
    }

    const TIME_ZONE_ID_UNKNOWN: u32 = 0;
    const TIME_ZONE_ID_STANDARD: u32 = 1;
    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

    let mut info = std::mem::MaybeUninit::<TimeZoneInformation>::zeroed();
    // SAFETY: `GetTimeZoneInformation` writes a `TIME_ZONE_INFORMATION` struct
    // into our properly aligned stack buffer and returns the active zone mode.
    let mode = unsafe { GetTimeZoneInformation(info.as_mut_ptr()) };
    // SAFETY: `info` was zero-initialized before calling `GetTimeZoneInformation`.
    let info = unsafe { info.assume_init() };
    let total_bias_mins = match mode {
        TIME_ZONE_ID_STANDARD => info.bias.saturating_add(info.standard_bias),
        TIME_ZONE_ID_DAYLIGHT => info.bias.saturating_add(info.daylight_bias),
        TIME_ZONE_ID_UNKNOWN => info.bias,
        _ => return 0,
    };
    total_bias_mins.saturating_neg().saturating_mul(60)
}

/// Returns the host system's current local UTC offset in seconds east of UTC.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn local_utc_offset_secs() -> i32 {
    0
}

/// Policy governing occurrences missed while BurnOS was closed or the device was asleep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedPolicy {
    /// Skip all occurrences missed outside the grace window and advance to the next future slot.
    #[default]
    Skip,
    /// Fire at most once for any number of missed occurrences, then advance to the next future slot.
    CatchUpOnce,
}

/// Lifecycle state of a scheduled job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Active,
    Paused,
    Completed,
    Cancelled,
}

/// How a due run was initiated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    /// Fired on time within the configured grace window.
    Scheduled,
    /// Fired once to recover from one or more missed offline occurrences.
    CatchUp,
    /// Triggered immediately by explicit user or tool request (`run_now`).
    Manual,
}

/// Recorded outcome of a single scheduled or manual run attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunOutcome {
    Dispatched,
    Succeeded { summary: String },
    Failed { error: String },
    Cancelled,
    SkippedMissed,
    SkippedOverlap,
    SkippedByUser,
}

impl RunOutcome {
    /// Short spoken description suitable for voice status summaries.
    pub fn label(&self) -> String {
        match self {
            Self::Dispatched => "dispatched".into(),
            Self::Succeeded { summary } if summary.is_empty() => "succeeded".into(),
            Self::Succeeded { summary } => format!("succeeded ({summary})"),
            Self::Failed { error } if error.is_empty() => "failed".into(),
            Self::Failed { error } => format!("failed ({error})"),
            Self::Cancelled => "cancelled".into(),
            Self::SkippedMissed => "skipped while offline".into(),
            Self::SkippedOverlap => "skipped while prior run was active".into(),
            Self::SkippedByUser => "skipped by request".into(),
        }
    }
}

/// Historical entry for one execution or skipped slot of a scheduled job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_key: String,
    pub trigger: TriggerKind,
    pub scheduled_epoch: u64,
    pub started_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_epoch: Option<u64>,
    pub outcome: RunOutcome,
}

/// Actionable trigger emitted by `Scheduler::poll_due` or `Scheduler::run_now`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueRun {
    pub job_id: u64,
    pub job_name: String,
    pub prompt: String,
    /// Deterministic idempotency key (`job-<id>-slot-<epoch>` or `job-<id>-manual-<seq>`).
    pub run_key: String,
    pub trigger: TriggerKind,
    pub scheduled_epoch: u64,
    pub triggered_epoch: u64,
    pub missed_occurrences: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Builder input for creating a new scheduled job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewJob {
    pub name: Option<String>,
    pub prompt: String,
    pub schedule: ScheduleSpec,
    pub missed_policy: MissedPolicy,
    pub destination: Option<String>,
    pub cwd: Option<PathBuf>,
    pub utc_offset_secs: Option<i32>,
    pub skip_if_running: bool,
}

impl NewJob {
    pub fn new(prompt: impl Into<String>, schedule: ScheduleSpec) -> Self {
        Self {
            name: None,
            prompt: prompt.into(),
            schedule,
            missed_policy: MissedPolicy::default(),
            destination: None,
            cwd: None,
            utc_offset_secs: None,
            skip_if_running: false,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_missed_policy(mut self, policy: MissedPolicy) -> Self {
        self.missed_policy = policy;
        self
    }

    pub fn with_destination(mut self, destination: impl Into<String>) -> Self {
        self.destination = Some(destination.into());
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_utc_offset(mut self, utc_offset_secs: i32) -> Self {
        self.utc_offset_secs = Some(utc_offset_secs);
        self
    }

    pub fn with_skip_if_running(mut self, skip: bool) -> Self {
        self.skip_if_running = skip;
        self
    }
}

/// Persisted scheduled job record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: u64,
    pub name: String,
    pub prompt: String,
    pub schedule: ScheduleSpec,
    pub state: JobState,
    #[serde(default)]
    pub missed_policy: MissedPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset_secs: Option<i32>,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired_slot: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default)]
    pub missed_count: u64,
    #[serde(default)]
    pub skip_if_running: bool,
    /// Transient live execution marker; cleared automatically on reopen after restart.
    #[serde(skip)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<RunOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<RunRecord>,
}

/// Configuration for `Scheduler`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Window in seconds after a scheduled slot during which a poll counts as on-time.
    /// Defaults to 60 seconds.
    pub miss_grace_secs: u64,
    /// Default UTC offset in seconds used for wall-clock cron schedules and spoken formatting.
    pub utc_offset_secs: i32,
    /// Upper bound on total stored jobs. Defaults to 256.
    pub max_jobs: usize,
    /// Upper bound on retained `RunRecord` entries per job. Defaults to 20.
    pub max_history_per_job: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            miss_grace_secs: 60,
            utc_offset_secs: 0,
            max_jobs: 256,
            max_history_per_job: 20,
        }
    }
}

/// Typed domain errors returned by `Scheduler` operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchedulerError {
    EmptyPrompt,
    SensitiveContent,
    StoreFull { max_jobs: usize },
    InvalidSchedule(String),
    ScheduleInPast,
    NotFound(u64),
    NoMatchingJob(String),
    AmbiguousTarget { query: String, matches: Vec<(u64, String)> },
    NoLastReferenced,
    InvalidState { id: u64, state: JobState, action: &'static str },
    UnsupportedVersion(u32),
    StoreTooLarge,
}

impl fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPrompt => f.write_str("Scheduled job prompt cannot be empty"),
            Self::SensitiveContent => {
                f.write_str("Refused to save credentials or secrets in a scheduled job")
            }
            Self::StoreFull { max_jobs } => {
                write!(f, "Schedule store is full (limit {max_jobs} jobs)")
            }
            Self::InvalidSchedule(msg) => write!(f, "Invalid schedule: {msg}"),
            Self::ScheduleInPast => f.write_str("One-shot schedule timestamp is in the past"),
            Self::NotFound(id) => write!(f, "Scheduled job #{id} was not found"),
            Self::NoMatchingJob(q) => write!(f, "No scheduled job matched `{q}`"),
            Self::AmbiguousTarget { query, matches } => {
                let names: Vec<String> = matches
                    .iter()
                    .map(|(id, name)| format!("#{id} {name}"))
                    .collect();
                write!(
                    f,
                    "Multiple scheduled jobs matched `{query}`: {}",
                    names.join(", ")
                )
            }
            Self::NoLastReferenced => {
                f.write_str("No scheduled job is currently selected. Name a job or ID.")
            }
            Self::InvalidState { id, state, action } => {
                write!(f, "Cannot {action} scheduled job #{id} while {state:?}")
            }
            Self::UnsupportedVersion(v) => {
                write!(f, "Unsupported schedules store version {v}")
            }
            Self::StoreTooLarge => f.write_str("Schedules store exceeds maximum allowed size"),
        }
    }
}

impl std::error::Error for SchedulerError {}

/// Outcome returned by `Scheduler::execute_voice_command`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceActionResult {
    /// Concise voice-first reply ready for speech or orb captions.
    pub spoken: String,
    pub affected_jobs: Vec<ScheduledJob>,
    pub triggered_runs: Vec<DueRun>,
    pub upcoming_epochs: Vec<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoreData {
    version: u32,
    next_id: u64,
    manual_seq: u64,
    #[serde(default)]
    high_water_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_referenced_id: Option<u64>,
    jobs: Vec<ScheduledJob>,
}

impl Default for StoreData {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            next_id: 1,
            manual_seq: 1,
            high_water_epoch: 0,
            last_referenced_id: None,
            jobs: Vec::new(),
        }
    }
}

/// Persistent, non-blocking scheduler for BurnOS voice automations and cron jobs.
///
/// Call `poll_due(now_epoch_secs)` inside `Harness::poll()`. When no jobs are due,
/// `poll_due` performs zero disk I/O and returns immediately.
pub struct Scheduler {
    dir: PathBuf,
    path: PathBuf,
    config: SchedulerConfig,
    data: StoreData,
    last_error: Option<String>,
}

impl Scheduler {
    /// Opens or initializes `<dir>/schedules.json` using default configuration.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_config(dir, SchedulerConfig::default())
    }

    /// Opens or initializes `<dir>/schedules.json` with explicit `SchedulerConfig`.
    pub fn open_with_config(dir: impl AsRef<Path>, config: SchedulerConfig) -> Result<Self> {
        let dir = dir.as_ref();
        crate::store::private_dir(dir)?;
        let canonical = dir.canonicalize()?;
        let path = canonical.join(STORE_FILENAME);

        let mut data: StoreData = match File::open(&path) {
            Ok(file) => serde_json::from_reader(file.take(MAX_STORE_BYTES as u64))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StoreData::default(),
            Err(e) => return Err(e.into()),
        };

        if data.version != STORE_VERSION {
            return Err(SchedulerError::UnsupportedVersion(data.version).into());
        }

        let mut max_id = 0u64;
        for job in &mut data.jobs {
            job.schedule
                .validate()
                .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
            // Live execution flags never survive a process restart.
            job.running = false;
            max_id = max_id.max(job.id);
        }
        data.next_id = data.next_id.max(max_id.saturating_add(1)).max(1);
        data.manual_seq = data.manual_seq.max(1);

        Ok(Self {
            dir: canonical,
            path,
            config,
            data,
            last_error: None,
        })
    }

    /// Directory owning this scheduler's JSON store.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Full file location of `schedules.json`.
    pub fn store_path(&self) -> &Path {
        &self.path
    }

    /// Active configuration.
    pub fn config(&self) -> SchedulerConfig {
        self.config
    }

    /// Updates the default UTC offset (in seconds) for future cron computations and formatting.
    pub fn set_utc_offset(&mut self, utc_offset_secs: i32) {
        self.config.utc_offset_secs = utc_offset_secs;
    }

    /// Most recent persistence error encountered by non-throwing `poll_due`, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// All persisted jobs in creation order.
    pub fn list_jobs(&self) -> &[ScheduledJob] {
        &self.data.jobs
    }

    /// Active jobs currently armed for future execution.
    pub fn active_jobs(&self) -> Vec<&ScheduledJob> {
        self.data
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Active)
            .collect()
    }

    /// Looks up a job by its stable ID.
    pub fn get_job(&self, id: u64) -> Option<&ScheduledJob> {
        self.data.jobs.iter().find(|j| j.id == id)
    }

    /// Last job ID created, inspected, or modified (used to resolve deictic `"that one"`).
    pub fn last_referenced_id(&self) -> Option<u64> {
        self.data.last_referenced_id
    }

    /// Creates and atomically persists a new scheduled job using the scheduler's UTC offset.
    pub fn create_job(&mut self, input: NewJob, now_epoch_secs: u64) -> Result<ScheduledJob> {
        let default_off = self.config.utc_offset_secs;
        self.create_job_with_tz(input, now_epoch_secs, |_| default_off)
    }

    /// Creates and atomically persists a new scheduled job using a dynamic timezone offset resolver.
    pub fn create_job_with_tz<F>(
        &mut self,
        input: NewJob,
        now_epoch_secs: u64,
        offset_at: F,
    ) -> Result<ScheduledJob>
    where
        F: Fn(u64) -> i32,
    {
        let prompt = input.prompt.trim().to_owned();
        if prompt.is_empty() {
            return Err(SchedulerError::EmptyPrompt.into());
        }
        if crate::privacy::sensitive(&prompt) {
            return Err(SchedulerError::SensitiveContent.into());
        }
        let name = match input.name.as_deref().map(str::trim) {
            Some(n) if !n.is_empty() => {
                if crate::privacy::sensitive(n) {
                    return Err(SchedulerError::SensitiveContent.into());
                }
                n.to_owned()
            }
            _ => derive_job_name(&prompt),
        };
        if self.data.jobs.len() >= self.config.max_jobs {
            return Err(SchedulerError::StoreFull {
                max_jobs: self.config.max_jobs,
            }
            .into());
        }

        input
            .schedule
            .validate()
            .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;

        let schedule = match input.schedule {
            ScheduleSpec::Cron(expr) => {
                let parsed = CronExpr::parse(&expr)
                    .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
                ScheduleSpec::Cron(parsed.as_str().to_owned())
            }
            other => other,
        };

        let next_run = compute_initial_next_run(
            &schedule,
            now_epoch_secs,
            input.utc_offset_secs,
            &offset_at,
        )?;

        let id = self.data.next_id;
        let job = ScheduledJob {
            id,
            name,
            prompt,
            schedule,
            state: JobState::Active,
            missed_policy: input.missed_policy,
            destination: input.destination,
            cwd: input.cwd,
            utc_offset_secs: input.utc_offset_secs,
            created_at: now_epoch_secs,
            updated_at: now_epoch_secs,
            next_run_epoch: Some(next_run),
            last_run_epoch: None,
            last_fired_slot: None,
            run_count: 0,
            missed_count: 0,
            skip_if_running: input.skip_if_running,
            running: false,
            last_outcome: None,
            history: Vec::new(),
        };

        let backup = self.data.clone();
        self.data.next_id = self.data.next_id.saturating_add(1);
        self.data.last_referenced_id = Some(id);
        self.data.jobs.push(job.clone());
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(job)
    }

    /// Pauses an active job so it will not fire until resumed.
    pub fn pause_job(&mut self, id: u64, now_epoch_secs: u64) -> Result<ScheduledJob> {
        let backup = self.data.clone();
        let updated = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            match job.state {
                JobState::Active | JobState::Paused => {
                    job.state = JobState::Paused;
                    job.updated_at = now_epoch_secs;
                    job.clone()
                }
                state => {
                    return Err(SchedulerError::InvalidState {
                        id,
                        state,
                        action: "pause",
                    }
                    .into());
                }
            }
        };
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(updated)
    }

    /// Resumes a paused job and recomputes its next future run strictly after `now_epoch_secs`
    /// so pausing never produces a surprise offline catch-up burst.
    pub fn resume_job(&mut self, id: u64, now_epoch_secs: u64) -> Result<ScheduledJob> {
        let default_off = self.config.utc_offset_secs;
        self.resume_job_with_tz(id, now_epoch_secs, |_| default_off)
    }

    /// Offset-resolver variant of `resume_job`.
    pub fn resume_job_with_tz<F>(
        &mut self,
        id: u64,
        now_epoch_secs: u64,
        offset_at: F,
    ) -> Result<ScheduledJob>
    where
        F: Fn(u64) -> i32,
    {
        let backup = self.data.clone();
        let updated = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            match job.state {
                JobState::Paused | JobState::Active => {
                    let next = compute_initial_next_run(
                        &job.schedule,
                        now_epoch_secs,
                        job.utc_offset_secs,
                        &offset_at,
                    )?;
                    job.state = JobState::Active;
                    job.next_run_epoch = Some(next);
                    job.updated_at = now_epoch_secs;
                    job.clone()
                }
                state => {
                    return Err(SchedulerError::InvalidState {
                        id,
                        state,
                        action: "resume",
                    }
                    .into());
                }
            }
        };
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(updated)
    }

    /// Marks a job as `Cancelled` while retaining its record and run history.
    pub fn cancel_job(&mut self, id: u64, now_epoch_secs: u64) -> Result<ScheduledJob> {
        let backup = self.data.clone();
        let updated = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            job.state = JobState::Cancelled;
            job.next_run_epoch = None;
            job.running = false;
            job.updated_at = now_epoch_secs;
            job.last_outcome = Some(RunOutcome::Cancelled);
            job.clone()
        };
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(updated)
    }

    /// Permanently removes a job from the store.
    pub fn delete_job(&mut self, id: u64) -> Result<ScheduledJob> {
        let Some(pos) = self.data.jobs.iter().position(|j| j.id == id) else {
            return Err(SchedulerError::NotFound(id).into());
        };
        let backup = self.data.clone();
        let removed = self.data.jobs.remove(pos);
        if self.data.last_referenced_id == Some(id) {
            self.data.last_referenced_id = self.data.jobs.last().map(|j| j.id);
        }
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(removed)
    }

    /// Updates a job's schedule and recomputes its next future run.
    pub fn update_schedule(
        &mut self,
        id: u64,
        schedule: ScheduleSpec,
        now_epoch_secs: u64,
    ) -> Result<ScheduledJob> {
        let default_off = self.config.utc_offset_secs;
        self.update_schedule_with_tz(id, schedule, now_epoch_secs, |_| default_off)
    }

    /// Offset-resolver variant of `update_schedule`.
    pub fn update_schedule_with_tz<F>(
        &mut self,
        id: u64,
        schedule: ScheduleSpec,
        now_epoch_secs: u64,
        offset_at: F,
    ) -> Result<ScheduledJob>
    where
        F: Fn(u64) -> i32,
    {
        schedule
            .validate()
            .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
        let normalized = match schedule {
            ScheduleSpec::Cron(expr) => {
                let parsed = CronExpr::parse(&expr)
                    .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
                ScheduleSpec::Cron(parsed.as_str().to_owned())
            }
            other => other,
        };

        let backup = self.data.clone();
        let updated = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            if job.state == JobState::Cancelled {
                return Err(SchedulerError::InvalidState {
                    id,
                    state: job.state,
                    action: "reschedule",
                }
                .into());
            }
            let next = compute_initial_next_run(
                &normalized,
                now_epoch_secs,
                job.utc_offset_secs,
                &offset_at,
            )?;
            job.schedule = normalized;
            job.next_run_epoch = Some(next);
            if job.state == JobState::Completed {
                job.state = JobState::Active;
            }
            job.updated_at = now_epoch_secs;
            job.clone()
        };
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(updated)
    }

    /// Updates a job's offline catch-up policy (`Skip` or `CatchUpOnce`).
    pub fn set_missed_policy(
        &mut self,
        id: u64,
        policy: MissedPolicy,
        now_epoch_secs: u64,
    ) -> Result<ScheduledJob> {
        let backup = self.data.clone();
        let updated = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            job.missed_policy = policy;
            job.updated_at = now_epoch_secs;
            job.clone()
        };
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(updated)
    }

    /// Skips the single upcoming occurrence of an active job and advances `next_run_epoch`
    /// to the occurrence after it.
    pub fn skip_next_run(&mut self, id: u64, now_epoch_secs: u64) -> Result<ScheduledJob> {
        let default_off = self.config.utc_offset_secs;
        self.skip_next_run_with_tz(id, now_epoch_secs, |_| default_off)
    }

    /// Offset-resolver variant of `skip_next_run`.
    pub fn skip_next_run_with_tz<F>(
        &mut self,
        id: u64,
        now_epoch_secs: u64,
        offset_at: F,
    ) -> Result<ScheduledJob>
    where
        F: Fn(u64) -> i32,
    {
        let backup = self.data.clone();
        let max_hist = self.config.max_history_per_job;
        let updated = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            if job.state != JobState::Active {
                return Err(SchedulerError::InvalidState {
                    id,
                    state: job.state,
                    action: "skip the next run of",
                }
                .into());
            }
            let Some(skipped_slot) = job.next_run_epoch else {
                return Err(SchedulerError::InvalidState {
                    id,
                    state: job.state,
                    action: "skip the next run of",
                }
                .into());
            };

            let following = compute_next_after_slot(
                &job.schedule,
                skipped_slot.max(now_epoch_secs),
                job.utc_offset_secs,
                &offset_at,
            )?;

            job.last_fired_slot = Some(skipped_slot);
            job.next_run_epoch = following;
            if following.is_none() {
                job.state = JobState::Completed;
            }
            job.updated_at = now_epoch_secs;
            job.last_outcome = Some(RunOutcome::SkippedByUser);
            push_history(
                &mut job.history,
                RunRecord {
                    run_key: format!("job-{id}-skip-{skipped_slot}"),
                    trigger: TriggerKind::Scheduled,
                    scheduled_epoch: skipped_slot,
                    started_epoch: now_epoch_secs,
                    finished_epoch: Some(now_epoch_secs),
                    outcome: RunOutcome::SkippedByUser,
                },
                max_hist,
            );
            job.clone()
        };
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(updated)
    }

    /// Manually triggers a job right now without altering its regular future schedule cadence.
    pub fn run_now(&mut self, id: u64, now_epoch_secs: u64) -> Result<DueRun> {
        let backup = self.data.clone();
        let seq = self.data.manual_seq;
        let max_hist = self.config.max_history_per_job;

        let due = {
            let job = self
                .find_job_mut(id)
                .ok_or(SchedulerError::NotFound(id))?;
            if job.state == JobState::Cancelled {
                return Err(SchedulerError::InvalidState {
                    id,
                    state: job.state,
                    action: "run",
                }
                .into());
            }
            let run_key = format!("job-{id}-manual-{seq}");
            job.last_run_epoch = Some(now_epoch_secs);
            job.run_count = job.run_count.saturating_add(1);
            job.updated_at = now_epoch_secs;
            job.last_outcome = Some(RunOutcome::Dispatched);
            push_history(
                &mut job.history,
                RunRecord {
                    run_key: run_key.clone(),
                    trigger: TriggerKind::Manual,
                    scheduled_epoch: now_epoch_secs,
                    started_epoch: now_epoch_secs,
                    finished_epoch: None,
                    outcome: RunOutcome::Dispatched,
                },
                max_hist,
            );
            DueRun {
                job_id: job.id,
                job_name: job.name.clone(),
                prompt: job.prompt.clone(),
                run_key,
                trigger: TriggerKind::Manual,
                scheduled_epoch: now_epoch_secs,
                triggered_epoch: now_epoch_secs,
                missed_occurrences: 0,
                destination: job.destination.clone(),
                cwd: job.cwd.clone(),
            }
        };

        self.data.manual_seq = seq.saturating_add(1);
        self.data.last_referenced_id = Some(id);
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(due)
    }

    /// Non-blocking poll tick intended to be called inside `Harness::poll()`.
    ///
    /// - Performs zero disk I/O when no jobs are due.
    /// - Persists updated schedule state atomically before returning due runs.
    /// - If atomic persistence fails, rolls back in-memory mutations, records `last_error()`,
    ///   and returns an empty vector so unpersisted side effects are never dispatched.
    pub fn poll_due(&mut self, now_epoch_secs: u64) -> Vec<DueRun> {
        let default_off = self.config.utc_offset_secs;
        self.poll_due_with_tz(now_epoch_secs, |_| default_off)
    }

    /// Non-blocking poll tick with a dynamic timezone/DST offset resolver.
    pub fn poll_due_with_tz<F>(&mut self, now_epoch_secs: u64, offset_at: F) -> Vec<DueRun>
    where
        F: Fn(u64) -> i32,
    {
        match self.try_poll_due_with_tz(now_epoch_secs, offset_at) {
            Ok(runs) => {
                self.last_error = None;
                runs
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                Vec::new()
            }
        }
    }

    /// Fallible version of `poll_due` that returns persistence errors to the caller.
    pub fn try_poll_due(&mut self, now_epoch_secs: u64) -> Result<Vec<DueRun>> {
        let default_off = self.config.utc_offset_secs;
        self.try_poll_due_with_tz(now_epoch_secs, |_| default_off)
    }

    /// Fallible version of `poll_due_with_tz`.
    pub fn try_poll_due_with_tz<F>(
        &mut self,
        now_epoch_secs: u64,
        offset_at: F,
    ) -> Result<Vec<DueRun>>
    where
        F: Fn(u64) -> i32,
    {
        // Fast path: O(N) scan with zero allocations and zero disk I/O when nothing is due.
        let any_due = self.data.jobs.iter().any(|job| {
            job.state == JobState::Active
                && job
                    .next_run_epoch
                    .is_some_and(|next| now_epoch_secs >= next)
        });
        if !any_due {
            return Ok(Vec::new());
        }

        let backup = self.data.clone();
        let grace = self.config.miss_grace_secs;
        let max_hist = self.config.max_history_per_job;
        let mut due_runs = Vec::new();
        let mut dirty = false;

        for job in &mut self.data.jobs {
            if job.state != JobState::Active {
                continue;
            }
            let Some(scheduled) = job.next_run_epoch else {
                continue;
            };
            if now_epoch_secs < scheduled {
                continue;
            }

            dirty = true;

            // Duplicate / clock-rollback guard: never re-fire a slot that was already dispatched.
            if job.last_fired_slot == Some(scheduled) {
                let next = compute_next_after_slot(
                    &job.schedule,
                    scheduled.max(now_epoch_secs),
                    job.utc_offset_secs,
                    &offset_at,
                )?;
                job.next_run_epoch = next;
                if next.is_none() {
                    job.state = JobState::Completed;
                }
                job.updated_at = now_epoch_secs;
                continue;
            }

            let eval = evaluate_due_slots(
                &job.schedule,
                scheduled,
                now_epoch_secs,
                grace,
                job.utc_offset_secs,
                &offset_at,
            )?;

            // Also guard against `latest_due` matching a previously dispatched slot.
            if job.last_fired_slot == Some(eval.latest_due) {
                job.next_run_epoch = eval.next_after_now;
                if eval.next_after_now.is_none() {
                    job.state = JobState::Completed;
                }
                job.updated_at = now_epoch_secs;
                continue;
            }

            let earlier_missed = eval.elapsed_slots.saturating_sub(1);

            if eval.is_on_time {
                job.missed_count = job.missed_count.saturating_add(earlier_missed);
                dispatch_or_skip_overlap(
                    job,
                    eval.latest_due,
                    now_epoch_secs,
                    TriggerKind::Scheduled,
                    earlier_missed,
                    eval.next_after_now,
                    max_hist,
                    &mut due_runs,
                );
            } else {
                job.missed_count = job.missed_count.saturating_add(eval.elapsed_slots);
                match job.missed_policy {
                    MissedPolicy::Skip => {
                        job.last_fired_slot = Some(eval.latest_due);
                        job.next_run_epoch = eval.next_after_now;
                        if eval.next_after_now.is_none() {
                            job.state = JobState::Completed;
                        }
                        job.updated_at = now_epoch_secs;
                        job.last_outcome = Some(RunOutcome::SkippedMissed);
                        push_history(
                            &mut job.history,
                            RunRecord {
                                run_key: format!("job-{}-missed-{}", job.id, eval.latest_due),
                                trigger: TriggerKind::Scheduled,
                                scheduled_epoch: eval.latest_due,
                                started_epoch: now_epoch_secs,
                                finished_epoch: Some(now_epoch_secs),
                                outcome: RunOutcome::SkippedMissed,
                            },
                            max_hist,
                        );
                    }
                    MissedPolicy::CatchUpOnce => {
                        dispatch_or_skip_overlap(
                            job,
                            eval.latest_due,
                            now_epoch_secs,
                            TriggerKind::CatchUp,
                            eval.elapsed_slots,
                            eval.next_after_now,
                            max_hist,
                            &mut due_runs,
                        );
                    }
                }
            }
        }

        if dirty {
            self.data.high_water_epoch = self.data.high_water_epoch.max(now_epoch_secs);
            if let Err(err) = self.save() {
                self.data = backup;
                return Err(err);
            }
        }

        Ok(due_runs)
    }

    /// Marks a dispatched run as actively executing (enabling overlap prevention when
    /// `job.skip_if_running` is true).
    pub fn mark_running(&mut self, job_id: u64, run_key: &str, now_epoch_secs: u64) -> Result<()> {
        let job = self
            .find_job_mut(job_id)
            .ok_or(SchedulerError::NotFound(job_id))?;
        job.running = true;
        job.updated_at = now_epoch_secs;
        if let Some(rec) = job.history.iter_mut().rev().find(|r| r.run_key == run_key) {
            rec.outcome = RunOutcome::Dispatched;
        }
        Ok(())
    }

    /// Records the completion outcome of a dispatched run and persists it atomically.
    pub fn record_outcome(
        &mut self,
        job_id: u64,
        run_key: &str,
        outcome: RunOutcome,
        finished_epoch_secs: u64,
    ) -> Result<()> {
        let backup = self.data.clone();
        {
            let job = self
                .find_job_mut(job_id)
                .ok_or(SchedulerError::NotFound(job_id))?;
            job.running = false;
            job.updated_at = finished_epoch_secs;
            job.last_outcome = Some(outcome.clone());
            if let Some(rec) = job.history.iter_mut().rev().find(|r| r.run_key == run_key) {
                rec.outcome = outcome;
                rec.finished_epoch = Some(finished_epoch_secs);
            }
        }
        if let Err(err) = self.save() {
            self.data = backup;
            return Err(err);
        }
        Ok(())
    }

    /// Computes up to `count` upcoming UTC epoch timestamps for a job strictly after `after_epoch_secs`.
    pub fn next_occurrences(
        &self,
        id: u64,
        count: usize,
        after_epoch_secs: u64,
    ) -> Result<Vec<u64>> {
        let default_off = self.config.utc_offset_secs;
        self.next_occurrences_with_tz(id, count, after_epoch_secs, |_| default_off)
    }

    /// Offset-resolver variant of `next_occurrences`.
    pub fn next_occurrences_with_tz<F>(
        &self,
        id: u64,
        count: usize,
        after_epoch_secs: u64,
        offset_at: F,
    ) -> Result<Vec<u64>>
    where
        F: Fn(u64) -> i32,
    {
        let job = self.get_job(id).ok_or(SchedulerError::NotFound(id))?;
        if count == 0 || matches!(job.state, JobState::Completed | JobState::Cancelled) {
            return Ok(Vec::new());
        }
        let capped = count.min(64);
        match &job.schedule {
            ScheduleSpec::OneShotEpoch(target) => {
                if *target > after_epoch_secs {
                    Ok(vec![*target])
                } else {
                    Ok(Vec::new())
                }
            }
            ScheduleSpec::IntervalSecs(step) => {
                let mut out = Vec::with_capacity(capped);
                let mut next = match job.next_run_epoch {
                    Some(n) if n > after_epoch_secs => n,
                    _ => match after_epoch_secs.checked_add(*step) {
                        Some(n) => n,
                        None => return Ok(Vec::new()),
                    },
                };
                for _ in 0..capped {
                    out.push(next);
                    match next.checked_add(*step) {
                        Some(n) => next = n,
                        None => break,
                    }
                }
                Ok(out)
            }
            ScheduleSpec::Cron(expr) => {
                let cron = CronExpr::parse(expr)
                    .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
                let out = if let Some(fixed) = job.utc_offset_secs {
                    cron.next_n_after_with_offset(after_epoch_secs, capped, fixed)
                } else {
                    cron.next_n_after_with_tz(after_epoch_secs, capped, offset_at)
                };
                Ok(out)
            }
        }
    }

    /// Resolves a voice `JobRef` against the current job list.
    pub fn resolve_target(&self, target: &JobRef) -> std::result::Result<Vec<u64>, SchedulerError> {
        match target {
            JobRef::Id(id) => {
                if self.get_job(*id).is_some() {
                    Ok(vec![*id])
                } else {
                    Err(SchedulerError::NotFound(*id))
                }
            }
            JobRef::LastReferenced => match self.data.last_referenced_id {
                Some(id) if self.get_job(id).is_some() => Ok(vec![id]),
                _ if self.data.jobs.len() == 1 => Ok(vec![self.data.jobs[0].id]),
                _ => Err(SchedulerError::NoLastReferenced),
            },
            JobRef::All => Ok(self.data.jobs.iter().map(|j| j.id).collect()),
            JobRef::Name(query) => {
                let q = query.trim().to_ascii_lowercase();
                if q.is_empty() {
                    return Err(SchedulerError::NoMatchingJob(query.clone()));
                }
                // 1. Exact case-insensitive name match.
                let exact: Vec<u64> = self
                    .data
                    .jobs
                    .iter()
                    .filter(|j| j.name.to_ascii_lowercase() == q)
                    .map(|j| j.id)
                    .collect();
                if exact.len() == 1 {
                    return Ok(exact);
                }
                // 2. Substring match on job name or prompt.
                let partial: Vec<(u64, String)> = self
                    .data
                    .jobs
                    .iter()
                    .filter(|j| {
                        j.name.to_ascii_lowercase().contains(&q)
                            || j.prompt.to_ascii_lowercase().contains(&q)
                    })
                    .map(|j| (j.id, j.name.clone()))
                    .collect();
                match partial.len() {
                    0 => Err(SchedulerError::NoMatchingJob(query.clone())),
                    1 => Ok(vec![partial[0].0]),
                    _ => Err(SchedulerError::AmbiguousTarget {
                        query: query.clone(),
                        matches: partial,
                    }),
                }
            }
        }
    }

    /// Executes a parsed `VoiceCommand` and returns a voice-ready summary and affected entities.
    pub fn execute_voice_command(
        &mut self,
        cmd: VoiceCommand,
        now_epoch_secs: u64,
    ) -> Result<VoiceActionResult> {
        let default_off = self.config.utc_offset_secs;
        match cmd {
            VoiceCommand::Create {
                name,
                prompt,
                schedule,
                missed_policy,
            } => {
                let mut input = NewJob::new(prompt, schedule);
                if let Some(name) = name {
                    input = input.with_name(name);
                }
                if let Some(policy) = missed_policy {
                    input = input.with_missed_policy(policy);
                }
                let job = self.create_job(input, now_epoch_secs)?;
                let next_str = job
                    .next_run_epoch
                    .map(|e| DateTime::from_epoch_secs(e, default_off).format_spoken())
                    .unwrap_or_else(|| "none".into());
                let spoken = format!(
                    "Scheduled job #{} ({}): {}. Next run: {}.",
                    job.id,
                    job.name,
                    job.schedule.describe(default_off),
                    next_str
                );
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: vec![job],
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::List => {
                let spoken = self.format_schedule_list();
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: self.data.jobs.clone(),
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::Inspect { target, next_count } => {
                let ids = self.resolve_target(&target)?;
                let id = ids[0];
                self.data.last_referenced_id = Some(id);
                let job = self
                    .get_job(id)
                    .ok_or(SchedulerError::NotFound(id))?
                    .clone();
                let upcoming = self.next_occurrences(id, next_count, now_epoch_secs)?;
                let off = job.utc_offset_secs.unwrap_or(default_off);
                let times: Vec<String> = upcoming
                    .iter()
                    .map(|&e| DateTime::from_epoch_secs(e, off).format_spoken())
                    .collect();
                let summary = self.format_job_summary(&job);
                let spoken = if times.is_empty() {
                    summary
                } else {
                    format!("{summary} Upcoming: {}.", times.join(", "))
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: vec![job],
                    triggered_runs: Vec::new(),
                    upcoming_epochs: upcoming,
                })
            }
            VoiceCommand::Pause { target } => {
                let ids = self.resolve_target(&target)?;
                let mut affected = Vec::new();
                for id in ids {
                    if let Some(j) = self.get_job(id)
                        && matches!(j.state, JobState::Completed | JobState::Cancelled)
                        && matches!(target, JobRef::All)
                    {
                        continue;
                    }
                    affected.push(self.pause_job(id, now_epoch_secs)?);
                }
                let spoken = match affected.len() {
                    0 => "There are no active scheduled jobs to pause.".into(),
                    1 => format!("Paused scheduled job #{} ({}).", affected[0].id, affected[0].name),
                    n => format!("Paused {n} scheduled jobs."),
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: affected,
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::Resume { target } => {
                let ids = self.resolve_target(&target)?;
                let mut affected = Vec::new();
                for id in ids {
                    if let Some(j) = self.get_job(id)
                        && matches!(j.state, JobState::Completed | JobState::Cancelled)
                        && matches!(target, JobRef::All)
                    {
                        continue;
                    }
                    affected.push(self.resume_job(id, now_epoch_secs)?);
                }
                let spoken = match affected.len() {
                    0 => "There are no paused scheduled jobs to resume.".into(),
                    1 => {
                        let next_str = affected[0]
                            .next_run_epoch
                            .map(|e| {
                                DateTime::from_epoch_secs(
                                    e,
                                    affected[0].utc_offset_secs.unwrap_or(default_off),
                                )
                                .format_spoken()
                            })
                            .unwrap_or_else(|| "none".into());
                        format!(
                            "Resumed scheduled job #{} ({}). Next run: {}.",
                            affected[0].id, affected[0].name, next_str
                        )
                    }
                    n => format!("Resumed {n} scheduled jobs."),
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: affected,
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::Delete { target } => {
                let ids = self.resolve_target(&target)?;
                let mut affected = Vec::new();
                for id in ids {
                    affected.push(self.delete_job(id)?);
                }
                let spoken = match affected.len() {
                    0 => "There are no scheduled jobs to delete.".into(),
                    1 => format!("Deleted scheduled job #{} ({}).", affected[0].id, affected[0].name),
                    n => format!("Deleted {n} scheduled jobs."),
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: affected,
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::RunNow { target } => {
                let ids = self.resolve_target(&target)?;
                let mut runs = Vec::new();
                let mut affected = Vec::new();
                for id in ids {
                    let run = self.run_now(id, now_epoch_secs)?;
                    if let Some(job) = self.get_job(id) {
                        affected.push(job.clone());
                    }
                    runs.push(run);
                }
                let spoken = match runs.len() {
                    0 => "No scheduled job to run.".into(),
                    1 => format!("Running scheduled job #{} ({}) now.", runs[0].job_id, runs[0].job_name),
                    n => format!("Running {n} scheduled jobs now."),
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: affected,
                    triggered_runs: runs,
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::SkipNext { target } => {
                let ids = self.resolve_target(&target)?;
                let id = ids[0];
                let job = self.skip_next_run(id, now_epoch_secs)?;
                let off = job.utc_offset_secs.unwrap_or(default_off);
                let spoken = match job.next_run_epoch {
                    Some(e) => format!(
                        "Skipped the next run of job #{} ({}). Following run: {}.",
                        job.id,
                        job.name,
                        DateTime::from_epoch_secs(e, off).format_spoken()
                    ),
                    None => format!(
                        "Skipped the remaining run of one-shot job #{} ({}).",
                        job.id, job.name
                    ),
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: vec![job],
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::Reschedule { target, schedule } => {
                let ids = self.resolve_target(&target)?;
                let id = ids[0];
                let job = self.update_schedule(id, schedule, now_epoch_secs)?;
                let off = job.utc_offset_secs.unwrap_or(default_off);
                let next_str = job
                    .next_run_epoch
                    .map(|e| DateTime::from_epoch_secs(e, off).format_spoken())
                    .unwrap_or_else(|| "none".into());
                let spoken = format!(
                    "Rescheduled job #{} ({}) to {}. Next run: {}.",
                    job.id,
                    job.name,
                    job.schedule.describe(off),
                    next_str
                );
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: vec![job],
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
            VoiceCommand::SetMissedPolicy { target, policy } => {
                let ids = self.resolve_target(&target)?;
                let mut affected = Vec::new();
                for id in ids {
                    affected.push(self.set_missed_policy(id, policy, now_epoch_secs)?);
                }
                let policy_label = match policy {
                    MissedPolicy::Skip => "skip missed runs",
                    MissedPolicy::CatchUpOnce => "catch up once after missed runs",
                };
                let spoken = match affected.len() {
                    0 => "No scheduled jobs updated.".into(),
                    1 => format!(
                        "Updated job #{} ({}) to {policy_label}.",
                        affected[0].id, affected[0].name
                    ),
                    n => format!("Updated {n} scheduled jobs to {policy_label}."),
                };
                Ok(VoiceActionResult {
                    spoken,
                    affected_jobs: affected,
                    triggered_runs: Vec::new(),
                    upcoming_epochs: Vec::new(),
                })
            }
        }
    }

    /// Formats a concise voice summary of a single job (state, next run, destination, last outcome).
    pub fn format_job_summary(&self, job: &ScheduledJob) -> String {
        let off = job.utc_offset_secs.unwrap_or(self.config.utc_offset_secs);
        let state = match job.state {
            JobState::Active => "active",
            JobState::Paused => "paused",
            JobState::Completed => "completed",
            JobState::Cancelled => "cancelled",
        };
        let next = match (job.state, job.next_run_epoch) {
            (JobState::Active, Some(epoch)) => {
                format!("next {}", DateTime::from_epoch_secs(epoch, off).format_spoken())
            }
            (JobState::Paused, _) => "paused".into(),
            _ => "no upcoming run".into(),
        };
        let mut parts = vec![format!(
            "Job #{} ({}, {state}): {}, {next}",
            job.id,
            job.name,
            job.schedule.describe(off)
        )];
        if let Some(dest) = &job.destination {
            parts.push(format!("destination {dest}"));
        }
        if let Some(outcome) = &job.last_outcome {
            parts.push(format!("last outcome: {}", outcome.label()));
        }
        format!("{}.", parts.join("; "))
    }

    /// Formats a voice summary of all scheduled jobs.
    pub fn format_schedule_list(&self) -> String {
        if self.data.jobs.is_empty() {
            return "No scheduled jobs.".into();
        }
        let lines: Vec<String> = self
            .data
            .jobs
            .iter()
            .map(|j| self.format_job_summary(j))
            .collect();
        lines.join(" ")
    }

    fn find_job_mut(&mut self, id: u64) -> Option<&mut ScheduledJob> {
        self.data.jobs.iter_mut().find(|j| j.id == id)
    }

    fn save(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.data)?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(SchedulerError::StoreTooLarge.into());
        }
        crate::store::atomic_write(&self.path, &bytes)
    }
}

struct DueEval {
    latest_due: u64,
    elapsed_slots: u64,
    next_after_now: Option<u64>,
    is_on_time: bool,
}

fn evaluate_due_slots<F>(
    schedule: &ScheduleSpec,
    scheduled: u64,
    now_epoch_secs: u64,
    miss_grace_secs: u64,
    job_utc_offset: Option<i32>,
    offset_at: &F,
) -> Result<DueEval>
where
    F: Fn(u64) -> i32,
{
    match schedule {
        ScheduleSpec::OneShotEpoch(_) => Ok(DueEval {
            latest_due: scheduled,
            elapsed_slots: 1,
            next_after_now: None,
            is_on_time: now_epoch_secs.saturating_sub(scheduled) <= miss_grace_secs,
        }),
        ScheduleSpec::IntervalSecs(step) => {
            let step = (*step).max(1);
            let delta = now_epoch_secs.saturating_sub(scheduled);
            let steps_elapsed = delta / step;
            let elapsed_slots = steps_elapsed.saturating_add(1);
            let latest_due = scheduled.saturating_add(steps_elapsed.saturating_mul(step));
            let next_after_now = latest_due.checked_add(step);
            let effective_grace = miss_grace_secs.min(step.saturating_sub(1));
            let is_on_time = now_epoch_secs.saturating_sub(latest_due) <= effective_grace;
            Ok(DueEval {
                latest_due,
                elapsed_slots,
                next_after_now,
                is_on_time,
            })
        }
        ScheduleSpec::Cron(expr) => {
            let cron = CronExpr::parse(expr)
                .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
            let tz = |e: u64| job_utc_offset.unwrap_or_else(|| offset_at(e));

            let mut latest_due = scheduled;
            let mut elapsed_slots = 1u64;
            let mut next_after_now = cron.next_after_with_tz(latest_due, tz);

            // Walk forward across elapsed occurrences up to a bounded step count.
            while let Some(next_slot) = next_after_now {
                if next_slot > now_epoch_secs {
                    break;
                }
                latest_due = next_slot;
                elapsed_slots = elapsed_slots.saturating_add(1);
                if elapsed_slots >= MAX_CRON_COUNT_WALK {
                    // Long offline outage on a frequent cron: jump directly near `now_epoch_secs`.
                    let probe_start = now_epoch_secs.saturating_sub(miss_grace_secs.saturating_add(60));
                    let mut cursor = probe_start;
                    while let Some(candidate) = cron.next_after_with_tz(cursor, tz) {
                        if candidate > now_epoch_secs {
                            next_after_now = Some(candidate);
                            break;
                        }
                        if candidate > latest_due {
                            latest_due = candidate;
                            elapsed_slots = elapsed_slots.saturating_add(1);
                        }
                        cursor = candidate;
                        next_after_now = cron.next_after_with_tz(cursor, tz);
                    }
                    if next_after_now.is_some_and(|n| n <= now_epoch_secs) {
                        next_after_now = cron.next_after_with_tz(now_epoch_secs, tz);
                    }
                    break;
                }
                next_after_now = cron.next_after_with_tz(latest_due, tz);
            }

            let is_on_time = now_epoch_secs.saturating_sub(latest_due) <= miss_grace_secs;
            Ok(DueEval {
                latest_due,
                elapsed_slots,
                next_after_now,
                is_on_time,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_or_skip_overlap(
    job: &mut ScheduledJob,
    slot_epoch: u64,
    now_epoch_secs: u64,
    trigger: TriggerKind,
    missed_occurrences: u64,
    next_after_now: Option<u64>,
    max_hist: usize,
    due_runs: &mut Vec<DueRun>,
) {
    job.last_fired_slot = Some(slot_epoch);
    job.next_run_epoch = next_after_now;
    if next_after_now.is_none() {
        job.state = JobState::Completed;
    }
    job.updated_at = now_epoch_secs;

    if job.skip_if_running && job.running {
        job.last_outcome = Some(RunOutcome::SkippedOverlap);
        push_history(
            &mut job.history,
            RunRecord {
                run_key: format!("job-{}-overlap-{slot_epoch}", job.id),
                trigger,
                scheduled_epoch: slot_epoch,
                started_epoch: now_epoch_secs,
                finished_epoch: Some(now_epoch_secs),
                outcome: RunOutcome::SkippedOverlap,
            },
            max_hist,
        );
        return;
    }

    let run_key = format!("job-{}-slot-{slot_epoch}", job.id);
    job.last_run_epoch = Some(now_epoch_secs);
    job.run_count = job.run_count.saturating_add(1);
    job.last_outcome = Some(RunOutcome::Dispatched);
    push_history(
        &mut job.history,
        RunRecord {
            run_key: run_key.clone(),
            trigger,
            scheduled_epoch: slot_epoch,
            started_epoch: now_epoch_secs,
            finished_epoch: None,
            outcome: RunOutcome::Dispatched,
        },
        max_hist,
    );

    due_runs.push(DueRun {
        job_id: job.id,
        job_name: job.name.clone(),
        prompt: job.prompt.clone(),
        run_key,
        trigger,
        scheduled_epoch: slot_epoch,
        triggered_epoch: now_epoch_secs,
        missed_occurrences,
        destination: job.destination.clone(),
        cwd: job.cwd.clone(),
    });
}

fn compute_initial_next_run<F>(
    schedule: &ScheduleSpec,
    now_epoch_secs: u64,
    job_utc_offset: Option<i32>,
    offset_at: &F,
) -> Result<u64>
where
    F: Fn(u64) -> i32,
{
    match schedule {
        ScheduleSpec::OneShotEpoch(target) => {
            if *target < now_epoch_secs {
                return Err(SchedulerError::ScheduleInPast.into());
            }
            Ok(*target)
        }
        ScheduleSpec::IntervalSecs(step) => now_epoch_secs
            .checked_add(*step)
            .ok_or_else(|| SchedulerError::InvalidSchedule("interval timestamp overflow".into()).into()),
        ScheduleSpec::Cron(expr) => {
            let cron = CronExpr::parse(expr)
                .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
            let next = if let Some(fixed) = job_utc_offset {
                cron.next_after_with_offset(now_epoch_secs, fixed)
            } else {
                cron.next_after_with_tz(now_epoch_secs, offset_at)
            };
            next.ok_or_else(|| {
                SchedulerError::InvalidSchedule("cron expression has no future match".into()).into()
            })
        }
    }
}

fn compute_next_after_slot<F>(
    schedule: &ScheduleSpec,
    after_epoch_secs: u64,
    job_utc_offset: Option<i32>,
    offset_at: &F,
) -> Result<Option<u64>>
where
    F: Fn(u64) -> i32,
{
    match schedule {
        ScheduleSpec::OneShotEpoch(_) => Ok(None),
        ScheduleSpec::IntervalSecs(step) => Ok(after_epoch_secs.checked_add(*step)),
        ScheduleSpec::Cron(expr) => {
            let cron = CronExpr::parse(expr)
                .map_err(|e| SchedulerError::InvalidSchedule(e.to_string()))?;
            let next = if let Some(fixed) = job_utc_offset {
                cron.next_after_with_offset(after_epoch_secs, fixed)
            } else {
                cron.next_after_with_tz(after_epoch_secs, offset_at)
            };
            Ok(next)
        }
    }
}

fn push_history(history: &mut Vec<RunRecord>, record: RunRecord, max_len: usize) {
    if max_len == 0 {
        return;
    }
    history.push(record);
    if history.len() > max_len {
        let excess = history.len() - max_len;
        history.drain(..excess);
    }
}

fn derive_job_name(prompt: &str) -> String {
    let cleaned: String = prompt
        .chars()
        .map(|c| if c.is_control() || c.is_whitespace() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in collapsed.chars().take(48) {
        out.push(ch);
    }
    out.trim().to_owned()
}
