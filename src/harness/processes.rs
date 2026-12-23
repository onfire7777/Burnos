//! Live local terminal state. Jobs own the durable outcome. Snapshots stay
//! in RAM, and no process output ever routes through the command parser.
use super::*;
mod follow;
mod input;
mod launch;
pub(super) use follow::diagnostic;
pub(super) use input::Entry;

/// Cancellation stays asynchronous while the orb is in use. On shutdown
/// the last worker must be allowed to drop its process group before the
/// main thread exits. Stopped commands still count until cleanup finishes.
pub(super) struct Workers {
    lifetime: Option<Arc<Sender<()>>>,
    closed: Receiver<()>,
}
impl Default for Workers {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            lifetime: Some(Arc::new(tx)),
            closed: rx,
        }
    }
}
impl Workers {
    pub(super) fn active(&self) -> bool {
        self.lifetime
            .as_ref()
            .is_some_and(|w| Arc::strong_count(w) > 1)
    }
    pub(super) fn spawn(&self, run: impl FnOnce() + Send + 'static) {
        let token = self.lifetime.clone();
        std::thread::spawn(move || {
            let _active = token;
            run();
        });
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.lifetime.take();
        // A stalled OS operation must not strand app shutdown forever.
        let _ = self.closed.recv_timeout(Duration::from_secs(2));
    }
}

pub(super) fn version_request(line: &str) -> Option<&'static str> {
    let request = commands::polite(line);
    let tool = request
        .strip_prefix("what version of ")
        .and_then(|s| s.strip_suffix(" do i have"))
        .or_else(|| {
            request
                .strip_prefix("show the ")
                .or_else(|| request.strip_prefix("show "))
                .unwrap_or(request)
                .strip_suffix(" version")
        })?;
    version_command(tool)
}

pub(super) fn version_command(tool: &str) -> Option<&'static str> {
    match tool {
        "rust" | "rust c" | "rustc" => Some("rustc --version"),
        "git" => Some("git --version"),
        "cargo" => Some("cargo --version"),
        "python" | "python three" | "python 3" => Some(if cfg!(windows) {
            "python --version"
        } else {
            "python3 --version"
        }),
        "node" | "node js" | "node.js" => Some("node --version"),
        "go" | "golang" => Some("go version"),
        "deno" => Some("deno --version"),
        "bun" => Some("bun --version"),
        "dot net" | ".net" => Some("dotnet --version"),
        "uv" | "u v" => Some("uv --version"),
        _ => None,
    }
}

fn latest(output: &str) -> String {
    let mut selected = last_lines(output, 5);
    selected.reverse();
    format!("Latest first.\n{}", selected.join("\n"))
}

fn last_lines(output: &str, limit: usize) -> Vec<String> {
    let mut lines: Vec<String> = output
        .lines()
        .rev()
        .map(str::trim_end)
        .filter(|s| !s.is_empty())
        .take(limit)
        .map(|line| clip(line, 250))
        .collect();
    lines.reverse();
    lines
}

fn display_lines(m: &tools::Monitor) -> Vec<String> {
    let text = m.current();
    if m.frame().is_some() {
        let lines: Vec<_> = text.lines().collect();
        if let Some(i) = lines
            .iter()
            .position(|s| s.starts_with("▸ "))
            .or_else(|| lines.iter().position(|s| s.starts_with("› ")))
        {
            let first = i.saturating_sub(2).min(lines.len().saturating_sub(5));
            return lines[first..]
                .iter()
                .take(5)
                .map(|s| clip(s, 250))
                .collect();
        }
    }
    last_lines(&text, 5)
}

impl Harness {
    pub(super) fn watched(&self, job: &Job) -> Result<Reply> {
        let monitor = self
            .monitors
            .get(&job.id)
            .ok_or("That process is no longer running.")?;
        let terminal = job.terminal.ok_or("That task has no terminal.")?;
        let seconds = monitor.started.elapsed().as_secs();
        let mut reply = Reply::new(
            Card::Terminal,
            format!("Task {} running in terminal {terminal}.", job.id),
        );
        if seconds > 0 {
            reply.spoken = format!("Task {} has been running for {seconds} seconds.", job.id);
        }
        reply.view = View::Process {
            task: job.id,
            console: monitor.frame().is_some(),
            accepts_input: monitor.accepts_input() && monitor.frame().is_none_or(|f| !f.protected),
            terminal,
            seconds,
            program: job.goal.clone(),
            folder: if job.cwd.as_os_str().is_empty() {
                "Workspace".to_owned()
            } else {
                format!("Workspace/{}", job.cwd.display())
            },
            lines: display_lines(monitor),
        };
        Ok(reply)
    }

    pub(crate) fn refresh_process(&self, reply: &mut Reply) -> bool {
        let View::Process {
            task,
            seconds,
            accepts_input,
            console,
            lines,
            ..
        } = &mut reply.view
        else {
            return false;
        };
        let Some(m) = self.monitors.get(task) else {
            return false;
        };
        *seconds = m.started.elapsed().as_secs();
        *console = m.frame().is_some();
        *accepts_input = m.accepts_input() && m.frame().is_none_or(|f| !f.protected);
        *lines = display_lines(m);
        true
    }

    pub(super) fn active_terminal_job(&self, terminal: u64) -> Result<Option<&Job>> {
        let mut active = self.profile().jobs.iter().rev().filter(|j| {
            j.terminal == Some(terminal)
                && j.status == Status::Running
                && self.monitors.contains_key(&j.id)
        });
        let first = active.next();
        if active.next().is_some() {
            return Err("Several commands are running in that terminal. Say show tasks, then watch task or stop task with its number.".into());
        }
        Ok(first)
    }

    pub(super) fn running_output(&self, job: &Job, tail: bool) -> Result<Reply> {
        let m = self
            .monitors
            .get(&job.id)
            .ok_or("That task has no live output.")?;
        let mut report = m.current();
        if report.trim().is_empty() {
            report = "No output yet.".into()
        } else if tail {
            report = latest(&report)
        }
        Ok(Reply::new(
            Card::Terminal,
            format!("Task {} running.\n{report}", job.id),
        ))
    }

    pub(super) fn process_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        if let Some(n) = suffix(line, &["watch task ", "watch process "]) {
            let id = number(n).ok_or("Say the running task number.")?;
            let job = self.select(Some(id), false)?;
            return self.watched(job).map(Some);
        }
        let (action, which) = if matches!(
            line,
            "watch the terminal"
                | "watch terminal"
                | "show terminal"
                | "show the terminal"
                | "terminal status"
                | "whats running in the terminal"
                | "whats happening in the terminal"
        ) {
            ("watch", None)
        } else if matches!(
            line,
            "stop terminal"
                | "stop the terminal"
                | "stop the command"
                | "stop command"
                | "cancel command"
                | "cancel the command"
                | "stop the process"
        ) {
            ("stop", None)
        } else if matches!(
            line,
            "read the output"
                | "read output"
                | "show output"
                | "terminal output"
                | "read live output"
                | "read the live output"
                | "show live output"
                | "read the terminal output"
        ) {
            ("output", None)
        } else if matches!(
            line,
            "read the latest output"
                | "read latest output"
                | "read the last few lines"
                | "read the last lines"
        ) {
            ("tail", None)
        } else if let Some(n) = suffix(
            line,
            &[
                "watch terminal ",
                "show terminal ",
                "whats happening in terminal ",
                "whats running in terminal ",
            ],
        ) {
            ("watch", Some(n))
        } else if let Some(n) = suffix(line, &["stop terminal ", "cancel terminal "]) {
            ("stop", Some(n))
        } else if let Some(n) = suffix(
            line,
            &[
                "read terminal ",
                "read output from terminal ",
                "read the output from terminal ",
            ],
        ) {
            ("output", Some(n.trim_end_matches(" output")))
        } else {
            return Ok(None);
        };
        let id = if let Some(n) = which {
            number(n.trim_start_matches("number ")).ok_or("Say the terminal number.")?
        } else {
            self.profile()
                .current
                .ok_or("No terminal is open. Say open a terminal.")?
        };
        let t = self
            .profile()
            .terminals
            .get(&id)
            .ok_or("That terminal is not open.")?;
        if let Some(j) = self.active_terminal_job(id)? {
            return match action {
                "watch" => self.watched(j).map(Some),
                "stop" => {
                    let job = j.id;
                    self.cancel(job, false)?;
                    self.bump_speech();
                    Ok(Some(Reply::new(
                        Card::Terminal,
                        format!(
                            "Stop requested for task {job} in terminal {id}. Check for changes."
                        ),
                    )))
                }
                _ => self.running_output(j, action == "tail").map(Some),
            };
        }
        let text = match action {
            "watch" | "stop" => format!("Terminal {id} is idle. Say read terminal {id} output."),
            _ if t.last.is_empty() => "No output yet.".to_owned(),
            "tail" => latest(&t.last),
            _ => t.last.clone(),
        };
        Ok(Some(Reply::new(Card::Terminal, text)))
    }
}


/// Run an already validated, already confirmed closed-input program through
/// the terminal crate. Pipe and console launches keep the existing runner so
/// reviewed input and the console screen stay attached.
pub(super) fn execute_bounded(
    program: &Program,
    root: &Path,
    cwd: &Path,
    cancel: &Cancel,
    monitor: &tools::Monitor,
) -> Result<(bool, String)> {
    if !program.closed_input() {
        return tools::execute_with_output(program, root, cwd, cancel, monitor);
    }
    if cancel.load(Ordering::Acquire) {
        return Err("Stopped before launch".into());
    }
    let dir = program.reviewed_directory(root, cwd)?;
    let canonical_root = root.canonicalize()?;
    let relative = dir
        .strip_prefix(&canonical_root)
        .or_else(|_| dir.strip_prefix(root))
        .map_err(|_| "The terminal folder changed. Please review it again.")?
        .to_path_buf();
    let mut registry = burnos_termws::WorkspaceRegistry::default();
    let workspace = burnos_termws::WorkspaceResolver::register(
        &mut registry,
        root,
        None,
        Vec::new(),
    )
    .map_err(|e| e.to_string())?;
    let pinned = crate::store::pin_registered(&registry, &workspace.id)?;
    let launch = proxy_target(program.launch_name(), root).unwrap_or_else(|| program.launch_name().to_owned());
    let mut request = burnos_termws::WorkspaceCommandRequest::new(launch)
        .with_args(program.launch_args().iter().cloned())
        .with_timeout(program.launch_timeout());
    if !relative.as_os_str().is_empty() {
        request = request.with_relative_cwd(relative);
    }
    let path = launch_path(root)?;
    request.extra_env.insert("PATH".into(), path);
    for key in [
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "SDKROOT",
        "DEVELOPER_DIR",
    ] {
        if let Ok(value) = std::env::var(key) {
            request.extra_env.insert(key.into(), value);
        }
    }
    let manager = burnos_termws::LocalTerminalManager::default();
    let session = burnos_termws::spawn_in_workspace(
        &manager,
        &pinned,
        request,
        &burnos_termws::EnvPolicy::default(),
    )
    .map_err(|e| e.to_string())?;
    let started = std::time::Instant::now();
    let mut cursor = 0;
    let mut live = String::new();
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = burnos_termws::TerminalSessionHandle::cancel(
                &session,
                burnos_termws::CancellationMode::Forced,
            );
            return Err("Process stopped. Check any effects already made.".into());
        }
        if started.elapsed() >= program.launch_timeout() {
            let _ = burnos_termws::TerminalSessionHandle::cancel(
                &session,
                burnos_termws::CancellationMode::Forced,
            );
            return Err("Process timed out. Check any effects already made.".into());
        }
        let state = burnos_termws::TerminalSessionHandle::wait(
            &session,
            Some(Duration::from_millis(40)),
        )
        .map_err(|e| e.to_string())?;
        let read = burnos_termws::TerminalSessionHandle::read_output(&session, cursor);
        cursor = read.next_cursor;
        for chunk in read.chunks {
            live.push_str(&chunk.text);
        }
        if !state.is_terminal() {
            monitor.publish(live.clone());
            continue;
        }
        let snapshot = burnos_termws::TerminalSessionHandle::snapshot(&session);
        let stdout = snapshot.stdout.text;
        let stderr = snapshot.stderr.text;
        let text = if stdout.is_empty() {
            stderr
        } else if stderr.is_empty() {
            stdout
        } else if stdout.ends_with('\n') {
            format!("{stdout}{stderr}")
        } else {
            format!("{stdout}\n{stderr}")
        };
        return match state {
            burnos_termws::SessionState::Exited { outcome, .. } => {
                let status = match outcome.code {
                    Some(code) => format!("exit status: {code}"),
                    None => "exit status: signal".into(),
                };
                let message = if text.is_empty() {
                    status
                } else {
                    format!("{status}\n{text}")
                };
                Ok((outcome.success, clip(&message, tools::OUTPUT)))
            }
            burnos_termws::SessionState::Cancelled { reason, .. } => {
                if matches!(reason, burnos_termws::CancelReason::TimedOut { .. }) {
                    Err("Process timed out. Check any effects already made.".into())
                } else {
                    Err("Process stopped. Check any effects already made.".into())
                }
            }
            burnos_termws::SessionState::Failed { message, .. } => Err(message.into()),
            _ => Err("The terminal session ended before a result.".into()),
        };
    }
}

fn launch_path(root: &Path) -> Result<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut folders: Vec<_> = std::env::split_paths(&path)
        .filter(|p| p.is_absolute() && !p.starts_with(root))
        .collect();
    if let Some(dir) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|d| d.join(".cargo")))
    {
        folders.push(dir.join("bin"));
    }
    #[cfg(target_os = "macos")]
    folders.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    let joined = std::env::join_paths(folders)?;
    joined
        .into_string()
        .map_err(|_| "The program search path is not valid text.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use std::fs;

    #[test]
    fn bounded_closed_program_runs_through_terminal_workspace() {
        let root = store::fixture();
        fs::create_dir_all(&root).unwrap();
        let program = Program::explicit(&root, "git --version", tools::TerminalMode::Closed).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let monitor = tools::Monitor::default();
        let (ok, text) = execute_bounded(&program, &root, Path::new(""), &cancel, &monitor).unwrap();
        assert!(ok, "{text}");
        assert!(text.contains("git version"), "{text}");
        fs::remove_dir_all(root).unwrap();
    }
}

fn proxy_target(name: &str, root: &Path) -> Option<String> {
    if name.contains(['/', '\\']) {
        return None;
    }
    let filename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = launch_path(root).ok()?;
    let found = std::env::split_paths(&path)
        .map(|dir| dir.join(&filename))
        .find(|file| file.is_file())?;
    let resolved = found.canonicalize().ok()?;
    let stem = resolved.file_stem()?.to_str()?;
    if !stem.eq_ignore_ascii_case("rustup") || name.eq_ignore_ascii_case("rustup") {
        return None;
    }
    let toolchain = std::env::var("RUSTUP_TOOLCHAIN").ok().or_else(|| {
        let home = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|dir| dir.join(".rustup")))?;
        let text = std::fs::read_to_string(home.join("settings.toml")).ok()?;
        text.lines().find_map(|line| {
            let line = line.trim();
            let value = line.strip_prefix("default_toolchain")?.trim().strip_prefix('=')?.trim();
            Some(value.trim_matches('"').to_owned())
        })
    })?;
    let home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|dir| dir.join(".rustup")))?;
    let real = home.join("toolchains").join(toolchain).join("bin").join(filename);
    real.is_file().then(|| real.to_string_lossy().into_owned())
}
