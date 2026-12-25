//! Natural-language schedule parser and voice command router for scheduled jobs.
//! Converts spoken phrases like `"every morning at 8am"`, `"every 30 minutes"`,
//! `"every weekday at 9am"`, `"daily at noon"`, and `"in 15 minutes"` into typed
//! `ScheduleSpec` values without external crates.

use super::MissedPolicy;
use super::cron::{CronError, CronExpr, DateTime, days_from_civil};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Typed schedule specification persisted with a scheduled job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ScheduleSpec {
    /// Standard 5-field cron expression evaluated on local wall-clock time.
    Cron(String),
    /// Fixed interval in seconds evaluated on Unix epoch time (must be `>= 1`).
    IntervalSecs(u64),
    /// Single-shot execution at an exact Unix epoch timestamp in seconds.
    OneShotEpoch(u64),
}

impl ScheduleSpec {
    /// Validates and constructs a `ScheduleSpec::Cron` from a 5-field expression or `@`-alias.
    pub fn cron(expr: &str) -> Result<Self, CronError> {
        let parsed = CronExpr::parse(expr)?;
        Ok(Self::Cron(parsed.as_str().to_owned()))
    }

    /// Parses the inner cron expression when `self` is `ScheduleSpec::Cron`.
    pub fn as_cron(&self) -> Result<Option<CronExpr>, CronError> {
        match self {
            Self::Cron(expr) => Ok(Some(CronExpr::parse(expr)?)),
            _ => Ok(None),
        }
    }

    /// Validates that the schedule specification is well-formed.
    pub fn validate(&self) -> Result<(), ParseError> {
        match self {
            Self::Cron(expr) => {
                CronExpr::parse(expr).map_err(|e| ParseError::InvalidCron(e.to_string()))?;
                Ok(())
            }
            Self::IntervalSecs(0) => Err(ParseError::ZeroDuration),
            Self::IntervalSecs(_) | Self::OneShotEpoch(_) => Ok(()),
        }
    }

    /// Concise human- and voice-friendly description of this schedule.
    pub fn describe(&self, utc_offset_secs: i32) -> String {
        match self {
            Self::Cron(expr) => format!("cron `{expr}`"),
            Self::IntervalSecs(secs) => format_interval_spoken(*secs),
            Self::OneShotEpoch(epoch) => {
                format!("once at {}", DateTime::from_epoch_secs(*epoch, utc_offset_secs).format_spoken())
            }
        }
    }
}

/// Errors produced while parsing a natural-language schedule phrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    Unrecognized(String),
    InvalidTime(String),
    ZeroDuration,
    DurationOverflow,
    TimeAlreadyPassed,
    InvalidCron(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Schedule phrase is empty"),
            Self::Unrecognized(s) => write!(f, "Could not parse schedule `{s}`"),
            Self::InvalidTime(s) => write!(f, "Invalid time of day `{s}`"),
            Self::ZeroDuration => f.write_str("Schedule duration must be greater than zero"),
            Self::DurationOverflow => f.write_str("Schedule duration overflows supported range"),
            Self::TimeAlreadyPassed => f.write_str("Requested one-shot time today has already passed"),
            Self::InvalidCron(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ParseError {}

/// Target selector for voice management commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobRef {
    /// Explicit numeric job ID (e.g., `"job 3"`).
    Id(u64),
    /// Spoken job name or prompt fragment (e.g., `"morning briefing"`).
    Name(String),
    /// Deictic reference such as `"that one"` or `"it"`, resolved against last referenced job.
    LastReferenced,
    /// Explicit `"all scheduled jobs"` or `"scheduled work"`.
    All,
}

/// Structured voice command parsed from a spoken user utterance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceCommand {
    Create {
        name: Option<String>,
        prompt: String,
        schedule: ScheduleSpec,
        missed_policy: Option<MissedPolicy>,
    },
    List,
    Inspect {
        target: JobRef,
        next_count: usize,
    },
    Pause {
        target: JobRef,
    },
    Resume {
        target: JobRef,
    },
    Delete {
        target: JobRef,
    },
    RunNow {
        target: JobRef,
    },
    SkipNext {
        target: JobRef,
    },
    Reschedule {
        target: JobRef,
        schedule: ScheduleSpec,
    },
    SetMissedPolicy {
        target: JobRef,
        policy: MissedPolicy,
    },
}

/// Parses a natural-language schedule phrase using UTC (`utc_offset_secs = 0`).
pub fn parse_natural_schedule(
    input: &str,
    now_epoch_secs: u64,
) -> Result<ScheduleSpec, ParseError> {
    parse_natural_schedule_with_offset(input, now_epoch_secs, 0)
}

/// Parses a natural-language schedule phrase using `utc_offset_secs` for relative
/// wall-clock expressions like `"tomorrow at 9am"` or `"today at 5pm"`.
pub fn parse_natural_schedule_with_offset(
    input: &str,
    now_epoch_secs: u64,
    utc_offset_secs: i32,
) -> Result<ScheduleSpec, ParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ParseError::Empty);
    }

    // 1. Direct 5-field cron or `@daily`/`@hourly`/etc. passthrough.
    if let Ok(cron) = CronExpr::parse(trimmed) {
        return Ok(ScheduleSpec::Cron(cron.as_str().to_owned()));
    }

    let cleaned = normalize_schedule_phrase(trimmed);
    if cleaned.is_empty() {
        return Err(ParseError::Empty);
    }
    let words: Vec<&str> = cleaned.split_whitespace().collect();

    // 2. Relative one-shot: "in <duration>" (e.g., "in 15 minutes", "in 2 hours").
    if words.first() == Some(&"in") && words.len() >= 2 {
        let secs = parse_duration_words(&words[1..])?;
        let target = now_epoch_secs
            .checked_add(secs)
            .ok_or(ParseError::DurationOverflow)?;
        return Ok(ScheduleSpec::OneShotEpoch(target));
    }

    // 3. Relative calendar one-shot: "tomorrow ...", "today ...", "tonight ...", "at <time>".
    if let Some(spec) = parse_relative_wall_clock(&words, now_epoch_secs, utc_offset_secs)? {
        return Ok(spec);
    }

    // 4. Recurring shorthand: "hourly", "daily", "weekly", "monthly", "weekdays ...", "weekends ...".
    if let Some(spec) = parse_shorthand_recurring(&words)? {
        return Ok(spec);
    }

    // 5. "every ..." patterns (intervals, parts of day, weekdays, named days, monthly).
    if words.first() == Some(&"every") && words.len() >= 2 {
        if let Some(spec) = parse_every_phrase(&words[1..])? {
            return Ok(spec);
        }
    }

    // 6. "everyday ..." (single-word variant of "every day ...").
    if words.first() == Some(&"everyday") {
        let mut expanded = vec!["day"];
        expanded.extend_from_slice(&words[1..]);
        if let Some(spec) = parse_every_phrase(&expanded)? {
            return Ok(spec);
        }
    }

    // 7. Plural weekday shorthand: "mondays at 10am", "on fridays at 4pm", "on the 15th of every month at 10am".
    if let Some(spec) = parse_named_days_or_monthly(&words)? {
        return Ok(spec);
    }

    Err(ParseError::Unrecognized(trimmed.to_owned()))
}

/// Parses a standalone voice utterance into a `VoiceCommand` (UTC offset 0).
/// Safe to invoke on general transcripts: ordinary conversation returns `None`.
pub fn parse_voice_command(utterance: &str, now_epoch_secs: u64) -> Option<VoiceCommand> {
    parse_voice_command_impl(utterance, now_epoch_secs, 0, false)
}

/// Parses a standalone voice utterance into a `VoiceCommand` using `utc_offset_secs`.
pub fn parse_voice_command_with_offset(
    utterance: &str,
    now_epoch_secs: u64,
    utc_offset_secs: i32,
) -> Option<VoiceCommand> {
    parse_voice_command_impl(utterance, now_epoch_secs, utc_offset_secs, false)
}

/// Contextual superset of `parse_voice_command` for when the scheduler view or a recent
/// scheduled-job turn is active (also recognizes deictic forms like `"pause that one"` and
/// `"read the next three times"`).
pub fn parse_contextual_voice_command(
    utterance: &str,
    now_epoch_secs: u64,
) -> Option<VoiceCommand> {
    parse_voice_command_impl(utterance, now_epoch_secs, 0, true)
}

/// Offset-aware contextual voice command parser.
pub fn parse_contextual_voice_command_with_offset(
    utterance: &str,
    now_epoch_secs: u64,
    utc_offset_secs: i32,
) -> Option<VoiceCommand> {
    parse_voice_command_impl(utterance, now_epoch_secs, utc_offset_secs, true)
}

fn parse_voice_command_impl(
    utterance: &str,
    now_epoch_secs: u64,
    utc_offset_secs: i32,
    contextual: bool,
) -> Option<VoiceCommand> {
    let stripped = strip_wake_and_politeness(utterance.trim());
    let raw = stripped.trim_end_matches(['.', '!', '?']).trim();
    if raw.is_empty() {
        return None;
    }
    let lower = normalize_voice_lower(raw);

    // 1. List scheduled jobs.
    if is_list_command(&lower) {
        return Some(VoiceCommand::List);
    }

    // 2. Skip next run.
    if let Some(cmd) = parse_skip_next(&lower, raw, contextual) {
        return Some(cmd);
    }

    // 3. Inspect / next run times.
    if let Some(cmd) = parse_inspect_command(&lower, raw, contextual) {
        return Some(cmd);
    }

    // 4. Update missed-run policy.
    if let Some(cmd) = parse_missed_policy_command(&lower, raw, contextual) {
        return Some(cmd);
    }

    // 5. Reschedule existing job.
    if let Some(cmd) = parse_reschedule_command(raw, now_epoch_secs, utc_offset_secs, contextual) {
        return Some(cmd);
    }

    // 6. Pause / Resume / Delete / Run Now.
    if let Some(cmd) = parse_lifecycle_command(&lower, raw, contextual) {
        return Some(cmd);
    }

    // 7. Create / Schedule new job.
    parse_create_command(raw, now_epoch_secs, utc_offset_secs)
}

fn is_list_command(lower: &str) -> bool {
    matches!(
        lower,
        "whats scheduled"
            | "what is scheduled"
            | "what jobs are scheduled"
            | "what tasks are scheduled"
            | "list schedules"
            | "list my schedules"
            | "list scheduled jobs"
            | "list my scheduled jobs"
            | "list all scheduled jobs"
            | "list scheduled tasks"
            | "list my scheduled tasks"
            | "list cron"
            | "list cron jobs"
            | "list my cron jobs"
            | "list crons"
            | "list automations"
            | "list my automations"
            | "list reminders"
            | "list my reminders"
            | "show schedules"
            | "show my schedules"
            | "show scheduled jobs"
            | "show my scheduled jobs"
            | "show all scheduled jobs"
            | "show scheduled tasks"
            | "show my scheduled tasks"
            | "show cron"
            | "show cron jobs"
            | "show my cron jobs"
            | "show automations"
            | "show my automations"
            | "show repeating work"
            | "show reminders"
            | "show my reminders"
            | "cron list"
            | "schedule list"
    )
}

fn parse_skip_next(lower: &str, raw: &str, contextual: bool) -> Option<VoiceCommand> {
    let rest = lower
        .strip_prefix("skip the next run")
        .or_else(|| lower.strip_prefix("skip next run"))?;
    let rest = rest.trim();
    if rest.is_empty() {
        return Some(VoiceCommand::SkipNext {
            target: JobRef::LastReferenced,
        });
    }
    let tail = rest
        .strip_prefix("for ")
        .or_else(|| rest.strip_prefix("of "))
        .or_else(|| rest.strip_prefix("on "))
        .unwrap_or(rest);
    let target = parse_job_ref(tail, true, contextual, raw)?;
    Some(VoiceCommand::SkipNext { target })
}

fn parse_inspect_command(lower: &str, raw: &str, contextual: bool) -> Option<VoiceCommand> {
    // "read the next three times [for job 3]" / "next 5 runs for job 2"
    for prefix in [
        "read the next ",
        "show the next ",
        "list the next ",
        "what are the next ",
        "next ",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Some(n) = parse_small_number(parts[0]) {
                    if matches!(parts[1], "times" | "runs" | "occurrences" | "fires") {
                        let count = (n as usize).clamp(1, 20);
                        let after = parts[2..].join(" ");
                        let target = if after.is_empty() {
                            if contextual {
                                JobRef::LastReferenced
                            } else {
                                return None;
                            }
                        } else {
                            let tail = after
                                .strip_prefix("for ")
                                .or_else(|| after.strip_prefix("of "))
                                .unwrap_or(&after);
                            parse_job_ref(tail, true, contextual, raw)?
                        };
                        return Some(VoiceCommand::Inspect {
                            target,
                            next_count: count,
                        });
                    }
                }
            }
        }
    }

    // "when is job 3 next" / "when does job 3 run" / "when is the morning briefing next"
    for prefix in ["when is ", "when does "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let trimmed = rest
                .strip_suffix(" run next")
                .or_else(|| rest.strip_suffix(" next run"))
                .or_else(|| rest.strip_suffix(" next"))
                .or_else(|| rest.strip_suffix(" run"))?;
            let target = parse_job_ref(trimmed, false, contextual, raw)?;
            return Some(VoiceCommand::Inspect {
                target,
                next_count: 3,
            });
        }
    }

    // "show schedule 3" / "inspect job 3" / "status of job 3" / "describe job backup"
    for prefix in [
        "inspect ",
        "describe ",
        "status of ",
        "show status of ",
        "show ",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let require_keyword = prefix == "show " || prefix == "status of " || prefix == "describe ";
            if let Some(target) = parse_job_ref(rest, !require_keyword, contextual, raw) {
                if !matches!(target, JobRef::All) {
                    return Some(VoiceCommand::Inspect {
                        target,
                        next_count: 3,
                    });
                }
            }
        }
    }

    None
}

fn parse_missed_policy_command(lower: &str, raw: &str, contextual: bool) -> Option<VoiceCommand> {
    // "set job 3 missed policy to catch up" / "set schedule 2 to skip missed runs"
    let rest = lower
        .strip_prefix("set ")
        .or_else(|| lower.strip_prefix("change "))
        .or_else(|| lower.strip_prefix("update "))?;

    let (target_part, policy_part) = if let Some((l, r)) = rest.split_once(" missed policy to ") {
        (l, r)
    } else if let Some((l, r)) = rest.split_once(" to ") {
        if r.contains("missed") || r.contains("catch up") || r.contains("catchup") {
            (l, r)
        } else {
            return None;
        }
    } else {
        return None;
    };

    let policy = if policy_part.contains("catch up") || policy_part.contains("catchup") {
        MissedPolicy::CatchUpOnce
    } else if policy_part.contains("skip") {
        MissedPolicy::Skip
    } else {
        return None;
    };

    let target = parse_job_ref(target_part, false, contextual, raw)?;
    Some(VoiceCommand::SetMissedPolicy { target, policy })
}

fn parse_reschedule_command(
    raw: &str,
    now_epoch_secs: u64,
    utc_offset_secs: i32,
    contextual: bool,
) -> Option<VoiceCommand> {
    let lower = normalize_voice_lower(raw);
    let rest = lower
        .strip_prefix("reschedule ")
        .or_else(|| lower.strip_prefix("change "))
        .or_else(|| lower.strip_prefix("update "))
        .or_else(|| lower.strip_prefix("move "))?;

    let (target_part, sched_part) = rest.split_once(" to ")?;
    let schedule =
        parse_natural_schedule_with_offset(sched_part, now_epoch_secs, utc_offset_secs).ok()?;
    let explicit_verb = lower.starts_with("reschedule ");
    let target = parse_job_ref(target_part, explicit_verb, contextual, raw)?;
    if matches!(target, JobRef::All) {
        return None;
    }
    Some(VoiceCommand::Reschedule { target, schedule })
}

fn parse_lifecycle_command(lower: &str, raw: &str, contextual: bool) -> Option<VoiceCommand> {
    // Pause
    for prefix in ["pause ", "disable ", "mute schedule ", "suspend "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let explicit = prefix == "mute schedule ";
            if let Some(target) = parse_job_ref(rest, explicit, contextual, raw) {
                return Some(VoiceCommand::Pause { target });
            }
        }
    }

    // Resume
    for prefix in ["resume ", "unpause ", "enable ", "reactivate "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if let Some(target) = parse_job_ref(rest, false, contextual, raw) {
                return Some(VoiceCommand::Resume { target });
            }
        }
    }

    // Delete / Cancel / Remove
    for prefix in ["delete ", "remove ", "cancel ", "clear "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if let Some(target) = parse_job_ref(rest, false, contextual, raw) {
                return Some(VoiceCommand::Delete { target });
            }
        }
    }

    // Run Now / Trigger
    for prefix in ["run ", "trigger ", "execute ", "fire "] {
        if prefix == "fire " && lower.starts_with("fire up ") {
            continue;
        }
        if let Some(rest) = lower.strip_prefix(prefix) {
            let had_now = rest.ends_with(" now") || rest.ends_with(" immediately");
            let trimmed = rest
                .strip_suffix(" now")
                .or_else(|| rest.strip_suffix(" immediately"))
                .unwrap_or(rest);
            let explicit = prefix == "trigger " || prefix == "fire ";
            // Require explicit schedule/job keyword, trigger verb, or contextual mode + "now".
            if let Some(target) = parse_job_ref(trimmed, explicit, contextual && had_now, raw) {
                // Guard against `"run cargo test now"` being treated as RunNow:
                // `parse_job_ref` only accepts bare names when a schedule/job keyword was present
                // or in contextual deictic mode.
                return Some(VoiceCommand::RunNow { target });
            }
        }
    }

    None
}

/// Parses a `JobRef` from a target phrase.
/// When `allow_bare_name` is false and `contextual` is false, requires an explicit
/// scheduler noun (`job`, `scheduled job`, `cron`, `schedule`, `reminder`, `automation`,
/// or `scheduled work`) so general utterances like `"pause the music"` do not match.
fn parse_job_ref(
    phrase: &str,
    allow_bare_name: bool,
    contextual: bool,
    _raw_full: &str,
) -> Option<JobRef> {
    let s = phrase.trim().trim_matches(['"', '\'']).trim();
    if s.is_empty() {
        return None;
    }

    // Explicit "all" references.
    if matches!(
        s,
        "all scheduled jobs"
            | "all schedules"
            | "all cron jobs"
            | "all crons"
            | "all automations"
            | "all reminders"
            | "scheduled work"
            | "all scheduled work"
            | "the scheduler"
    ) {
        return Some(JobRef::All);
    }

    // Contextual deictic references ("that one", "it", "this one", "the last one").
    if matches!(
        s,
        "that one" | "this one" | "it" | "that" | "the last one" | "last one" | "that job" | "this job" | "that schedule" | "this schedule"
    ) {
        if contextual || s.ends_with(" job") || s.ends_with(" schedule") {
            return Some(JobRef::LastReferenced);
        }
        return None;
    }

    let s = s.strip_prefix("the ").or_else(|| s.strip_prefix("my ")).unwrap_or(s);

    // Explicit leading scheduler keyword: "scheduled job 3", "cron job backup", "job #2", "schedule 1", "reminder 4".
    const LEAD_NOUNS: [&str; 9] = [
        "scheduled job ",
        "cron job ",
        "cronjob ",
        "schedule ",
        "automation ",
        "reminder ",
        "cron ",
        "job ",
        "scheduled task ",
    ];
    for noun in LEAD_NOUNS {
        if let Some(rest) = s.strip_prefix(noun) {
            return parse_id_or_name(rest);
        }
    }

    // Explicit trailing scheduler keyword: "morning briefing schedule", "backup cron job", "8am reminder".
    const TRAIL_NOUNS: [&str; 7] = [
        " scheduled job",
        " cron job",
        " cronjob",
        " schedule",
        " automation",
        " reminder",
        " job",
    ];
    for noun in TRAIL_NOUNS {
        if let Some(rest) = s.strip_suffix(noun) {
            return parse_id_or_name(rest);
        }
    }

    if allow_bare_name || contextual {
        return parse_id_or_name(s);
    }

    None
}

fn parse_id_or_name(rest: &str) -> Option<JobRef> {
    let trimmed = rest
        .trim()
        .trim_start_matches("number ")
        .trim_start_matches('#')
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(id) = trimmed.parse::<u64>() {
        if id > 0 {
            return Some(JobRef::Id(id));
        }
    }
    if let Some(n) = parse_small_number(trimmed) {
        if n > 0 {
            return Some(JobRef::Id(n));
        }
    }
    Some(JobRef::Name(trimmed.to_owned()))
}

fn parse_create_command(
    raw: &str,
    now_epoch_secs: u64,
    utc_offset_secs: i32,
) -> Option<VoiceCommand> {
    let tokens = tokenize_with_spans(raw);
    if tokens.len() < 2 {
        return None;
    }

    // Reject ordinary questions so `"why does it rain every day?"` never schedules a job.
    let first = tokens[0].lower.as_str();
    if matches!(
        first,
        "what" | "whats" | "why" | "who" | "where" | "how" | "is" | "are" | "was" | "were"
            | "do" | "does" | "did" | "when"
    ) {
        return None;
    }

    // Check for explicit leading scheduling cues and optional missed-policy suffix.
    let (body_raw, explicit_cue) = strip_create_prefix(raw);
    let body_raw = body_raw.trim();
    if body_raw.is_empty() {
        return None;
    }

    // Check explicit `cron <5 fields> <prompt>` form.
    if let Some(cmd) = parse_explicit_cron_create(body_raw) {
        return Some(cmd);
    }

    let body_tokens = tokenize_with_spans(body_raw);
    if body_tokens.len() < 2 {
        return None;
    }

    // Strategy A: Schedule-first ("every morning at 8am summarize my calendar",
    // "in 15 minutes check the build", "daily at noon run cargo test").
    if starts_with_schedule_cue(&body_tokens) {
        for split in (1..body_tokens.len()).rev() {
            let sched_slice = body_raw[..body_tokens[split - 1].end]
                .trim_end_matches([',', ':', '-', ';']);
            if let Ok(schedule) =
                parse_natural_schedule_with_offset(sched_slice, now_epoch_secs, utc_offset_secs)
            {
                let prompt_raw = &body_raw[body_tokens[split].start..];
                let prompt = clean_prompt_segment(prompt_raw);
                if !prompt.is_empty() {
                    return Some(VoiceCommand::Create {
                        name: None,
                        prompt,
                        schedule,
                        missed_policy: None,
                    });
                }
            }
        }
    }

    // Strategy B: Prompt-first ("schedule check the build every 2 hours",
    // "remind me to stretch every 30 minutes", "check the build every Monday at 10am").
    // When there was no explicit `schedule`/`remind me` cue, guard against conversational
    // first-person/declarative statements like `"I go to the gym every morning"`.
    if explicit_cue || !looks_like_declarative_statement(&body_tokens) {
        for split in 1..body_tokens.len() {
            let suffix_tokens = &body_tokens[split..];
            if !explicit_cue && !starts_with_recurring_cue(suffix_tokens) {
                continue;
            }
            if !starts_with_schedule_cue(suffix_tokens) {
                continue;
            }
            let sched_slice = body_raw[body_tokens[split].start..].trim();
            if let Ok(schedule) =
                parse_natural_schedule_with_offset(sched_slice, now_epoch_secs, utc_offset_secs)
            {
                let prompt_slice = &body_raw[..body_tokens[split - 1].end];
                let prompt = clean_prompt_segment(prompt_slice);
                if !prompt.is_empty() {
                    return Some(VoiceCommand::Create {
                        name: None,
                        prompt,
                        schedule,
                        missed_policy: None,
                    });
                }
            }
        }
    }

    None
}

fn parse_explicit_cron_create(body: &str) -> Option<VoiceCommand> {
    let lower = body.to_ascii_lowercase();
    let rest = if lower.starts_with("cron ") {
        body[5..].trim()
    } else if lower.starts_with("cronjob ") {
        body[8..].trim()
    } else {
        return None;
    };
    let tokens = tokenize_with_spans(rest);
    if tokens.len() >= 6 {
        let expr_slice = &rest[..tokens[4].end];
        if let Ok(cron) = CronExpr::parse(expr_slice) {
            let prompt = clean_prompt_segment(&rest[tokens[5].start..]);
            if !prompt.is_empty() {
                return Some(VoiceCommand::Create {
                    name: None,
                    prompt,
                    schedule: ScheduleSpec::Cron(cron.as_str().to_owned()),
                    missed_policy: None,
                });
            }
        }
    }
    None
}

fn strip_create_prefix(raw: &str) -> (&str, bool) {
    let lower = raw.to_ascii_lowercase();
    const PREFIXES: [&str; 17] = [
        "set a reminder for ",
        "set a reminder to ",
        "set a reminder ",
        "create a scheduled job to ",
        "create a scheduled job ",
        "create a cron job to ",
        "create a cron job ",
        "create a job to ",
        "schedule a job to ",
        "schedule a task to ",
        "schedule a reminder to ",
        "schedule a reminder ",
        "schedule ",
        "add a cron job to ",
        "add a cron job ",
        "remind me to ",
        "remind me ",
    ];
    for p in PREFIXES {
        if lower.starts_with(p) {
            return (&raw[p.len()..], true);
        }
    }
    (raw, false)
}

fn starts_with_schedule_cue(tokens: &[SpanToken]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    matches!(
        first.lower.as_str(),
        "every"
            | "everyday"
            | "daily"
            | "hourly"
            | "weekly"
            | "monthly"
            | "weekdays"
            | "weekends"
            | "in"
            | "tomorrow"
            | "today"
            | "tonight"
            | "at"
            | "on"
            | "mondays"
            | "tuesdays"
            | "wednesdays"
            | "thursdays"
            | "fridays"
            | "saturdays"
            | "sundays"
    )
}

fn starts_with_recurring_cue(tokens: &[SpanToken]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    matches!(
        first.lower.as_str(),
        "every"
            | "everyday"
            | "daily"
            | "hourly"
            | "weekly"
            | "monthly"
            | "weekdays"
            | "weekends"
            | "mondays"
            | "tuesdays"
            | "wednesdays"
            | "thursdays"
            | "fridays"
            | "saturdays"
            | "sundays"
    )
}

fn looks_like_declarative_statement(tokens: &[SpanToken]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    matches!(
        first.lower.as_str(),
        "i" | "im" | "we" | "he" | "she" | "they" | "it" | "my" | "our" | "their" | "the" | "a"
            | "an" | "this" | "that" | "there"
    )
}

fn clean_prompt_segment(s: &str) -> String {
    let mut s = s.trim().trim_start_matches([',', ':', '-', ';']).trim();
    let lower = s.to_ascii_lowercase();
    for lead in ["to ", "that ", "for me to "] {
        if lower.starts_with(lead) && s.len() > lead.len() {
            s = s[lead.len()..].trim();
            break;
        }
    }
    let s = s.trim_end_matches([',', ':', '-', ';']).trim();
    let lower_end = s.to_ascii_lowercase();
    let s = if lower_end.ends_with(" for") {
        s[..s.len() - 4].trim()
    } else {
        s
    };
    s.to_owned()
}

struct SpanToken {
    lower: String,
    start: usize,
    end: usize,
}

fn tokenize_with_spans(s: &str) -> Vec<SpanToken> {
    let mut out = Vec::new();
    let mut idx = 0;
    let bytes = s.as_bytes();
    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let start = idx;
        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let raw = &s[start..idx];
        let lower = raw
            .trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\''))
            .replace('\u{2019}', "")
            .replace('\'', "")
            .to_ascii_lowercase();
        out.push(SpanToken {
            lower,
            start,
            end: idx,
        });
    }
    out
}

fn strip_wake_and_politeness(mut s: &str) -> &str {
    loop {
        let lower = s.to_ascii_lowercase();
        let mut changed = false;
        for prefix in [
            "hey burnos, ",
            "hey burnos ",
            "hey burn os, ",
            "hey burn os ",
            "burnos, ",
            "burnos ",
            "please ",
            "could you ",
            "can you ",
            "would you ",
            "will you ",
            "go ahead and ",
        ] {
            if lower.starts_with(prefix) {
                s = s[prefix.len()..].trim_start();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    let lower = s.to_ascii_lowercase();
    if lower.ends_with(" please") {
        s = s[..s.len() - 7].trim_end();
    }
    s
}

fn normalize_voice_lower(s: &str) -> String {
    let replaced = s.replace('\u{2019}', "'").replace('\u{2018}', "'");
    let mut out = String::with_capacity(replaced.len());
    let mut prev_space = true;
    for ch in replaced.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch == '\'' {
            continue;
        }
        if ch.is_whitespace() || ch == ',' || ch == ';' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

fn normalize_schedule_phrase(s: &str) -> String {
    let replaced = s
        .replace('\u{2019}', "'")
        .replace('\u{2018}', "'")
        .replace("a.m.", "am")
        .replace("A.M.", "am")
        .replace("p.m.", "pm")
        .replace("P.M.", "pm")
        .replace("a.m", "am")
        .replace("p.m", "pm")
        .replace(',', " , ");
    let mut out = String::with_capacity(replaced.len());
    let mut prev_space = true;
    for ch in replaced.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

// ---------------------------------------------------------------------------
// Natural schedule clause parsers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MeridiemHint {
    None,
    Morning,
    Afternoon,
    Evening,
    Night,
}

fn parse_relative_wall_clock(
    words: &[&str],
    now_epoch_secs: u64,
    utc_offset_secs: i32,
) -> Result<Option<ScheduleSpec>, ParseError> {
    let first = *words.first().unwrap_or(&"");
    if !matches!(first, "tomorrow" | "today" | "tonight" | "at") {
        return Ok(None);
    }

    let now_dt = DateTime::from_epoch_secs(now_epoch_secs, utc_offset_secs);
    let today_days = days_from_civil(now_dt.year, now_dt.month, now_dt.day);

    let (day_offset, rest, default_time, hint) = match first {
        "tomorrow" => {
            let (rest, hint, def) = extract_day_part(&words[1..], MeridiemHint::None, (9, 0));
            (Some(1i64), rest, def, hint)
        }
        "today" => {
            let (rest, hint, def) = extract_day_part(&words[1..], MeridiemHint::None, (9, 0));
            (Some(0i64), rest, def, hint)
        }
        "tonight" => (Some(0i64), &words[1..], (20, 0), MeridiemHint::Night),
        "at" => (None, words, (9, 0), MeridiemHint::None),
        _ => return Ok(None),
    };

    let (hour, minute) = if rest.is_empty() {
        if first == "at" {
            return Err(ParseError::InvalidTime("at".into()));
        }
        default_time
    } else {
        let time_words = rest.strip_prefix(&["at"]).unwrap_or(rest);
        parse_time_of_day(time_words, hint)?
    };

    let target_days = match day_offset {
        Some(delta) => today_days + delta,
        None => {
            // "at 5pm": today if still strictly in the future, otherwise tomorrow.
            let candidate = wall_day_time_to_epoch(today_days, hour, minute, utc_offset_secs)?;
            if candidate > now_epoch_secs {
                return Ok(Some(ScheduleSpec::OneShotEpoch(candidate)));
            }
            today_days + 1
        }
    };

    let epoch = wall_day_time_to_epoch(target_days, hour, minute, utc_offset_secs)?;
    if matches!(first, "today" | "tonight") && epoch <= now_epoch_secs {
        return Err(ParseError::TimeAlreadyPassed);
    }
    Ok(Some(ScheduleSpec::OneShotEpoch(epoch)))
}

fn wall_day_time_to_epoch(
    days_since_epoch: i64,
    hour: u8,
    minute: u8,
    utc_offset_secs: i32,
) -> Result<u64, ParseError> {
    let local = days_since_epoch * 86_400 + (hour as i64) * 3600 + (minute as i64) * 60;
    let utc = local - (utc_offset_secs as i64);
    u64::try_from(utc).map_err(|_| ParseError::DurationOverflow)
}

fn parse_shorthand_recurring(words: &[&str]) -> Result<Option<ScheduleSpec>, ParseError> {
    let Some(&first) = words.first() else {
        return Ok(None);
    };
    let rest = &words[1..];
    match first {
        "hourly" => {
            if rest.is_empty() {
                return Ok(Some(ScheduleSpec::Cron("0 * * * *".into())));
            }
            if let Some(min) = parse_minute_past_hour(rest)? {
                return Ok(Some(ScheduleSpec::Cron(format!("{min} * * * *"))));
            }
            Ok(None)
        }
        "daily" => {
            let (hour, min) = parse_optional_at_time(rest, MeridiemHint::None, (9, 0))?;
            Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * *"))))
        }
        "weekly" => {
            if rest.is_empty() {
                return Ok(Some(ScheduleSpec::Cron("0 9 * * 1".into())));
            }
            // "weekly on Monday at 10am" / "weekly at 9am"
            let tail = rest.strip_prefix(&["on"]).unwrap_or(rest);
            if let Some(spec) = parse_every_days_clause(tail)? {
                return Ok(Some(spec));
            }
            let (hour, min) = parse_optional_at_time(rest, MeridiemHint::None, (9, 0))?;
            Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * 1"))))
        }
        "monthly" => {
            if rest.is_empty() {
                return Ok(Some(ScheduleSpec::Cron("0 9 1 * *".into())));
            }
            if let Some(spec) = parse_monthly_clause(rest)? {
                return Ok(Some(spec));
            }
            let (hour, min) = parse_optional_at_time(rest, MeridiemHint::None, (9, 0))?;
            Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} 1 * *"))))
        }
        "weekdays" => {
            let (rest, hint, def) = extract_day_part(rest, MeridiemHint::None, (9, 0));
            let (hour, min) = parse_optional_at_time(rest, hint, def)?;
            Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * 1-5"))))
        }
        "weekends" => {
            let (rest, hint, def) = extract_day_part(rest, MeridiemHint::None, (10, 0));
            let (hour, min) = parse_optional_at_time(rest, hint, def)?;
            Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * 0,6"))))
        }
        _ => Ok(None),
    }
}

fn parse_every_phrase(words: &[&str]) -> Result<Option<ScheduleSpec>, ParseError> {
    if words.is_empty() {
        return Ok(None);
    }

    // "every morning [at ...]", "every evening [at ...]", "every afternoon [at ...]", "every night [at ...]"
    if let Some((hint, default_hm)) = day_part_info(words[0]) {
        let (hour, min) = parse_optional_at_time(&words[1..], hint, default_hm)?;
        return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * *"))));
    }

    // "every day [at ...]"
    if words[0] == "day" {
        let (rest, hint, def) = extract_day_part(&words[1..], MeridiemHint::None, (9, 0));
        let (hour, min) = parse_optional_at_time(rest, hint, def)?;
        return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * *"))));
    }

    // "every weekday [morning|evening] [at ...]" / "every work day ..." / "every business day ..."
    if words[0] == "weekday" || words[0] == "weekdays" {
        let (rest, hint, def) = extract_day_part(&words[1..], MeridiemHint::None, (9, 0));
        let (hour, min) = parse_optional_at_time(rest, hint, def)?;
        return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * 1-5"))));
    }
    if words.len() >= 2
        && matches!(words[0], "work" | "business")
        && matches!(words[1], "day" | "days")
    {
        let (rest, hint, def) = extract_day_part(&words[2..], MeridiemHint::None, (9, 0));
        let (hour, min) = parse_optional_at_time(rest, hint, def)?;
        return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * 1-5"))));
    }

    // "every weekend [morning|evening] [at ...]"
    if words[0] == "weekend" || words[0] == "weekends" {
        let (rest, hint, def) = extract_day_part(&words[1..], MeridiemHint::None, (10, 0));
        let (hour, min) = parse_optional_at_time(rest, hint, def)?;
        return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * 0,6"))));
    }

    // "every month [on the 15th] [at 9am]"
    if words[0] == "month" {
        if words.len() == 1 {
            return Ok(Some(ScheduleSpec::Cron("0 9 1 * *".into())));
        }
        if let Some(spec) = parse_monthly_clause(&words[1..])? {
            return Ok(Some(spec));
        }
        let (hour, min) = parse_optional_at_time(&words[1..], MeridiemHint::None, (9, 0))?;
        return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} 1 * *"))));
    }

    // "every hour at :15" / "every hour at 15" -> cron; bare "every hour" -> IntervalSecs(3600).
    if words[0] == "hour" && words.len() > 1 {
        if let Some(min) = parse_minute_past_hour(&words[1..])? {
            return Ok(Some(ScheduleSpec::Cron(format!("{min} * * * *"))));
        }
    }

    // "every Monday [and Wednesday] [at 10am]" / "every Mon-Fri at 9am"
    if let Some(spec) = parse_every_days_clause(words)? {
        return Ok(Some(spec));
    }

    // "every <duration>" -> IntervalSecs (e.g., "every 30 minutes", "every 2 hours", "every half hour").
    match parse_duration_words(words) {
        Ok(secs) => return Ok(Some(ScheduleSpec::IntervalSecs(secs))),
        Err(err @ (ParseError::ZeroDuration | ParseError::DurationOverflow)) => return Err(err),
        Err(_) => {}
    }

    Ok(None)
}

fn parse_named_days_or_monthly(words: &[&str]) -> Result<Option<ScheduleSpec>, ParseError> {
    // "on the 15th of every month at 10am" / "on the 1st of each month at 9am"
    if words.len() >= 5 && words[0] == "on" && words[1] == "the" {
        if let Some(dom) = parse_ordinal_day(words[2]) {
            if words[3] == "of" && matches!(words[4], "every" | "each") && words.get(5) == Some(&"month") {
                let (hour, min) = parse_optional_at_time(&words[6..], MeridiemHint::None, (9, 0))?;
                return Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} {dom} * *"))));
            }
        }
    }

    let tail = words.strip_prefix(&["on"]).unwrap_or(words);
    parse_every_days_clause(tail)
}

fn parse_monthly_clause(words: &[&str]) -> Result<Option<ScheduleSpec>, ParseError> {
    let rest = words.strip_prefix(&["on"]).unwrap_or(words);
    let rest = rest.strip_prefix(&["the"]).unwrap_or(rest);
    let Some(&day_tok) = rest.first() else {
        return Ok(None);
    };
    let Some(dom) = parse_ordinal_day(day_tok) else {
        return Ok(None);
    };
    let (hour, min) = parse_optional_at_time(&rest[1..], MeridiemHint::None, (9, 0))?;
    Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} {dom} * *"))))
}

fn parse_every_days_clause(words: &[&str]) -> Result<Option<ScheduleSpec>, ParseError> {
    if words.is_empty() {
        return Ok(None);
    }
    let mut dows: Vec<u8> = Vec::new();
    let mut idx = 0usize;

    while idx < words.len() {
        let tok = words[idx];
        if tok == "," || tok == "and" {
            idx += 1;
            continue;
        }
        // Range with hyphen like "mon-fri"
        if let Some((a, b)) = tok.split_once('-') {
            if let (Some(d1), Some(d2)) = (parse_weekday_word(a), parse_weekday_word(b)) {
                push_dow_range(&mut dows, d1, d2);
                idx += 1;
                continue;
            }
        }
        if let Some(d1) = parse_weekday_word(tok) {
            // Range with word: "monday through friday" / "monday to friday"
            if idx + 2 < words.len() && matches!(words[idx + 1], "through" | "thru" | "to") {
                if let Some(d2) = parse_weekday_word(words[idx + 2]) {
                    push_dow_range(&mut dows, d1, d2);
                    idx += 3;
                    continue;
                }
            }
            if !dows.contains(&d1) {
                dows.push(d1);
            }
            idx += 1;
            continue;
        }
        break;
    }

    if dows.is_empty() {
        return Ok(None);
    }

    let rest = &words[idx..];
    let (rest, hint, def) = extract_day_part(rest, MeridiemHint::None, (9, 0));
    let (hour, min) = parse_optional_at_time(rest, hint, def)?;
    let dow_field = format_dow_field(&dows);
    Ok(Some(ScheduleSpec::Cron(format!("{min} {hour} * * {dow_field}"))))
}

fn push_dow_range(dows: &mut Vec<u8>, start: u8, end: u8) {
    let mut cur = start;
    for _ in 0..7 {
        if !dows.contains(&cur) {
            dows.push(cur);
        }
        if cur == end {
            break;
        }
        cur = (cur + 1) % 7;
    }
}

fn format_dow_field(dows: &[u8]) -> String {
    let mut sorted = dows.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted == [1, 2, 3, 4, 5] {
        return "1-5".into();
    }
    if sorted.len() == 7 {
        return "*".into();
    }
    sorted
        .into_iter()
        .map(|d| d.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn extract_day_part<'a>(
    words: &'a [&'a str],
    default_hint: MeridiemHint,
    default_time: (u8, u8),
) -> (&'a [&'a str], MeridiemHint, (u8, u8)) {
    if let Some(&first) = words.first() {
        if let Some((hint, hm)) = day_part_info(first) {
            return (&words[1..], hint, hm);
        }
    }
    (words, default_hint, default_time)
}

fn day_part_info(word: &str) -> Option<(MeridiemHint, (u8, u8))> {
    match word {
        "morning" => Some((MeridiemHint::Morning, (8, 0))),
        "afternoon" => Some((MeridiemHint::Afternoon, (14, 0))),
        "evening" => Some((MeridiemHint::Evening, (18, 0))),
        "night" => Some((MeridiemHint::Night, (21, 0))),
        _ => None,
    }
}

fn parse_optional_at_time(
    words: &[&str],
    hint: MeridiemHint,
    default_hm: (u8, u8),
) -> Result<(u8, u8), ParseError> {
    if words.is_empty() {
        return Ok(default_hm);
    }
    let time_words = words.strip_prefix(&["at"]).unwrap_or(words);
    if time_words.is_empty() {
        return Err(ParseError::InvalidTime("at".into()));
    }
    parse_time_of_day(time_words, hint)
}

fn parse_minute_past_hour(words: &[&str]) -> Result<Option<u8>, ParseError> {
    let rest = words.strip_prefix(&["at"]).unwrap_or(words);
    if rest.len() == 1 {
        let tok = rest[0].trim_start_matches(':');
        if let Ok(m) = tok.parse::<u8>() {
            if m <= 59 {
                return Ok(Some(m));
            }
            return Err(ParseError::InvalidTime(rest.join(" ")));
        }
    }
    if rest.len() == 2 && matches!(rest[1], "past" | "minutes" | "min" | "mins") {
        if let Some(m) = parse_small_number(rest[0]) {
            if m <= 59 {
                return Ok(Some(m as u8));
            }
            return Err(ParseError::InvalidTime(rest.join(" ")));
        }
    }
    Ok(None)
}

fn parse_time_of_day(words: &[&str], hint: MeridiemHint) -> Result<(u8, u8), ParseError> {
    if words.is_empty() {
        return Err(ParseError::InvalidTime(String::new()));
    }
    let joined = words.join(" ");

    // Special named times
    if matches!(joined.as_str(), "noon" | "12 noon" | "midday") {
        return Ok((12, 0));
    }
    if matches!(joined.as_str(), "midnight" | "12 midnight") {
        return Ok((0, 0));
    }

    // "half past 8 [am|pm]", "quarter past 9 [am|pm]", "quarter to 5 [am|pm]"
    if words.len() >= 3 && matches!(words[0], "half" | "quarter") && matches!(words[1], "past" | "to") {
        let (mut hour, mut meridiem) = parse_hour_token(&words[2..])?;
        if meridiem.is_none() {
            meridiem = hint_to_meridiem(hint, hour);
        }
        let hour24 = apply_meridiem(hour, meridiem, &joined)?;
        return match (words[0], words[1]) {
            ("half", "past") => Ok((hour24, 30)),
            ("quarter", "past") => Ok((hour24, 15)),
            ("quarter", "to") => {
                hour = (hour24 + 23) % 24;
                Ok((hour, 45))
            }
            _ => Err(ParseError::InvalidTime(joined)),
        };
    }

    // Strip trailing "o'clock" / "oclock"
    let mut slice = words;
    if slice.last().is_some_and(|w| matches!(*w, "o'clock" | "oclock")) {
        slice = &slice[..slice.len() - 1];
    }
    if slice.is_empty() {
        return Err(ParseError::InvalidTime(joined));
    }

    // Check trailing am/pm word
    let mut meridiem: Option<bool> = None; // Some(true) = PM, Some(false) = AM
    if let Some(&last) = slice.last() {
        if last == "am" {
            meridiem = Some(false);
            slice = &slice[..slice.len() - 1];
        } else if last == "pm" {
            meridiem = Some(true);
            slice = &slice[..slice.len() - 1];
        }
    }
    if slice.is_empty() {
        return Err(ParseError::InvalidTime(joined));
    }

    // Single token like "8am", "6:30pm", "18:30", "8", "eight"
    if slice.len() == 1 {
        let mut tok = slice[0];
        if meridiem.is_none() {
            if let Some(stripped) = tok.strip_suffix("am") {
                meridiem = Some(false);
                tok = stripped;
            } else if let Some(stripped) = tok.strip_suffix("pm") {
                meridiem = Some(true);
                tok = stripped;
            }
        }
        if let Some((h_str, m_str)) = tok.split_once(':') {
            if h_str.is_empty() || m_str.len() != 2 || !m_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError::InvalidTime(joined));
            }
            let h: u8 = h_str.parse().map_err(|_| ParseError::InvalidTime(joined.clone()))?;
            let m: u8 = m_str.parse().map_err(|_| ParseError::InvalidTime(joined.clone()))?;
            if m > 59 {
                return Err(ParseError::InvalidTime(joined));
            }
            let effective_meridiem = meridiem.or_else(|| hint_to_meridiem(hint, h));
            let h24 = apply_meridiem(h, effective_meridiem, &joined)?;
            return Ok((h24, m));
        }
        let h = parse_small_number(tok).ok_or_else(|| ParseError::InvalidTime(joined.clone()))?;
        let h = u8::try_from(h).map_err(|_| ParseError::InvalidTime(joined.clone()))?;
        let effective_meridiem = meridiem.or_else(|| hint_to_meridiem(hint, h));
        let h24 = apply_meridiem(h, effective_meridiem, &joined)?;
        return Ok((h24, 0));
    }

    // Two tokens like "six thirty" or "eight fifteen" or "seven oh five"
    if slice.len() == 2 {
        let h = parse_small_number(slice[0]).ok_or_else(|| ParseError::InvalidTime(joined.clone()))?;
        let m = parse_small_number(slice[1]).ok_or_else(|| ParseError::InvalidTime(joined.clone()))?;
        if m > 59 {
            return Err(ParseError::InvalidTime(joined));
        }
        let h = u8::try_from(h).map_err(|_| ParseError::InvalidTime(joined.clone()))?;
        let effective_meridiem = meridiem.or_else(|| hint_to_meridiem(hint, h));
        let h24 = apply_meridiem(h, effective_meridiem, &joined)?;
        return Ok((h24, m as u8));
    }

    Err(ParseError::InvalidTime(joined))
}

fn parse_hour_token(words: &[&str]) -> Result<(u8, Option<bool>), ParseError> {
    let joined = words.join(" ");
    let mut slice = words;
    let mut meridiem = None;
    if let Some(&last) = slice.last() {
        if last == "am" {
            meridiem = Some(false);
            slice = &slice[..slice.len() - 1];
        } else if last == "pm" {
            meridiem = Some(true);
            slice = &slice[..slice.len() - 1];
        }
    }
    if slice.len() != 1 {
        return Err(ParseError::InvalidTime(joined));
    }
    let mut tok = slice[0];
    if meridiem.is_none() {
        if let Some(stripped) = tok.strip_suffix("am") {
            meridiem = Some(false);
            tok = stripped;
        } else if let Some(stripped) = tok.strip_suffix("pm") {
            meridiem = Some(true);
            tok = stripped;
        }
    }
    let h = parse_small_number(tok).ok_or_else(|| ParseError::InvalidTime(joined.clone()))?;
    let h = u8::try_from(h).map_err(|_| ParseError::InvalidTime(joined))?;
    Ok((h, meridiem))
}

fn hint_to_meridiem(hint: MeridiemHint, hour: u8) -> Option<bool> {
    match hint {
        MeridiemHint::None => None,
        MeridiemHint::Morning => (1..=11).contains(&hour).then_some(false),
        MeridiemHint::Afternoon | MeridiemHint::Evening => {
            if (1..=11).contains(&hour) {
                Some(true)
            } else {
                None
            }
        }
        MeridiemHint::Night => {
            if (1..=11).contains(&hour) {
                Some(true)
            } else if hour == 12 {
                Some(false)
            } else {
                None
            }
        }
    }
}

fn apply_meridiem(hour: u8, meridiem: Option<bool>, raw: &str) -> Result<u8, ParseError> {
    match meridiem {
        Some(false) => {
            // AM: 1..=12 only (12am == 0)
            if hour == 0 || hour > 12 {
                return Err(ParseError::InvalidTime(raw.to_owned()));
            }
            Ok(if hour == 12 { 0 } else { hour })
        }
        Some(true) => {
            // PM: 1..=12 only (12pm == 12)
            if hour == 0 || hour > 12 {
                return Err(ParseError::InvalidTime(raw.to_owned()));
            }
            Ok(if hour == 12 { 12 } else { hour + 12 })
        }
        None => {
            if hour > 23 {
                return Err(ParseError::InvalidTime(raw.to_owned()));
            }
            Ok(hour)
        }
    }
}

fn parse_duration_words(words: &[&str]) -> Result<u64, ParseError> {
    if words.is_empty() {
        return Err(ParseError::Unrecognized(String::new()));
    }
    let joined = words.join(" ");
    match joined.as_str() {
        "half hour" | "half an hour" | "a half hour" => return Ok(1800),
        "quarter hour" | "quarter of an hour" | "a quarter hour" | "a quarter of an hour" => {
            return Ok(900);
        }
        "second" | "a second" => return Ok(1),
        "minute" | "a minute" => return Ok(60),
        "hour" | "an hour" => return Ok(3600),
        "week" | "a week" => return Ok(7 * 86_400),
        _ => {}
    }

    // Compound durations like "1 hour and 30 minutes" or "2 hours 15 mins" or "30 minutes".
    let mut total: u64 = 0;
    let mut saw_any = false;
    let mut idx = 0usize;
    while idx < words.len() {
        if words[idx] == "and" || words[idx] == "," {
            idx += 1;
            continue;
        }
        // Single glued token like "30m", "2h", "45s", "15min"
        if let Some(secs) = parse_compact_duration_token(words[idx])? {
            total = total.checked_add(secs).ok_or(ParseError::DurationOverflow)?;
            saw_any = true;
            idx += 1;
            continue;
        }
        let qty = if matches!(words[idx], "a" | "an") {
            1u64
        } else {
            parse_small_number(words[idx])
                .ok_or_else(|| ParseError::Unrecognized(joined.clone()))?
        };
        idx += 1;
        if idx >= words.len() {
            return Err(ParseError::Unrecognized(joined));
        }
        let unit = unit_to_secs(words[idx])
            .ok_or_else(|| ParseError::Unrecognized(joined.clone()))?;
        if qty == 0 {
            return Err(ParseError::ZeroDuration);
        }
        let part = qty.checked_mul(unit).ok_or(ParseError::DurationOverflow)?;
        total = total.checked_add(part).ok_or(ParseError::DurationOverflow)?;
        saw_any = true;
        idx += 1;
    }

    if !saw_any {
        return Err(ParseError::Unrecognized(joined));
    }
    if total == 0 {
        return Err(ParseError::ZeroDuration);
    }
    Ok(total)
}

fn parse_compact_duration_token(tok: &str) -> Result<Option<u64>, ParseError> {
    let split = tok.find(|c: char| !c.is_ascii_digit()).unwrap_or(tok.len());
    if split == 0 || split == tok.len() {
        return Ok(None);
    }
    let (num_s, unit_s) = tok.split_at(split);
    let Some(unit) = unit_to_secs(unit_s) else {
        return Ok(None);
    };
    let qty: u64 = num_s.parse().map_err(|_| ParseError::DurationOverflow)?;
    if qty == 0 {
        return Err(ParseError::ZeroDuration);
    }
    let secs = qty.checked_mul(unit).ok_or(ParseError::DurationOverflow)?;
    Ok(Some(secs))
}

fn unit_to_secs(unit: &str) -> Option<u64> {
    match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600),
        "d" | "day" | "days" => Some(86_400),
        "w" | "wk" | "wks" | "week" | "weeks" => Some(7 * 86_400),
        _ => None,
    }
}

fn parse_weekday_word(word: &str) -> Option<u8> {
    match word {
        "sun" | "sunday" | "sundays" => Some(0),
        "mon" | "monday" | "mondays" => Some(1),
        "tue" | "tues" | "tuesday" | "tuesdays" => Some(2),
        "wed" | "wednesday" | "wednesdays" => Some(3),
        "thu" | "thur" | "thurs" | "thursday" | "thursdays" => Some(4),
        "fri" | "friday" | "fridays" => Some(5),
        "sat" | "saturday" | "saturdays" => Some(6),
        _ => None,
    }
}

fn parse_ordinal_day(word: &str) -> Option<u8> {
    let stripped = word
        .strip_suffix("st")
        .or_else(|| word.strip_suffix("nd"))
        .or_else(|| word.strip_suffix("rd"))
        .or_else(|| word.strip_suffix("th"))
        .unwrap_or(word);
    if let Ok(d) = stripped.parse::<u8>() {
        return (1..=31).contains(&d).then_some(d);
    }
    match word {
        "first" => Some(1),
        "second" => Some(2),
        "third" => Some(3),
        "fourth" => Some(4),
        "fifth" => Some(5),
        "tenth" => Some(10),
        "fifteenth" => Some(15),
        "twentieth" => Some(20),
        "last" => Some(28),
        _ => None,
    }
}

fn parse_small_number(word: &str) -> Option<u64> {
    if let Ok(n) = word.parse::<u64>() {
        return Some(n);
    }
    if let Some((tens, ones)) = word.split_once('-') {
        let t = match tens {
            "twenty" => 20,
            "thirty" => 30,
            "forty" => 40,
            "fifty" => 50,
            _ => return None,
        };
        let o = parse_small_number(ones)?;
        if (1..=9).contains(&o) {
            return Some(t + o);
        }
        return None;
    }
    match word {
        "zero" => Some(0),
        "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" => Some(40),
        "fortyfive" => Some(45),
        "fifty" => Some(50),
        "sixty" => Some(60),
        _ => None,
    }
}

fn format_interval_spoken(secs: u64) -> String {
    if secs % 86_400 == 0 {
        let d = secs / 86_400;
        if d == 1 {
            "every day".into()
        } else {
            format!("every {d} days")
        }
    } else if secs % 3600 == 0 {
        let h = secs / 3600;
        if h == 1 {
            "every hour".into()
        } else {
            format!("every {h} hours")
        }
    } else if secs % 60 == 0 {
        let m = secs / 60;
        if m == 1 {
            "every minute".into()
        } else {
            format!("every {m} minutes")
        }
    } else if secs == 1 {
        "every second".into()
    } else {
        format!("every {secs} seconds")
    }
}
