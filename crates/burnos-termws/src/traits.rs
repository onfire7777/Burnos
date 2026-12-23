//! Core traits decoupling terminal execution and workspace containment from
//! agent schedulers, voice routing, and desktop UI adapters.

use crate::{
    error::{TerminalError, WorkspaceError},
    types::{
        CancellationMode, CommandSpec, DiscoveryPage, EnvPolicy, OutputRead, OutputSnapshot,
        ProjectWorkspace, SessionId, SessionState, SessionSummary, WorkspaceCommandRequest,
        WorkspaceDiscoveryOptions, WorkspaceId,
    },
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// Handle to one managed terminal session.
pub trait TerminalSessionHandle {
    fn id(&self) -> SessionId;
    fn state(&self) -> SessionState;
    fn snapshot(&self) -> OutputSnapshot;
    fn read_output(&self, cursor: u64) -> OutputRead;
    fn write_stdin(&self, bytes: &[u8]) -> Result<(), TerminalError>;
    fn close_stdin(&self) -> Result<(), TerminalError>;
    fn cancel(&self, mode: CancellationMode) -> Result<(), TerminalError>;
    fn wait(&self, timeout: Option<Duration>) -> Result<SessionState, TerminalError>;
    fn summary(&self) -> SessionSummary;
}

/// Manager owning bounded terminal sessions and their lifecycles.
pub trait TerminalRunner {
    type Session: TerminalSessionHandle;

    fn create_session(&self, spec: CommandSpec) -> Result<SessionId, TerminalError>;
    fn start_session(&self, id: SessionId) -> Result<Self::Session, TerminalError>;

    fn spawn(&self, spec: CommandSpec) -> Result<Self::Session, TerminalError> {
        let id = self.create_session(spec)?;
        self.start_session(id)
    }

    fn get(&self, id: SessionId) -> Option<Self::Session>;
    fn list_summaries(&self) -> Vec<SessionSummary>;
    fn cancel_session(&self, id: SessionId, mode: CancellationMode) -> Result<(), TerminalError>;
    fn reap_finished(&self) -> usize;
}

/// Pinned workspace handle validating native directory identity and containment.
pub trait WorkspaceGuard {
    fn workspace(&self) -> &ProjectWorkspace;
    fn verify_identity(&self) -> Result<(), WorkspaceError>;
    fn resolve_path(&self, relative: &Path) -> Result<PathBuf, WorkspaceError>;
    fn resolve_dir(&self, relative: &Path) -> Result<PathBuf, WorkspaceError>;
    fn prepare_command(
        &self,
        request: WorkspaceCommandRequest,
        env_policy: &EnvPolicy,
    ) -> Result<CommandSpec, WorkspaceError>;
}

/// Registry for discovering, pinning, and resolving project workspaces by voice.
pub trait WorkspaceResolver {
    type Guard: WorkspaceGuard;

    fn register(
        &mut self,
        root: &Path,
        label: Option<String>,
        aliases: Vec<String>,
    ) -> Result<ProjectWorkspace, WorkspaceError>;
    fn unregister(&mut self, id: &WorkspaceId) -> Result<ProjectWorkspace, WorkspaceError>;
    fn get(&self, id: &WorkspaceId) -> Result<Self::Guard, WorkspaceError>;
    fn resolve_spoken(&self, query: &str) -> Result<Self::Guard, WorkspaceError>;
    fn list(&self) -> Vec<ProjectWorkspace>;
    fn discover_under(
        &self,
        root: &Path,
        options: &WorkspaceDiscoveryOptions,
    ) -> Result<DiscoveryPage, WorkspaceError>;
}
