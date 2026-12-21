//! Own a process and its ordinary descendants for the duration of one
//! command or private service. This controls lifetime, not filesystem access.
use std::{
    io,
    process::{Child, Command, ExitStatus},
};

pub(crate) struct Process {
    pub(crate) child: Child,
    reaped: bool,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Process {
    #[cfg(unix)]
    pub(crate) fn launch(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        Ok(Self {
            child: command.process_group(0).spawn()?,
            reaped: false,
        })
    }

    // A Rust Child::try_wait on Unix would release the leader's PID before
    // the group signal. Keep that PID reserved through cleanup, including
    // when an exiting command leaves a helper holding an output pipe open.
    #[cfg(unix)]
    fn exited(&self) -> io::Result<bool> {
        loop {
            // SAFETY: zero is valid for siginfo_t. waitid writes the record
            // for our own unreaped child. Some systems leave it alone on 0.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.child.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            } == 0
            {
                // SAFETY: WEXITED requests a child record, with zero PID
                // meaning no matching exit event on this nonblocking poll.
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
    #[cfg(unix)]
    fn close_group(&self) {
        let pid = self.child.id() as libc::pid_t;
        if pid > 1 {
            // SAFETY: launch made this child the leader. Its PID has not
            // been reaped, so it cannot belong to a newer process group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }

    #[cfg(windows)]
    pub(crate) fn launch(command: &mut Command) -> io::Result<Self> {
        use std::{
            os::windows::{
                io::{AsRawHandle, FromRawHandle, OwnedHandle},
                process::{ChildExt, CommandExt},
            },
            ptr,
        };
        use windows_sys::Win32::System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread},
        };

        // SAFETY: null attributes produce a non-inheritable handle. No name
        // means the job is private. Transfer a successful return exactly once.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the buffer matches the selected information class.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        // SAFETY: all handles remain owned by job and child. No project
        // code may run before assignment succeeds. Resume only our child.
        let failure =
            if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0
            {
                Some(io::Error::last_os_error())
            } else {
                match unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } {
                    1 => None,
                    u32::MAX => Some(io::Error::last_os_error()),
                    _ => Some(io::Error::other("Unexpected child suspension count")),
                }
            };
        if let Some(err) = failure {
            if child.kill().is_ok() {
                let _ = child.wait();
            }
            return Err(err);
        }
        Ok(Self {
            child,
            reaped: false,
            job: Some(job),
        })
    }

    pub(crate) fn try_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return self.child.try_wait();
        }
        #[cfg(unix)]
        let status = {
            if !self.exited()? {
                return Ok(None);
            }
            self.close_group();
            self.child.wait()?
        };
        #[cfg(windows)]
        let status = {
            let Some(status) = self.child.try_wait()? else {
                return Ok(None);
            };
            self.job.take();
            status
        };
        self.reaped = true;
        Ok(Some(status))
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        #[cfg(unix)]
        if self.exited().is_ok() {
            self.close_group()
        }
        #[cfg(windows)]
        self.job.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
