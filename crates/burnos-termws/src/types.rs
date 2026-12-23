//! Shared value types for `burnos-termws`.

use std::{collections::BTreeMap, fmt, path::PathBuf, time::Duration};

/// Monotonic identifier for a terminal session.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

impl SessionId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Stable slug identifier for a registered project workspace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(String);

impl WorkspaceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Platform-independent representation of a directory's native filesystem identity
/// (`(dev, ino)` on Unix, `FILE_ID_INFO` on Windows).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct DirectoryIdentity {
    pub volume_id: u64,
    pub file_id: [u8; 16],
}

/// Standard output stream identifier.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Bounds and sanitization knobs for terminal output capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputLimits {
    pub max_bytes_per_stream: usize,
    pub head_bytes_per_stream: usize,
    pub max_line_bytes: usize,
    pub max_chunk_history: usize,
    pub snapshot_coalesce: Duration,
    pub strip_ansi: bool,
    pub redact_secrets: bool,
    pub summary_tail_lines: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_bytes_per_stream: 6 * 1024,
            head_bytes_per_stream: 1024,
            max_line_bytes: 16 * 1024,
            max_chunk_history: 256,
            snapshot_coalesce: Duration::from_millis(120),
            strip_ansi: true,
            redact_secrets: true,
            summary_tail_lines: 5,
        }
    }
}

/// One sanitized incremental output chunk in the bounded ring history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputChunk {
    pub seq: u64,
    pub stream: OutputStream,
    pub text: String,
    pub elapsed: Duration,
}

/// Result of a cursor-based incremental output read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRead {
    pub chunks: Vec<OutputChunk>,
    pub next_cursor: u64,
    pub dropped_before_cursor: u64,
    pub is_eof: bool,
}

/// Bounded snapshot of one output stream (`stdout` or `stderr`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamSnapshot {
    pub text: String,
    pub total_bytes_observed: u64,
    pub retained_bytes: usize,
    pub omitted_bytes: u64,
    pub clipped: bool,
    pub redacted_lines: u64,
}

/// Bounded snapshot of both output streams and combined view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputSnapshot {
    pub stdout: StreamSnapshot,
    pub stderr: StreamSnapshot,
    pub combined: String,
    pub dropped_chunks: u64,
    pub is_eof: bool,
}

/// Cancellation mode for an active terminal session.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CancellationMode {
    /// Request graceful exit first (`SIGTERM` on Unix, stdin EOF on Windows),
    /// escalating to forced termination after `CancellationPolicy::grace_period`.
    Cooperative,
    /// Immediately terminate the child process or process group / job object.
    Forced,
}

/// Timeout and process-tree teardown policy for managed terminal sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CancellationPolicy {
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub grace_period: Duration,
    pub kill_process_group: bool,
}

impl Default for CancellationPolicy {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(180),
            max_timeout: Duration::from_secs(3600),
            grace_period: Duration::from_millis(500),
            kill_process_group: true,
        }
    }
}

/// Reason a session entered `SessionState::Cancelled`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CancelReason {
    UserRequested,
    TimedOut { limit: Duration },
    SessionDropped,
}

/// Normalized exit status of a reaped child process.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ExitOutcome {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub success: bool,
}

/// Discriminant of [`SessionState`] for error reporting.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SessionStateKind {
    Pending,
    Running,
    Exited,
    Cancelled,
    Failed,
}

/// Lifecycle state of a bounded terminal session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    Pending,
    Running {
        pid: u32,
        started_elapsed: Duration,
    },
    Exited {
        outcome: ExitOutcome,
        elapsed: Duration,
    },
    Cancelled {
        reason: CancelReason,
        mode: CancellationMode,
        outcome: Option<ExitOutcome>,
        elapsed: Duration,
    },
    Failed {
        message: String,
        elapsed: Duration,
    },
}

impl SessionState {
    pub const fn kind(&self) -> SessionStateKind {
        match self {
            Self::Pending => SessionStateKind::Pending,
            Self::Running { .. } => SessionStateKind::Running,
            Self::Exited { .. } => SessionStateKind::Exited,
            Self::Cancelled { .. } => SessionStateKind::Cancelled,
            Self::Failed { .. } => SessionStateKind::Failed,
        }
    }

    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Exited { .. } | Self::Cancelled { .. } | Self::Failed { .. }
        )
    }

    pub const fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Exited { outcome, .. } => outcome.code,
            Self::Cancelled { outcome, .. } => match outcome {
                Some(o) => o.code,
                None => None,
            },
            Self::Pending | Self::Running { .. } | Self::Failed { .. } => None,
        }
    }
}

/// Voice-friendly structured summary of a terminal session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub program: String,
    pub working_dir: PathBuf,
    pub relative_cwd: PathBuf,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_label: Option<String>,
    pub state: SessionState,
    pub elapsed: Duration,
    pub spoken_status: String,
    pub last_lines: Vec<String>,
    pub truncated: bool,
}

/// Validation policy for argv-only process execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandPolicy {
    pub disallow_shell_wrappers: bool,
    pub max_args: usize,
    pub max_arg_bytes: usize,
    pub allow_interactive_stdin: bool,
}

impl Default for CommandPolicy {
    fn default() -> Self {
        Self {
            disallow_shell_wrappers: true,
            max_args: 48,
            max_arg_bytes: 1024,
            allow_interactive_stdin: false,
        }
    }
}

/// Fully prepared, launch-ready argv command specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub relative_cwd: PathBuf,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_label: Option<String>,
    pub workspace_root: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
    pub output_limits: OutputLimits,
    pub command_policy: CommandPolicy,
    pub interactive_stdin: bool,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>, working_dir: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            working_dir: working_dir.into(),
            relative_cwd: PathBuf::new(),
            workspace_id: None,
            workspace_label: None,
            workspace_root: None,
            env: BTreeMap::new(),
            timeout: None,
            output_limits: OutputLimits::default(),
            command_policy: CommandPolicy::default(),
            interactive_stdin: false,
        }
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    pub fn with_command_policy(mut self, policy: CommandPolicy) -> Self {
        self.command_policy = policy;
        self
    }
}

/// Rules enforcing strict containment of workspace-relative paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathContainmentPolicy {
    pub allow_hidden: bool,
    pub reject_symlinks: bool,
    pub max_depth: usize,
    pub max_component_bytes: usize,
}

impl Default for PathContainmentPolicy {
    fn default() -> Self {
        Self {
            allow_hidden: false,
            reject_symlinks: true,
            max_depth: 64,
            max_component_bytes: 160,
        }
    }
}

/// Lightweight single-level metadata extracted from a workspace root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceMetadata {
    pub has_git: bool,
    pub has_cargo_toml: bool,
    pub has_package_json: bool,
    pub has_pyproject: bool,
    pub has_go_mod: bool,
    pub visible_entry_count: usize,
    pub truncated_scan: bool,
    pub project_kind_hint: Option<String>,
}

/// Descriptor for a registered project workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectWorkspace {
    pub id: WorkspaceId,
    pub label: String,
    pub aliases: Vec<String>,
    pub canonical_root: PathBuf,
    pub identity: DirectoryIdentity,
    pub metadata: WorkspaceMetadata,
    pub spoken_summary: String,
}

/// Options for bounded single-level folder discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceDiscoveryOptions {
    pub filter: Option<String>,
    pub offset: usize,
    pub page_size: usize,
    pub max_entries_scanned: usize,
    pub max_results: usize,
}

impl Default for WorkspaceDiscoveryOptions {
    fn default() -> Self {
        Self {
            filter: None,
            offset: 0,
            page_size: 4,
            max_entries_scanned: 4096,
            max_results: 400,
        }
    }
}

/// One discovered directory entry in a voice-browsable page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredFolder {
    pub ordinal: usize,
    pub label: String,
    pub canonical_path: PathBuf,
    pub identity: DirectoryIdentity,
    pub metadata: WorkspaceMetadata,
}

/// Paged result of bounded single-level folder discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryPage {
    pub root: PathBuf,
    pub items: Vec<DiscoveredFolder>,
    pub offset: usize,
    pub total_matched: usize,
    pub entries_scanned: usize,
    pub truncated: bool,
}

/// Allowlist and scrubbing policy for child process environments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvPolicy {
    pub allowed_inherited_vars: Vec<String>,
    pub strip_workspace_from_path: bool,
    pub max_env_entries: usize,
    pub max_value_bytes: usize,
    pub non_interactive_defaults: bool,
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self {
            allowed_inherited_vars: vec![
                "PATH".into(),
                "HOME".into(),
                "USER".into(),
                "LANG".into(),
                "LC_ALL".into(),
                "TMPDIR".into(),
                "TMP".into(),
                "TEMP".into(),
                "SystemRoot".into(),
                "WINDIR".into(),
            ],
            strip_workspace_from_path: true,
            max_env_entries: 64,
            max_value_bytes: 4096,
            non_interactive_defaults: true,
        }
    }
}

/// Request to prepare a workspace-bound argv command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceCommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub relative_cwd: Option<PathBuf>,
    pub extra_env: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
    pub output_limits: OutputLimits,
    pub command_policy: CommandPolicy,
    pub interactive_stdin: bool,
}

impl WorkspaceCommandRequest {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            relative_cwd: None,
            extra_env: BTreeMap::new(),
            timeout: None,
            output_limits: OutputLimits::default(),
            command_policy: CommandPolicy::default(),
            interactive_stdin: false,
        }
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_relative_cwd(mut self, relative_cwd: impl Into<PathBuf>) -> Self {
        self.relative_cwd = Some(relative_cwd.into());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    pub fn with_command_policy(mut self, policy: CommandPolicy) -> Self {
        self.command_policy = policy;
        self
    }
}
