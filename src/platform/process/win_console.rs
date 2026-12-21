//! One ConPTY per reviewed program. Keep the usual BurnOS job object,
//! explicit executable, working directory and cleared environment. Windows
//! does not expose a stable std::process way to attach a pseudoconsole.
use super::{Process, quote};
use std::{
    ffi::OsStr,
    io::{self, PipeReader, PipeWriter, Read},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::ExitStatusExt,
    },
    path::Path,
    process::{Command, ExitStatus},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON},
        Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTUPINFOEXW,
            TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

struct Console(HPCON);
impl Drop for Console {
    fn drop(&mut self) {
        // SAFETY: only constructed on success, has a single owner.
        unsafe { ClosePseudoConsole(self.0) }
    }
}

// Drop the local reader BEFORE closing the pseudoconsole, even when setup
// fails. ClosePseudoConsole can otherwise wait on its own final output.
pub(crate) struct Output {
    reader: PipeReader,
    console: Console,
}
impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}
impl AsRawHandle for Output {
    fn as_raw_handle(&self) -> RawHandle {
        self.reader.as_raw_handle()
    }
}

pub(crate) struct Session {
    job: Option<OwnedHandle>,
    process: OwnedHandle,
}
impl Session {
    pub(crate) fn try_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        let process = self.process.as_raw_handle();
        // SAFETY: the process handle remains live through this poll.
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_TIMEOUT => return Ok(None),
            WAIT_OBJECT_0 => {}
            _ => return Err(io::Error::last_os_error()),
        }
        self.job.take();
        let mut code = 0;
        // SAFETY: a signaled process and a writable status word.
        if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(ExitStatus::from_raw(code)))
    }
}
fn terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut v: Vec<_> = value.encode_wide().collect();
    if v.contains(&0) {
        return Err(io::Error::other("Embedded NUL in process data"));
    }
    v.push(0);
    Ok(v)
}
fn environment(command: &Command) -> io::Result<Vec<u16>> {
    let mut entries: Vec<_> = command
        .get_envs()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect();
    // The allowed names are all ASCII. Never inherit the parent environment.
    entries.sort_unstable_by_key(|(k, _)| k.to_string_lossy().to_ascii_uppercase());
    let mut block = Vec::new();
    for (key, value) in entries {
        let mut item = key.to_os_string();
        item.push("=");
        item.push(value);
        block.extend(terminated(&item)?);
    }
    if block.is_empty() {
        block.push(0)
    }
    block.push(0);
    Ok(block)
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: this list is initialized and dropped before its storage.
        unsafe { DeleteProcThreadAttributeList(self.0) }
    }
}

pub(crate) fn launch(
    command: Command,
    columns: u16,
    rows: u16,
) -> io::Result<(Session, Output, PipeWriter)> {
    let dir = command
        .get_current_dir()
        .ok_or_else(|| io::Error::other("Missing terminal folder"))?;
    let exe = command.get_program();
    if !Path::new(exe).is_absolute() || !dir.is_absolute() {
        return Err(io::Error::other(
            "A console needs an absolute executable and directory",
        ));
    }
    let application = terminated(exe)?;
    let directory = terminated(dir.as_os_str())?;
    let mut argv = Vec::new();
    for arg in std::iter::once(exe).chain(command.get_args()) {
        quote::argument(&mut argv, arg.encode_wide())?;
    }
    argv.push(0);
    let env = environment(&command)?;
    let job = Process::job()?;
    let (source, input) = io::pipe()?;
    let (reader, sink) = io::pipe()?;
    let mut hpc = 0;
    let size = COORD {
        X: columns as i16,
        Y: rows as i16,
    };
    // SAFETY: the console duplicates both live pipe ends on success.
    let hr = unsafe {
        CreatePseudoConsole(
            size,
            source.as_raw_handle(),
            sink.as_raw_handle(),
            0,
            &mut hpc,
        )
    };
    if hr < 0 {
        return Err(io::Error::other(format!(
            "ConPTY initialization failed ({hr:#x})"
        )));
    }
    let output = Output {
        reader,
        console: Console(hpc),
    };
    drop((source, sink));

    let mut size = 0;
    // SAFETY: the documented first call only reports the required size.
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let address = storage.as_mut_ptr().cast();
    // SAFETY: pointer-aligned storage remains allocated through Delete.
    if unsafe { InitializeProcThreadAttributeList(address, 1, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = Attributes(address);
    // SAFETY: the pseudoconsole attribute expects the handle value itself.
    // The owner outlives the attribute list and process creation.
    if unsafe {
        UpdateProcThreadAttribute(
            attributes.0,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            output.console.0 as *const _,
            size_of::<HPCON>(),
            null_mut(),
            null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.0;
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: all strings are terminated; argv is writable and env is
    // double-NUL terminated. Do not inherit any unrelated handles.
    let flags = CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
    if unsafe {
        CreateProcessW(
            application.as_ptr(),
            argv.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            env.as_ptr().cast(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut pi,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful CreateProcessW transfers two owned handles.
    let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess) };
    let thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread) };
    if let Err(e) = Process::resume(&job, &process, &thread) {
        // SAFETY: the process may not have been attached to our job.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(e);
    }
    Ok((
        Session {
            job: Some(job),
            process,
        },
        output,
        input,
    ))
}
