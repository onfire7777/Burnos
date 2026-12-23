//! Bounded terminal session manager and handle with explicit lifecycle state
//! machine, nonblocking output/stdin monitor, cooperative/forced process-tree
//! cancellation, timeouts, and deterministic reaping.

use super::{Prepared, buffer::BoundedOutputBuffer, process::OwnedProcess};
use crate::{
    error::TerminalError,
    traits::{TerminalRunner, TerminalSessionHandle},
    types::{
        CancelReason, CancellationMode, CancellationPolicy, CommandSpec, OutputRead,
        OutputSnapshot, OutputStream, SessionId, SessionState, SessionStateKind, SessionSummary,
    },
};
use std::{
    collections::{BTreeMap, VecDeque},
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_STDIN_QUEUE_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 4096;
const MAX_READ_BYTES_PER_PASS: usize = 64 * 1024;
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Copy, Clone, Debug)]
struct CancelRequest {
    reason: CancelReason,
    mode: CancellationMode,
}

struct SessionRuntime {
    prepared: Option<Prepared>,
    state: SessionState,
    started_at: Option<Instant>,
    buffer: BoundedOutputBuffer,
    cached_snapshot: OutputSnapshot,
    last_snapshot_refresh: Option<Instant>,
    stdin_queue: VecDeque<u8>,
    stdin_closed: bool,
    cancel_request: Option<CancelRequest>,
    monitor: Option<JoinHandle<()>>,
}

struct SessionInner {
    id: SessionId,
    spec: CommandSpec,
    policy: CancellationPolicy,
    runtime: Mutex<SessionRuntime>,
    state_changed: Condvar,
    monitor_wake: Condvar,
}

impl SessionInner {
    fn new(id: SessionId, prepared: Prepared, policy: CancellationPolicy) -> Self {
        let spec = prepared.spec.clone();
        let buffer = BoundedOutputBuffer::new(spec.output_limits.clone());
        let cached_snapshot = buffer.snapshot();
        Self {
            id,
            spec,
            policy,
            runtime: Mutex::new(SessionRuntime {
                prepared: Some(prepared),
                state: SessionState::Pending,
                started_at: None,
                buffer,
                cached_snapshot,
                last_snapshot_refresh: None,
                stdin_queue: VecDeque::new(),
                stdin_closed: false,
                cancel_request: None,
                monitor: None,
            }),
            state_changed: Condvar::new(),
            monitor_wake: Condvar::new(),
        }
    }

    fn effective_timeout(&self) -> Duration {
        let requested = self.spec.timeout.unwrap_or(self.policy.default_timeout);
        requested.min(self.policy.max_timeout)
    }

    fn current_state(&self) -> SessionState {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        match &rt.state {
            SessionState::Running { pid, .. } => SessionState::Running {
                pid: *pid,
                started_elapsed: rt
                    .started_at
                    .map_or(Duration::ZERO, |started| started.elapsed()),
            },
            other => other.clone(),
        }
    }

    fn snapshot(&self) -> OutputSnapshot {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if rt.state.is_terminal() {
            let snap = rt.buffer.snapshot();
            rt.cached_snapshot = snap.clone();
            return snap;
        }
        let coalesce = self.spec.output_limits.snapshot_coalesce;
        let should_refresh = match rt.last_snapshot_refresh {
            None => true,
            Some(last) => last.elapsed() >= coalesce,
        };
        if should_refresh {
            rt.cached_snapshot = rt.buffer.snapshot();
            rt.last_snapshot_refresh = Some(Instant::now());
        }
        rt.cached_snapshot.clone()
    }

    fn read_output(&self, cursor: u64) -> OutputRead {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.buffer.read_output(cursor)
    }

    fn write_stdin(&self, bytes: &[u8]) -> Result<(), TerminalError> {
        if !self.spec.interactive_stdin || !self.spec.command_policy.allow_interactive_stdin {
            return Err(TerminalError::InputUnavailable {
                id: self.id,
                reason: "interactive stdin is disabled for this session".into(),
            });
        }
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(rt.state, SessionState::Running { .. }) {
            return Err(TerminalError::InputUnavailable {
                id: self.id,
                reason: "session is not running".into(),
            });
        }
        if rt.stdin_closed {
            return Err(TerminalError::InputUnavailable {
                id: self.id,
                reason: "stdin is already closed".into(),
            });
        }
        if rt.stdin_queue.len().saturating_add(bytes.len()) > MAX_STDIN_QUEUE_BYTES {
            return Err(TerminalError::InputUnavailable {
                id: self.id,
                reason: "stdin buffer is full".into(),
            });
        }
        rt.stdin_queue.extend(bytes);
        self.monitor_wake.notify_all();
        Ok(())
    }

    fn close_stdin(&self) -> Result<(), TerminalError> {
        if !self.spec.interactive_stdin || !self.spec.command_policy.allow_interactive_stdin {
            return Err(TerminalError::InputUnavailable {
                id: self.id,
                reason: "interactive stdin is disabled for this session".into(),
            });
        }
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(rt.state, SessionState::Running { .. }) {
            return Err(TerminalError::InputUnavailable {
                id: self.id,
                reason: "session is not running".into(),
            });
        }
        rt.stdin_closed = true;
        self.monitor_wake.notify_all();
        Ok(())
    }

    fn request_cancel(
        &self,
        reason: CancelReason,
        mode: CancellationMode,
    ) -> Result<(), TerminalError> {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        match &rt.state {
            SessionState::Pending => {
                rt.prepared.take();
                rt.buffer.finish(Duration::ZERO);
                rt.cached_snapshot = rt.buffer.snapshot();
                rt.state = SessionState::Cancelled {
                    reason,
                    mode,
                    outcome: None,
                    elapsed: Duration::ZERO,
                };
                self.state_changed.notify_all();
                Ok(())
            }
            SessionState::Running { .. } => {
                match rt.cancel_request {
                    None => {
                        rt.cancel_request = Some(CancelRequest { reason, mode });
                    }
                    Some(existing) => {
                        let upgraded_mode = if existing.mode == CancellationMode::Forced
                            || mode == CancellationMode::Forced
                        {
                            CancellationMode::Forced
                        } else {
                            CancellationMode::Cooperative
                        };
                        rt.cancel_request = Some(CancelRequest {
                            reason: existing.reason,
                            mode: upgraded_mode,
                        });
                    }
                }
                self.monitor_wake.notify_all();
                Ok(())
            }
            SessionState::Cancelled { .. } => Ok(()),
            SessionState::Exited { .. } | SessionState::Failed { .. } => {
                Err(TerminalError::InvalidStateTransition {
                    id: self.id,
                    from: rt.state.kind(),
                    to: SessionStateKind::Cancelled,
                })
            }
        }
    }

    fn wait(&self, timeout: Option<Duration>) -> Result<SessionState, TerminalError> {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = timeout.map(|d| Instant::now() + d);
        while !rt.state.is_terminal() {
            match deadline {
                None => {
                    rt = self
                        .state_changed
                        .wait(rt)
                        .unwrap_or_else(|e| e.into_inner());
                }
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        break;
                    }
                    let (next, _) = self
                        .state_changed
                        .wait_timeout(rt, end - now)
                        .unwrap_or_else(|e| e.into_inner());
                    rt = next;
                }
            }
        }
        let state = match &rt.state {
            SessionState::Running { pid, .. } => SessionState::Running {
                pid: *pid,
                started_elapsed: rt
                    .started_at
                    .map_or(Duration::ZERO, |started| started.elapsed()),
            },
            other => other.clone(),
        };
        Ok(state)
    }

    fn summary(&self) -> SessionSummary {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let (state, elapsed) = match &rt.state {
            SessionState::Pending => (SessionState::Pending, Duration::ZERO),
            SessionState::Running { pid, .. } => {
                let elapsed = rt
                    .started_at
                    .map_or(Duration::ZERO, |started| started.elapsed());
                (
                    SessionState::Running {
                        pid: *pid,
                        started_elapsed: elapsed,
                    },
                    elapsed,
                )
            }
            SessionState::Exited { outcome, elapsed } => (
                SessionState::Exited {
                    outcome: *outcome,
                    elapsed: *elapsed,
                },
                *elapsed,
            ),
            SessionState::Cancelled {
                reason,
                mode,
                outcome,
                elapsed,
            } => (
                SessionState::Cancelled {
                    reason: *reason,
                    mode: *mode,
                    outcome: *outcome,
                    elapsed: *elapsed,
                },
                *elapsed,
            ),
            SessionState::Failed { message, elapsed } => (
                SessionState::Failed {
                    message: message.clone(),
                    elapsed: *elapsed,
                },
                *elapsed,
            ),
        };
        let snap = rt.buffer.snapshot();
        let truncated = snap.stdout.clipped || snap.stderr.clipped || snap.dropped_chunks > 0;
        let last_lines = rt.buffer.tail_lines();
        let spoken_status = format_spoken_status(&self.spec.program, &state);
        SessionSummary {
            id: self.id,
            program: self.spec.program.clone(),
            working_dir: self.spec.working_dir.clone(),
            relative_cwd: self.spec.relative_cwd.clone(),
            workspace_id: self.spec.workspace_id.clone(),
            workspace_label: self.spec.workspace_label.clone(),
            state,
            elapsed,
            spoken_status,
            last_lines,
            truncated,
        }
    }

    fn join_monitor(&self) {
        let handle = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.monitor.take()
        };
        if let Some(join) = handle {
            let _ = join.join();
        }
    }
}

fn format_spoken_status(program: &str, state: &SessionState) -> String {
    let display_name = std::path::Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(program);
    match state {
        SessionState::Pending => format!("{display_name} is pending"),
        SessionState::Running { .. } => format!("{display_name} is running"),
        SessionState::Exited { outcome, .. } => {
            if outcome.success {
                format!("{display_name} finished successfully")
            } else if let Some(code) = outcome.code {
                format!("{display_name} exited with code {code}")
            } else if let Some(sig) = outcome.signal {
                format!("{display_name} terminated by signal {sig}")
            } else {
                format!("{display_name} exited with an error")
            }
        }
        SessionState::Cancelled { reason, .. } => match reason {
            CancelReason::TimedOut { .. } => format!("{display_name} was cancelled after timeout"),
            CancelReason::UserRequested | CancelReason::SessionDropped => {
                format!("{display_name} was cancelled")
            }
        },
        SessionState::Failed { message, .. } => {
            format!("{display_name} failed to start: {message}")
        }
    }
}

fn drain_pipe_pass(
    process: &mut OwnedProcess,
    stream: OutputStream,
    buf: &mut [u8],
    out: &mut Vec<u8>,
) -> Result<bool, TerminalError> {
    out.clear();
    let mut saw_eof = false;
    while out.len() < MAX_READ_BYTES_PER_PASS {
        match process.read(stream, buf)? {
            None => break,
            Some(0) => {
                saw_eof = true;
                break;
            }
            Some(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    Ok(saw_eof)
}

fn run_monitor(inner: Arc<SessionInner>, mut process: OwnedProcess, started_at: Instant) {
    let timeout = inner.effective_timeout();
    let grace = inner.policy.grace_period;
    let mut read_buf = [0u8; READ_CHUNK_BYTES];
    let mut stdout_batch = Vec::new();
    let mut stderr_batch = Vec::new();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut coop_sent_at: Option<Instant> = None;
    let mut forced_sent = false;
    let mut stdin_pipe_closed = !inner.spec.interactive_stdin;

    loop {
        let elapsed = started_at.elapsed();

        // 1. Drain pending nonblocking stdin writes and honor close request.
        if !stdin_pipe_closed {
            let (chunk, should_close) = {
                let rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                let take_len = rt.stdin_queue.len().min(READ_CHUNK_BYTES);
                let data: Vec<u8> = rt.stdin_queue.iter().take(take_len).copied().collect();
                (data, rt.stdin_closed && rt.stdin_queue.len() == take_len)
            };
            if !chunk.is_empty() {
                match process.write(&chunk) {
                    Ok(written) if written > 0 => {
                        let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                        rt.stdin_queue.drain(..written);
                        if rt.stdin_closed && rt.stdin_queue.is_empty() {
                            process.close_input();
                            stdin_pipe_closed = true;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        process.close_input();
                        stdin_pipe_closed = true;
                        let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                        rt.stdin_closed = true;
                        rt.stdin_queue.clear();
                    }
                }
            } else if should_close {
                process.close_input();
                stdin_pipe_closed = true;
            }
        }

        // 2. Drain stdout/stderr nonblockingly within bounded per-pass work.
        let mut read_err: Option<TerminalError> = None;
        if !stdout_eof {
            match drain_pipe_pass(
                &mut process,
                OutputStream::Stdout,
                &mut read_buf,
                &mut stdout_batch,
            ) {
                Ok(eof) => stdout_eof = eof,
                Err(err) => read_err = Some(err),
            }
        }
        if !stderr_eof && read_err.is_none() {
            match drain_pipe_pass(
                &mut process,
                OutputStream::Stderr,
                &mut read_buf,
                &mut stderr_batch,
            ) {
                Ok(eof) => stderr_eof = eof,
                Err(err) => read_err = Some(err),
            }
        }
        if !stdout_batch.is_empty() || !stderr_batch.is_empty() {
            let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if !stdout_batch.is_empty() {
                rt.buffer.push(OutputStream::Stdout, &stdout_batch, elapsed);
            }
            if !stderr_batch.is_empty() {
                rt.buffer.push(OutputStream::Stderr, &stderr_batch, elapsed);
            }
        }

        // 3. Check timeout and cancellation state.
        let cancel_req = {
            let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if rt.cancel_request.is_none() && elapsed >= timeout {
                rt.cancel_request = Some(CancelRequest {
                    reason: CancelReason::TimedOut { limit: timeout },
                    mode: if grace.is_zero() {
                        CancellationMode::Forced
                    } else {
                        CancellationMode::Cooperative
                    },
                });
            }
            rt.cancel_request
        };

        if let Some(req) = cancel_req {
            match req.mode {
                CancellationMode::Forced => {
                    if !forced_sent {
                        let _ = process.signal_forced();
                        forced_sent = true;
                    }
                }
                CancellationMode::Cooperative => {
                    if coop_sent_at.is_none() {
                        let _ = process.signal_cooperative();
                        coop_sent_at = Some(Instant::now());
                    } else if !forced_sent
                        && coop_sent_at.is_some_and(|sent| sent.elapsed() >= grace)
                    {
                        let _ = process.signal_forced();
                        forced_sent = true;
                    }
                }
            }
        }

        // 4. Poll process exit; once reaped, drain residual pipe output and finalize.
        match process.try_exit() {
            Ok(Some(outcome)) => {
                // Bounded final drain of kernel pipe buffers after leader exit + group teardown.
                for _ in 0..8 {
                    let mut drained_any = false;
                    if !stdout_eof
                        && let Ok(eof) = drain_pipe_pass(
                            &mut process,
                            OutputStream::Stdout,
                            &mut read_buf,
                            &mut stdout_batch,
                        )
                    {
                        stdout_eof = eof;
                        if !stdout_batch.is_empty() {
                            drained_any = true;
                            let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                            rt.buffer.push(
                                OutputStream::Stdout,
                                &stdout_batch,
                                started_at.elapsed(),
                            );
                        }
                    }
                    if !stderr_eof
                        && let Ok(eof) = drain_pipe_pass(
                            &mut process,
                            OutputStream::Stderr,
                            &mut read_buf,
                            &mut stderr_batch,
                        )
                    {
                        stderr_eof = eof;
                        if !stderr_batch.is_empty() {
                            drained_any = true;
                            let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                            rt.buffer.push(
                                OutputStream::Stderr,
                                &stderr_batch,
                                started_at.elapsed(),
                            );
                        }
                    }
                    if !drained_any || (stdout_eof && stderr_eof) {
                        break;
                    }
                }

                let final_elapsed = started_at.elapsed();
                let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.buffer.finish(final_elapsed);
                rt.cached_snapshot = rt.buffer.snapshot();
                rt.last_snapshot_refresh = Some(Instant::now());
                rt.stdin_closed = true;
                rt.stdin_queue.clear();
                rt.state = match rt.cancel_request {
                    Some(req) => SessionState::Cancelled {
                        reason: req.reason,
                        mode: if forced_sent {
                            CancellationMode::Forced
                        } else {
                            req.mode
                        },
                        outcome: Some(outcome),
                        elapsed: final_elapsed,
                    },
                    None => SessionState::Exited {
                        outcome,
                        elapsed: final_elapsed,
                    },
                };
                inner.state_changed.notify_all();
                return;
            }
            Ok(None) => {
                if let Some(err) = read_err {
                    let _ = process.signal_forced();
                    let final_elapsed = started_at.elapsed();
                    let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                    rt.buffer.finish(final_elapsed);
                    rt.cached_snapshot = rt.buffer.snapshot();
                    rt.state = SessionState::Failed {
                        message: err.to_string(),
                        elapsed: final_elapsed,
                    };
                    inner.state_changed.notify_all();
                    return;
                }
            }
            Err(err) => {
                let final_elapsed = started_at.elapsed();
                let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.buffer.finish(final_elapsed);
                rt.cached_snapshot = rt.buffer.snapshot();
                rt.state = SessionState::Failed {
                    message: err.to_string(),
                    elapsed: final_elapsed,
                };
                inner.state_changed.notify_all();
                return;
            }
        }

        // Wait briefly for next poll tick or immediate cancel/stdin wakeup.
        let rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if rt.stdin_queue.is_empty() && !(rt.stdin_closed && !stdin_pipe_closed) {
            let _ = inner
                .monitor_wake
                .wait_timeout(rt, MONITOR_POLL_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Cloneable handle to a session owned by [`LocalTerminalManager`].
#[derive(Clone)]
pub struct LocalTerminalSession {
    inner: Arc<SessionInner>,
}

impl std::fmt::Debug for LocalTerminalSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTerminalSession")
            .field("id", &self.inner.id)
            .field("state", &self.state())
            .finish()
    }
}

impl TerminalSessionHandle for LocalTerminalSession {
    fn id(&self) -> SessionId {
        self.inner.id
    }

    fn state(&self) -> SessionState {
        self.inner.current_state()
    }

    fn snapshot(&self) -> OutputSnapshot {
        self.inner.snapshot()
    }

    fn read_output(&self, cursor: u64) -> OutputRead {
        self.inner.read_output(cursor)
    }

    fn write_stdin(&self, bytes: &[u8]) -> Result<(), TerminalError> {
        self.inner.write_stdin(bytes)
    }

    fn close_stdin(&self) -> Result<(), TerminalError> {
        self.inner.close_stdin()
    }

    fn cancel(&self, mode: CancellationMode) -> Result<(), TerminalError> {
        self.inner.request_cancel(CancelReason::UserRequested, mode)
    }

    fn wait(&self, timeout: Option<Duration>) -> Result<SessionState, TerminalError> {
        self.inner.wait(timeout)
    }

    fn summary(&self) -> SessionSummary {
        self.inner.summary()
    }
}

/// Bounded local terminal/process session manager.
pub struct LocalTerminalManager {
    policy: CancellationPolicy,
    max_sessions: usize,
    next_id: AtomicU64,
    sessions: Mutex<BTreeMap<SessionId, Arc<SessionInner>>>,
}

impl Default for LocalTerminalManager {
    fn default() -> Self {
        Self::new(CancellationPolicy::default(), 16)
    }
}

impl std::fmt::Debug for LocalTerminalManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTerminalManager")
            .field("policy", &self.policy)
            .field("max_sessions", &self.max_sessions)
            .finish()
    }
}

impl LocalTerminalManager {
    pub fn new(cancellation_policy: CancellationPolicy, max_sessions: usize) -> Self {
        Self {
            policy: cancellation_policy,
            max_sessions: max_sessions.max(1),
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(BTreeMap::new()),
        }
    }
}

impl Drop for LocalTerminalManager {
    fn drop(&mut self) {
        let active: Vec<Arc<SessionInner>> = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *map).into_values().collect()
        };
        for session in active {
            let _ = session.request_cancel(CancelReason::SessionDropped, CancellationMode::Forced);
            session.join_monitor();
        }
    }
}

impl TerminalRunner for LocalTerminalManager {
    type Session = LocalTerminalSession;

    fn create_session(&self, spec: CommandSpec) -> Result<SessionId, TerminalError> {
        let prepared = Prepared::new(spec)?;
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let active_count = sessions
            .values()
            .filter(|s| !s.current_state().is_terminal())
            .count();
        if active_count >= self.max_sessions {
            return Err(TerminalError::SessionLimitReached {
                limit: self.max_sessions,
            });
        }
        let id = SessionId::new(self.next_id.fetch_add(1, Ordering::Relaxed));
        let inner = Arc::new(SessionInner::new(id, prepared, self.policy.clone()));
        sessions.insert(id, inner);
        Ok(id)
    }

    fn start_session(&self, id: SessionId) -> Result<Self::Session, TerminalError> {
        let inner = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .get(&id)
                .cloned()
                .ok_or(TerminalError::SessionNotFound { id })?
        };

        let mut rt = inner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(rt.state, SessionState::Pending) {
            return Err(TerminalError::InvalidStateTransition {
                id,
                from: rt.state.kind(),
                to: SessionStateKind::Running,
            });
        }

        let Some(prepared) = rt.prepared.take() else {
            return Err(TerminalError::InvalidStateTransition {
                id,
                from: rt.state.kind(),
                to: SessionStateKind::Running,
            });
        };

        if let Err(err) = prepared.recheck() {
            rt.buffer.finish(Duration::ZERO);
            rt.cached_snapshot = rt.buffer.snapshot();
            rt.state = SessionState::Failed {
                message: err.to_string(),
                elapsed: Duration::ZERO,
            };
            inner.state_changed.notify_all();
            return Err(err);
        }

        let mut cmd = Command::new(&prepared.program);
        cmd.args(&prepared.spec.args)
            .current_dir(&prepared.spec.working_dir)
            .env_clear()
            .envs(&prepared.spec.env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if prepared.spec.interactive_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            });

        let process = match OwnedProcess::spawn(&mut cmd, inner.policy.kill_process_group) {
            Ok(proc) => proc,
            Err(err) => {
                rt.buffer.finish(Duration::ZERO);
                rt.cached_snapshot = rt.buffer.snapshot();
                rt.state = SessionState::Failed {
                    message: err.to_string(),
                    elapsed: Duration::ZERO,
                };
                inner.state_changed.notify_all();
                return Err(err);
            }
        };

        let pid = process.pid();
        let started_at = Instant::now();
        rt.started_at = Some(started_at);
        rt.state = SessionState::Running {
            pid,
            started_elapsed: Duration::ZERO,
        };

        let monitor_inner = Arc::clone(&inner);
        let monitor = thread::Builder::new()
            .name(format!("burnos-termws-{}", id.as_u64()))
            .spawn(move || run_monitor(monitor_inner, process, started_at))
            .map_err(|err| {
                let term_err = TerminalError::io("spawn monitor thread", err);
                rt.buffer.finish(Duration::ZERO);
                rt.cached_snapshot = rt.buffer.snapshot();
                rt.state = SessionState::Failed {
                    message: term_err.to_string(),
                    elapsed: Duration::ZERO,
                };
                inner.state_changed.notify_all();
                term_err
            })?;
        rt.monitor = Some(monitor);
        drop(rt);

        Ok(LocalTerminalSession { inner })
    }

    fn get(&self, id: SessionId) -> Option<Self::Session> {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&id)
            .cloned()
            .map(|inner| LocalTerminalSession { inner })
    }

    fn list_summaries(&self) -> Vec<SessionSummary> {
        let list: Vec<Arc<SessionInner>> = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions.values().cloned().collect()
        };
        list.into_iter().map(|s| s.summary()).collect()
    }

    fn cancel_session(&self, id: SessionId, mode: CancellationMode) -> Result<(), TerminalError> {
        let inner = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .get(&id)
                .cloned()
                .ok_or(TerminalError::SessionNotFound { id })?
        };
        inner.request_cancel(CancelReason::UserRequested, mode)
    }

    fn reap_finished(&self) -> usize {
        let reaped: Vec<Arc<SessionInner>> = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let done_ids: Vec<SessionId> = sessions
                .iter()
                .filter_map(|(id, inner)| inner.current_state().is_terminal().then_some(*id))
                .collect();
            done_ids
                .into_iter()
                .filter_map(|id| sessions.remove(&id))
                .collect()
        };
        let count = reaped.len();
        for session in reaped {
            session.join_monitor();
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_support::TempDir;

    #[test]
    fn rejects_shell_wrappers_unsafe_args_and_invalid_working_dir() {
        let tmp = TempDir::new("session-validate");
        let mgr = LocalTerminalManager::default();

        for shell in [
            "sh",
            "bash",
            "/bin/sh",
            "cmd.exe",
            "powershell",
            "sudo",
            "env",
        ] {
            let spec = CommandSpec::new(shell, tmp.path()).with_args(["-c", "echo hi"]);
            assert!(
                matches!(
                    mgr.create_session(spec),
                    Err(TerminalError::InvalidCommand { .. })
                ),
                "expected shell rejection for {shell}"
            );
        }

        let bad_arg = CommandSpec::new("/bin/echo", tmp.path()).with_args(["ok;bad"]);
        assert!(matches!(
            mgr.create_session(bad_arg),
            Err(TerminalError::InvalidCommand { .. })
        ));

        let missing_dir = CommandSpec::new("/bin/echo", tmp.path().join("does-not-exist"));
        assert!(matches!(
            mgr.create_session(missing_dir),
            Err(TerminalError::InvalidWorkingDirectory { .. })
        ));

        let missing_prog = CommandSpec::new("definitely-missing-burnos-binary-xyz", tmp.path());
        assert!(matches!(
            mgr.create_session(missing_prog),
            Err(TerminalError::ProgramNotFound { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn pending_session_can_be_cancelled_and_reaped_without_spawning() {
        let tmp = TempDir::new("session-pending-cancel");
        let mgr = LocalTerminalManager::default();
        let spec = CommandSpec::new("/bin/echo", tmp.path()).with_args(["hello"]);
        let id = mgr.create_session(spec).unwrap();
        assert_eq!(mgr.get(id).unwrap().state(), SessionState::Pending);

        mgr.cancel_session(id, CancellationMode::Cooperative)
            .unwrap();
        let state = mgr.get(id).unwrap().state();
        assert!(matches!(
            state,
            SessionState::Cancelled {
                reason: CancelReason::UserRequested,
                outcome: None,
                ..
            }
        ));
        assert!(matches!(
            mgr.start_session(id),
            Err(TerminalError::InvalidStateTransition { .. })
        ));
        assert_eq!(mgr.reap_finished(), 1);
        assert!(mgr.get(id).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn enforces_active_session_limit_and_runs_bounded_command() {
        let tmp = TempDir::new("session-limit");
        let mgr = LocalTerminalManager::new(CancellationPolicy::default(), 1);
        let first = CommandSpec::new("/bin/echo", tmp.path()).with_args(["one"]);
        let second = CommandSpec::new("/bin/echo", tmp.path()).with_args(["two"]);

        let id = mgr.create_session(first).unwrap();
        assert!(matches!(
            mgr.create_session(second),
            Err(TerminalError::SessionLimitReached { limit: 1 })
        ));

        let session = mgr.start_session(id).unwrap();
        let state = session.wait(Some(Duration::from_secs(3))).unwrap();
        assert_eq!(state.exit_code(), Some(0));
        assert_eq!(session.snapshot().stdout.text, "one\n");
        assert_eq!(mgr.reap_finished(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn cooperative_and_forced_cancel_and_timeout_terminate_sleep() {
        let tmp = TempDir::new("session-cancel");
        let mgr = LocalTerminalManager::new(
            CancellationPolicy {
                default_timeout: Duration::from_millis(80),
                grace_period: Duration::from_millis(40),
                ..CancellationPolicy::default()
            },
            2,
        );

        let timed = mgr
            .spawn(CommandSpec::new("/bin/sleep", tmp.path()).with_args(["10"]))
            .unwrap();
        let timed_state = timed.wait(Some(Duration::from_secs(3))).unwrap();
        assert!(matches!(
            timed_state,
            SessionState::Cancelled {
                reason: CancelReason::TimedOut { .. },
                ..
            }
        ));

        let forced = mgr
            .spawn(
                CommandSpec::new("/bin/sleep", tmp.path())
                    .with_args(["10"])
                    .with_timeout(Duration::from_secs(10)),
            )
            .unwrap();
        forced.cancel(CancellationMode::Forced).unwrap();
        let forced_state = forced.wait(Some(Duration::from_secs(3))).unwrap();
        assert!(matches!(
            forced_state,
            SessionState::Cancelled {
                reason: CancelReason::UserRequested,
                mode: CancellationMode::Forced,
                ..
            }
        ));
        assert_eq!(mgr.reap_finished(), 2);
    }
}
