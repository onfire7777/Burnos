//! Typed error surface for `burnos-termws`.

use crate::types::{SessionId, SessionStateKind, WorkspaceId};
use std::{fmt, io, path::PathBuf};

/// Top-level error returned by combined workspace + terminal operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermWsError {
    Terminal(TerminalError),
    Workspace(WorkspaceError),
}

impl fmt::Display for TermWsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminal(err) => write!(f, "terminal error: {err}"),
            Self::Workspace(err) => write!(f, "workspace error: {err}"),
        }
    }
}

impl std::error::Error for TermWsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Terminal(err) => Some(err),
            Self::Workspace(err) => Some(err),
        }
    }
}

impl From<TerminalError> for TermWsError {
    fn from(value: TerminalError) -> Self {
        Self::Terminal(value)
    }
}

impl From<WorkspaceError> for TermWsError {
    fn from(value: WorkspaceError) -> Self {
        Self::Workspace(value)
    }
}

/// Errors returned by bounded terminal/process operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalError {
    InvalidCommand {
        reason: String,
    },
    InvalidWorkingDirectory {
        path: PathBuf,
        reason: String,
    },
    ProgramNotFound {
        program: String,
    },
    SpawnFailed {
        program: String,
        message: String,
    },
    SessionNotFound {
        id: SessionId,
    },
    InvalidStateTransition {
        id: SessionId,
        from: SessionStateKind,
        to: SessionStateKind,
    },
    SessionLimitReached {
        limit: usize,
    },
    InputUnavailable {
        id: SessionId,
        reason: String,
    },
    CancelFailed {
        id: SessionId,
        reason: String,
    },
    Io {
        operation: String,
        message: String,
    },
}

impl TerminalError {
    pub fn io(operation: impl Into<String>, err: io::Error) -> Self {
        Self::Io {
            operation: operation.into(),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for TerminalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCommand { reason } => write!(f, "invalid command: {reason}"),
            Self::InvalidWorkingDirectory { path, reason } => {
                write!(f, "invalid working directory {}: {reason}", path.display())
            }
            Self::ProgramNotFound { program } => write!(f, "program not found: {program}"),
            Self::SpawnFailed { program, message } => {
                write!(f, "failed to spawn {program}: {message}")
            }
            Self::SessionNotFound { id } => write!(f, "terminal session {id} not found"),
            Self::InvalidStateTransition { id, from, to } => {
                write!(
                    f,
                    "invalid state transition for session {id}: {from:?} -> {to:?}"
                )
            }
            Self::SessionLimitReached { limit } => {
                write!(f, "active terminal session limit reached ({limit})")
            }
            Self::InputUnavailable { id, reason } => {
                write!(f, "input unavailable for session {id}: {reason}")
            }
            Self::CancelFailed { id, reason } => {
                write!(f, "failed to cancel session {id}: {reason}")
            }
            Self::Io { operation, message } => write!(f, "i/o error during {operation}: {message}"),
        }
    }
}

impl std::error::Error for TerminalError {}

/// Errors returned by project-workspace registration, discovery, and containment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceError {
    InvalidRoot {
        path: PathBuf,
        reason: String,
    },
    DirectoryIdentityChanged {
        path: PathBuf,
    },
    PathEscape {
        workspace_root: PathBuf,
        requested: PathBuf,
        reason: String,
    },
    DisallowedComponent {
        component: String,
        reason: String,
    },
    NotADirectory {
        path: PathBuf,
    },
    NotFound {
        query: String,
    },
    AmbiguousAlias {
        query: String,
        candidates: Vec<String>,
    },
    DuplicateWorkspace {
        id: WorkspaceId,
        path: PathBuf,
    },
    CapacityExceeded {
        limit: usize,
    },
    DiscoveryFailed {
        path: PathBuf,
        reason: String,
    },
    InvalidEnv {
        key: String,
        reason: String,
    },
    Io {
        operation: String,
        message: String,
    },
}

impl WorkspaceError {
    pub fn io(operation: impl Into<String>, err: io::Error) -> Self {
        Self::Io {
            operation: operation.into(),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoot { path, reason } => {
                write!(f, "invalid workspace root {}: {reason}", path.display())
            }
            Self::DirectoryIdentityChanged { path } => {
                write!(
                    f,
                    "workspace directory identity changed: {}",
                    path.display()
                )
            }
            Self::PathEscape {
                workspace_root,
                requested,
                reason,
            } => write!(
                f,
                "path {} escapes workspace {}: {reason}",
                requested.display(),
                workspace_root.display()
            ),
            Self::DisallowedComponent { component, reason } => {
                write!(f, "disallowed path component {component:?}: {reason}")
            }
            Self::NotADirectory { path } => {
                write!(f, "expected a directory: {}", path.display())
            }
            Self::NotFound { query } => write!(f, "workspace not found: {query}"),
            Self::AmbiguousAlias { query, candidates } => write!(
                f,
                "ambiguous workspace query {query:?}; matches: {}",
                candidates.join(", ")
            ),
            Self::DuplicateWorkspace { id, path } => {
                write!(f, "duplicate workspace {id} at {}", path.display())
            }
            Self::CapacityExceeded { limit } => {
                write!(f, "workspace registry capacity reached ({limit})")
            }
            Self::DiscoveryFailed { path, reason } => {
                write!(
                    f,
                    "failed to discover folders under {}: {reason}",
                    path.display()
                )
            }
            Self::InvalidEnv { key, reason } => {
                write!(f, "invalid environment variable {key}: {reason}")
            }
            Self::Io { operation, message } => write!(f, "i/o error during {operation}: {message}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}
