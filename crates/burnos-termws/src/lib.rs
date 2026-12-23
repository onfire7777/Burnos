//! `burnos-termws`: Bounded pure-Rust terminal/process session lifecycle and
//! project-workspace tooling slice for voice-directed BurnOS 2.0.
//!
//! Scope boundaries:
//! - IN SCOPE: bounded argv-only process sessions, head+tail & incremental
//!   output streaming with ANSI/secret hygiene, cooperative & forced
//!   process-group cancellation, timeout & reaping, project-workspace
//!   discovery/voice-alias resolution, native directory identity & containment,
//!   and workspace-bound `CommandSpec` preparation.
//! - OUT OF SCOPE: agent scheduling/task queues/delegation, desktop UI/window
//!   adapters (AppKit/Win32/orb), full VT screen emulation, interactive shells,
//!   remote daemons, or non-Rust runtimes.

pub mod error;
pub mod terminal;
pub mod traits;
pub mod types;
pub mod workspace;

pub use error::{TermWsError, TerminalError, WorkspaceError};
pub use terminal::{LocalTerminalManager, LocalTerminalSession};
pub use traits::{TerminalRunner, TerminalSessionHandle, WorkspaceGuard, WorkspaceResolver};
pub use types::{
    CancelReason, CancellationMode, CancellationPolicy, CommandPolicy, CommandSpec,
    DirectoryIdentity, DiscoveredFolder, DiscoveryPage, EnvPolicy, ExitOutcome, OutputChunk,
    OutputLimits, OutputRead, OutputSnapshot, OutputStream, PathContainmentPolicy,
    ProjectWorkspace, SessionId, SessionState, SessionStateKind, SessionSummary, StreamSnapshot,
    WorkspaceCommandRequest, WorkspaceDiscoveryOptions, WorkspaceId, WorkspaceMetadata,
};
pub use workspace::{PinnedWorkspace, WorkspaceRegistry};

/// Prepare a validated workspace-bound command and spawn it in `runner`.
///
/// Re-verifies native directory identity and workspace path containment BEFORE
/// creating or spawning any OS process.
pub fn spawn_in_workspace<R, G>(
    runner: &R,
    guard: &G,
    request: WorkspaceCommandRequest,
    env_policy: &EnvPolicy,
) -> Result<R::Session, TermWsError>
where
    R: TerminalRunner,
    G: WorkspaceGuard,
{
    guard.verify_identity()?;
    let spec = guard.prepare_command(request, env_policy)?;
    let session = runner.spawn(spec)?;
    Ok(session)
}

/// Resolve a project workspace by spoken name, alias, or ID, validate its
/// identity and relative working directory, and launch a bounded terminal session.
pub fn spawn_in_spoken_workspace<R, W>(
    runner: &R,
    resolver: &W,
    workspace_query: &str,
    request: WorkspaceCommandRequest,
    env_policy: &EnvPolicy,
) -> Result<R::Session, TermWsError>
where
    R: TerminalRunner,
    W: WorkspaceResolver,
{
    let guard = resolver.resolve_spoken(workspace_query)?;
    spawn_in_workspace(runner, &guard, request, env_policy)
}
