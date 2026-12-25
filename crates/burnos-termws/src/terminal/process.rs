//! A single owner reserves the process identity through teardown. Never
//! signal by a cached PID after wait. This controls ordinary descendants,
//! not a deliberately detached process or the child's filesystem access.
use crate::{ExitOutcome, OutputStream, TerminalError};
use std::{
    io::{self, Read, Write},
    process::{Child, ChildStdin, Command, ExitStatus},
    sync::Mutex,
};

#[derive(Debug)]
pub struct OwnedProcess {
    child: Child,
    stdin: Mutex<Option<ChildStdin>>,
    group: platform::Group,
    outcome: Option<ExitOutcome>,
}

impl OwnedProcess {
    /// Low-level ownership primitive for an already approved, configured
    /// command. Use `LocalTerminalManager` for command validation and capture.
    pub fn spawn(command: &mut Command, kill_process_group: bool) -> Result<Self, TerminalError> {
        let (mut child, group) = platform::launch(command, kill_process_group).map_err(|e| {
            TerminalError::SpawnFailed {
                program: command.get_program().to_string_lossy().into_owned(),
                message: e.to_string(),
            }
        })?;
        // Establish the drop guard before any further fallible setup.
        let stdin = Mutex::new(child.stdin.take());
        let owner = Self {
            child,
            stdin,
            group,
            outcome: None,
        };
        platform::configure(&owner).map_err(|e| TerminalError::io("configure child pipes", e))?;
        Ok(owner)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn signal_cooperative(&self) -> Result<(), TerminalError> {
        self.signal(false)
    }
    pub fn signal_forced(&self) -> Result<(), TerminalError> {
        self.signal(true)
    }

    fn signal(&self, force: bool) -> Result<(), TerminalError> {
        if self.outcome.is_some() {
            return Err(TerminalError::io(
                "signal",
                io::Error::other("process already reaped"),
            ));
        }
        platform::signal(self, force).map_err(|e| TerminalError::io("terminate process", e))
    }

    pub fn try_exit(&mut self) -> Result<Option<ExitOutcome>, TerminalError> {
        if self.outcome.is_none()
            && let Some(status) =
                platform::poll(self).map_err(|e| TerminalError::io("reap child", e))?
        {
            #[cfg(unix)]
            use std::os::unix::process::ExitStatusExt;
            self.outcome = Some(ExitOutcome {
                code: status.code(),
                success: status.success(),
                #[cfg(unix)]
                signal: status.signal(),
                #[cfg(windows)]
                signal: None,
            });
            self.close_input();
        }
        Ok(self.outcome)
    }

    pub(super) fn close_input(&self) {
        let _ = self.take_input();
    }

    fn take_input(&self) -> bool {
        self.stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_some()
    }

    /// One nonblocking write. The monitor keeps any unwritten suffix.
    pub(super) fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        let mut input = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let pipe = input.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        match pipe.write(bytes) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(0)
            }
            result => result,
        }
    }

    /// None means temporarily empty; Some(0) means EOF.
    pub(super) fn read(
        &mut self,
        stream: OutputStream,
        buf: &mut [u8],
    ) -> Result<Option<usize>, TerminalError> {
        let result = match stream {
            OutputStream::Stdout => self
                .child
                .stdout
                .as_mut()
                .map(|pipe| platform::read(pipe, buf)),
            OutputStream::Stderr => self
                .child
                .stderr
                .as_mut()
                .map(|pipe| platform::read(pipe, buf)),
        };
        match result {
            None => Ok(Some(0)),
            Some(Ok(n)) => Ok(Some(n)),
            Some(Err(e)) => match e.kind() {
                io::ErrorKind::BrokenPipe => Ok(Some(0)),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
                _ => Err(TerminalError::io("read child pipe", e)),
            },
        }
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if self.outcome.is_none() {
            self.close_input();
            platform::terminate(self);
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::{io::AsRawFd, process::CommandExt};
    pub(super) type Group = bool;
    pub(super) fn launch(cmd: &mut Command, group: bool) -> io::Result<(Child, Group)> {
        Ok((cmd.process_group(0).spawn()?, group))
    }
    pub(super) fn configure(process: &OwnedProcess) -> io::Result<()> {
        let stdin = process.stdin.lock().unwrap_or_else(|e| e.into_inner());
        for fd in [
            stdin.as_ref().map(AsRawFd::as_raw_fd),
            process.child.stdout.as_ref().map(AsRawFd::as_raw_fd),
            process.child.stderr.as_ref().map(AsRawFd::as_raw_fd),
        ]
        .into_iter()
        .flatten()
        {
            // SAFETY: The pipe owner outlives both operations. Preserve other flags.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    pub(super) fn read(pipe: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
        pipe.read(buf)
    }
    pub(super) fn signal(process: &OwnedProcess, force: bool) -> io::Result<()> {
        let pid = process.pid() as libc::pid_t;
        if pid <= 1 {
            return Err(io::Error::other("invalid child pid"));
        }
        let target = if process.group { -pid } else { pid };
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: process_group(0) made the unreaped child its own leader.
        if unsafe { libc::kill(target, sig) } != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(e);
            }
        }
        Ok(())
    }
    fn exited(process: &OwnedProcess) -> io::Result<bool> {
        loop {
            // SAFETY: waitid writes a child record into valid storage. A zero
            // PID also handles systems leaving it untouched on WNOHANG.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::waitid(
                    libc::P_PID,
                    process.pid() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            } == 0
            {
                // SAFETY: WEXITED selects the SIGCHLD fields of siginfo_t.
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
    pub(super) fn poll(process: &mut OwnedProcess) -> io::Result<Option<ExitStatus>> {
        if !exited(process)? {
            return Ok(None);
        }
        // A helper can hold both pipes open even after a successful leader exit.
        if process.group {
            // Darwin can return EPERM for a group containing just the
            // unreaped zombie. Only accept that result after WNOWAIT
            // confirmed the leader's exit, never for live cancellation.
            if let Err(e) = signal(process, true)
                && !(cfg!(target_vendor = "apple") && e.raw_os_error() == Some(libc::EPERM))
            {
                return Err(e);
            }
        }
        process.child.wait().map(Some)
    }
    pub(super) fn terminate(process: &mut OwnedProcess) {
        // Do not send a numeric signal if some external reaper took the PID.
        if matches!(exited(process),Err(e) if e.raw_os_error()==Some(libc::ECHILD)) {
            return;
        }
        if signal(process, true).is_err() {
            let _ = process.child.kill();
        }
        let _ = process.child.wait();
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::{ChildExt, CommandExt},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::{
            JobObjects::{
                AssignProcessToJobObject, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Pipes::{PIPE_NOWAIT, PeekNamedPipe, SetNamedPipeHandleState},
            Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread, TerminateProcess},
        },
    };
    pub(super) type Group = Option<OwnedHandle>;

    // The frozen windows-sys feature set omits Win32_Security. This single
    // system declaration uses only null security attributes and a null name.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const std::ffi::c_void, name: *const u16) -> HANDLE;
    }
    fn new_job() -> io::Result<OwnedHandle> {
        // SAFETY: unnamed, non-inheritable job with default security attributes.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: take sole ownership of the fresh non-null handle.
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits and its size correspond to this job information class.
        if unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
    pub(super) fn launch(cmd: &mut Command, group: bool) -> io::Result<(Child, Group)> {
        let job = group.then(new_job).transpose()?;
        let mut child = cmd
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        // SAFETY: all handles stay live. No user code runs before assignment.
        let result = unsafe {
            if let Some(j) = &job
                && AssignProcessToJobObject(j.as_raw_handle(), child.as_raw_handle()) == 0
            {
                Err(io::Error::last_os_error())
            } else {
                match ResumeThread(child.main_thread_handle().as_raw_handle()) {
                    1 => Ok(()),
                    u32::MAX => Err(io::Error::last_os_error()),
                    _ => Err(io::Error::other("unexpected suspension count")),
                }
            }
        };
        if let Err(e) = result {
            drop(job);
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, job))
    }
    pub(super) fn configure(process: &OwnedProcess) -> io::Result<()> {
        if let Some(pipe) = process
            .stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            // SAFETY: parent owns this byte pipe. Fail closed rather than let
            // a full stdin pipe stall timeout enforcement or group teardown.
            if unsafe {
                SetNamedPipeHandleState(
                    pipe.as_raw_handle(),
                    &PIPE_NOWAIT,
                    ptr::null(),
                    ptr::null(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    pub(super) fn read(pipe: &mut (impl Read + AsRawHandle), buf: &mut [u8]) -> io::Result<usize> {
        let mut available = 0;
        // SAFETY: query only a byte count for our exclusively read pipe.
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut available,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = buf.len().min(available as usize);
        pipe.read(&mut buf[..n])
    }
    pub(super) fn signal(process: &OwnedProcess, force: bool) -> io::Result<()> {
        // No shared console: closing an open stdin pipe is the only cooperative
        // signal on Windows. When stdin is absent or already closed (e.g.
        // interactive_stdin == false), immediately escalate to forced teardown
        // rather than stalling through the cooperative grace period.
        if !force && process.take_input() {
            return Ok(());
        }
        // SAFETY: only our private job or the specific owned process handle.
        let ok = unsafe {
            match &process.group {
                Some(job) => TerminateJobObject(job.as_raw_handle(), 1),
                None => TerminateProcess(process.child.as_raw_handle(), 1),
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub(super) fn poll(process: &mut OwnedProcess) -> io::Result<Option<ExitStatus>> {
        let status = process.child.try_wait()?;
        if status.is_some() {
            process.group.take();
        }
        Ok(status)
    }
    pub(super) fn terminate(process: &mut OwnedProcess) {
        process.group.take();
        let _ = process.child.kill();
        let _ = process.child.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn signalled_leader_reaped_once_and_no_stale_signals() {
        let mut proc = OwnedProcess::spawn(Command::new("/bin/sleep").arg("20"), true).unwrap();
        assert!(proc.try_exit().unwrap().is_none());
        proc.signal_forced().unwrap();
        let start = Instant::now();
        let outcome = loop {
            if let Some(value) = proc.try_exit().unwrap() {
                break value;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(outcome.signal, Some(libc::SIGKILL));
        assert!(!outcome.success);
        assert_eq!(proc.try_exit().unwrap(), Some(outcome));
        assert!(proc.signal_forced().is_err());
    }

    #[test]
    fn take_input_reflects_whether_interactive_stdin_is_open() {
        use std::process::Stdio;
        let mut null_cmd = Command::new("/bin/sleep");
        null_cmd.arg("20").stdin(Stdio::null());
        let null_proc = OwnedProcess::spawn(&mut null_cmd, true).unwrap();
        assert!(!null_proc.take_input());
        drop(null_proc);

        let mut piped_cmd = Command::new("/bin/sleep");
        piped_cmd.arg("20").stdin(Stdio::piped());
        let piped_proc = OwnedProcess::spawn(&mut piped_cmd, true).unwrap();
        assert!(piped_proc.take_input());
        assert!(!piped_proc.take_input());
        drop(piped_proc);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::{
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn cooperative_signal_immediately_terminates_without_interactive_stdin() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 10 127.0.0.1 >NUL"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut proc = OwnedProcess::spawn(&mut cmd, true).unwrap();
        assert!(!proc.take_input());
        proc.signal_cooperative().unwrap();
        let start = Instant::now();
        let outcome = loop {
            if let Some(value) = proc.try_exit().unwrap() {
                break value;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        };
        assert!(!outcome.success);
    }
}
