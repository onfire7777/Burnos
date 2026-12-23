//! One reader per pipe on the terminal worker itself. Output is bounded,
//! so even an abandoned pipe cannot strand another thread or the UI.
pub(super) mod console;
mod input;
mod screen;
pub(super) mod scrub;
use super::*;
use crate::platform::process::Process;
use std::{collections::VecDeque, io, sync::Mutex};

const CAPACITY: usize = OUTPUT / 2 - 128;
const HEAD: usize = 1024;
const TURN: usize = 128 * 1024;

/// A review binds to one rendered terminal screen. A change to a hidden
/// cursor or the key encoding is meaningful even if the text is identical.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConsoleFrame {
    revision: u64,
    pub(crate) application_keys: bool,
    pub(crate) protected: bool,
    cursor: (i32, usize, bool, bool),
}
#[derive(Default)]
struct Snapshot {
    text: String,
    console: Option<ConsoleFrame>,
}
/// A terminal exposes only one recent snapshot on explicit local request.
/// A screen question can pass this to an isolated local reader. No
/// automatic prompt, memory, unsolicited captions or telemetry.
#[derive(Clone)]
pub(crate) struct Monitor {
    pub(crate) started: Instant,
    view: Arc<Mutex<Snapshot>>,
    input: input::Port,
}
impl Default for Monitor {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            view: Arc::default(),
            input: input::Port::default(),
        }
    }
}
impl Monitor {
    pub(crate) fn current(&self) -> String {
        self.view
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .text
            .clone()
    }
    pub(crate) fn frame(&self) -> Option<ConsoleFrame> {
        self.view.lock().unwrap_or_else(|p| p.into_inner()).console
    }
    pub(crate) fn publish(&self, text: String) {
        self.view.lock().unwrap_or_else(|p| p.into_inner()).text = text;
    }
}

#[derive(Default)]
struct Capture {
    records: scrub::Records,
    bytes: Budget,
}

#[derive(Default, Clone)]
struct Budget {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    clipped: bool,
}
impl Budget {
    fn add(&mut self, data: &[u8]) {
        let split = (HEAD - self.head.len()).min(data.len());
        self.head.extend_from_slice(&data[..split]);
        let data = &data[split..];
        let keep = CAPACITY - HEAD;
        if self.tail.len() + data.len() > keep {
            self.clipped = true;
            let n = (self.tail.len() + data.len() - keep).min(self.tail.len());
            self.tail.drain(..n);
        }
        self.tail.extend(&data[data.len().saturating_sub(keep)..]);
    }
    fn text(&self) -> String {
        let mut bytes = self.head.clone();
        if self.clipped {
            bytes.extend_from_slice(b"\n... output omitted ...\n")
        }
        bytes.extend(&self.tail);
        let s = String::from_utf8_lossy(&bytes)
            .replace(|c: char| c.is_control() && !['\n', '\t'].contains(&c), " ");
        clip(s.trim_end(), OUTPUT / 2 - 40)
    }
}

impl Capture {
    fn add(&mut self, data: &[u8]) {
        self.records.push(data, |s| self.bytes.add(s));
    }
    fn text(&self) -> String {
        let mut final_bytes = self.bytes.clone();
        final_bytes.add(self.records.remaining().as_bytes());
        final_bytes.text()
    }
    fn drain(&mut self, reader: &mut impl Pipe) -> io::Result<usize> {
        let mut total = 0;
        let mut buf = [0; 8192];
        while total < TURN {
            match reader.ready(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.add(&buf[..n]);
                    total += n;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::WouldBlock
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }
}
trait Pipe: Read {
    fn prepare(&self) -> io::Result<()> {
        Ok(())
    }
    fn ready(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}
#[cfg(unix)]
impl<T: Read + std::os::fd::AsRawFd> Pipe for T {
    fn prepare(&self) -> io::Result<()> {
        let fd = self.as_raw_fd();
        // SAFETY: the pipe is live and owned by this worker. Only update
        // its nonblocking flag, preserving all previous descriptor flags.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    fn ready(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf)
    }
}
#[cfg(windows)]
impl<T: Read + std::os::windows::io::AsRawHandle> Pipe for T {
    fn ready(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::ptr::null_mut;
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let mut n = 0;
        // SAFETY: this is the only reader. Inspect a live child stdout
        // or stderr handle without consuming any of the reported bytes.
        if unsafe {
            PeekNamedPipe(
                self.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut n,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let size = buf.len().min(n as usize);
        if size == 0 {
            return Ok(0);
        }
        self.read(&mut buf[..size])
    }
}
fn render(out: &Capture, err: &Capture, finished: bool) -> String {
    // Only expose terminated records while the process is running.
    let text = |s: &Capture| if finished { s.text() } else { s.bytes.text() };
    let a = text(out);
    let b = text(err);
    if a.is_empty() {
        b
    } else if b.is_empty() {
        a
    } else {
        format!("{a}\n{b}")
    }
}
pub(super) fn run(
    cmd: &mut Command,
    cancel: &Cancel,
    monitor: &Monitor,
    limit: Duration,
) -> Result<(bool, String)> {
    if cancel.load(Ordering::Acquire) {
        return Err("Stopped before launch".into());
    }
    let mut process = Process::launch(cmd)?;
    if let Some(input) = process.child.stdin.take() {
        monitor.attach(input, cancel.clone())?;
    }
    let mut out = process
        .child
        .stdout
        .take()
        .ok_or("Missing command output")?;
    let mut err = process
        .child
        .stderr
        .take()
        .ok_or("Missing diagnostic output")?;
    out.prepare()?;
    err.prepare()?;
    let (mut stdout, mut stderr) = (Capture::default(), Capture::default());
    let mut published = None::<Instant>;
    let mut changed = false;
    let mut recent_stdout = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("Process stopped. Check any effects already made.".into());
        }
        if monitor.started.elapsed() >= limit {
            return Err("Process timed out. Check any effects already made.".into());
        }
        let a = stdout.drain(&mut out)?;
        let b = stderr.drain(&mut err)?;
        let bytes = a + b;
        if bytes > 0 {
            recent_stdout = a > 0;
        }
        if let Some(status) = process.try_exit()? {
            // Drain what is left after closing the group. Never await EOF
            // from an unrelated process that retained a duplicate handle.
            stdout.drain(&mut out)?;
            stderr.drain(&mut err)?;
            let message = format!("{status}\n{}", render(&stdout, &stderr, true));
            return Ok((status.success(), clip(&message, OUTPUT)));
        }
        changed |= bytes > 0;
        if changed && published.is_none_or(|at| at.elapsed() >= Duration::from_millis(120)) {
            let snapshot = if recent_stdout {
                render(&stderr, &stdout, false)
            } else {
                render(&stdout, &stderr, false)
            };
            monitor.view.lock().unwrap_or_else(|p| p.into_inner()).text = snapshot;
            published = Some(Instant::now());
            changed = false;
        }
        if bytes == 0 {
            std::thread::sleep(Duration::from_millis(10))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keep_the_first_diagnostic_and_the_latest_lines() {
        let mut c = Capture::default();
        c.add(b"Compiling...\n");
        c.add(&vec![b'x'; CAPACITY * 4]);
        c.add(b"\nFinal failure.\r\n");
        let text = c.text();
        assert!(text.starts_with("Compiling...\n"));
        assert!(text.contains("output omitted"));
        assert!(text.ends_with("Final failure."));
        assert!(text.len() < OUTPUT / 2);
        let mut c = Capture::default();
        c.add(&vec![b'y'; HEAD - 1]);
        c.add("é".as_bytes());
        assert!(c.text().ends_with('é'));
    }
    fn fixture(mode: &str, root: &Path) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args([
            "--exact",
            "tools::output::tests::child_fixture",
            "--nocapture",
        ])
        .current_dir(root)
        .env("BURNOS_TEST_PROCESS_MODE", mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        c
    }
    #[test]
    fn child_fixture() {
        let Ok(mode) = std::env::var("BURNOS_TEST_PROCESS_MODE") else {
            return;
        };
        if !Path::new("own-fixture").is_file() {
            return;
        }
        match mode.as_str() {
            "menu" => {
                use std::io::{IsTerminal, Write};
                assert!(std::io::stdin().is_terminal());
                assert!(std::io::stdout().is_terminal());
                assert!(std::io::stderr().is_terminal());
                print!(
                    "\x1b[?1049h\x1b[?1h\x1b[?25l\x1b[2J\x1b[HBuild profile\r\n\x1b[7mDebug\x1b[0m\r\nRelease"
                );
                io::stdout().flush().unwrap();
                let mut line = String::new();
                io::stdin().read_line(&mut line).unwrap();
                print!("\x1b[?1049l\x1b[2J\x1b[H");
                #[cfg(unix)]
                assert_eq!(line.trim_end(), "\x1bOB");
                println!("Build profile accepted");
            }
            "input" => {
                let mut buffer = String::new();
                std::io::stdin().read_to_string(&mut buffer).unwrap();
                println!("accepted {buffer:?}");
            }
            "leaf" => {
                fs::write("in-child", "running").unwrap();
                std::thread::sleep(Duration::from_millis(1350));
                fs::write("late-write", "unexpected").unwrap();
            }
            "done" | "cancel" | "timeout" => {
                let mut helper = fixture("leaf", Path::new("."))
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap();
                let start = Instant::now();
                while !Path::new("in-child").exists() && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                println!("Test root reached the end.");
                if mode == "done" {
                    // Only the test process exits early. Its parent is
                    // responsible for shutting down the surviving helper.
                    std::process::exit(0);
                }
                helper.wait().unwrap();
            }
            "both" => {
                for i in 1..80 {
                    println!("{i} {}", "x".repeat(16384));
                    eprintln!("{i} {}", "y".repeat(16384));
                }
                println!("end of standard output");
                eprintln!("end of standard error");
            }
            _ => panic!("unrecognized test"),
        }
    }
    #[test]
    fn live_console_reports_tty_and_handles_an_alternate_menu() -> Result<()> {
        let root = crate::store::fixture();
        crate::store::private_dir(&root)?;
        fs::write(root.join("own-fixture"), "")?;
        let cmd = fixture("menu", &root);
        #[cfg(windows)]
        let cmd = {
            let mut cmd = cmd;
            cmd.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
            cmd
        };
        let monitor = Monitor::default();
        let m = monitor.clone();
        let handle = std::thread::spawn(move || {
            console::run(cmd, &Cancel::default(), &m, Duration::from_secs(8))
        });
        let start = Instant::now();
        while !monitor.current().contains("Release")
            && !handle.is_finished()
            && start.elapsed() < Duration::from_secs(6)
        {
            std::thread::sleep(Duration::from_millis(10))
        }
        let shown = monitor.current();
        assert!(
            shown.contains("Build profile") && shown.contains("Debug") && shown.contains("Release"),
            "{shown:?}"
        );
        let frame = monitor.frame().unwrap();
        #[cfg(unix)]
        assert!(
            frame.application_keys && shown.contains("▸ Debug"),
            "{shown:?}"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let data = if cfg!(windows) {
            b"ok\n".to_vec()
        } else {
            b"\x1bOB\n".to_vec()
        };
        monitor.submit_input(Some(data), Some(frame), move |ok| tx.send(ok).unwrap())?;
        assert!(rx.recv_timeout(Duration::from_secs(1))?);
        let (ok, text) = handle.join().unwrap()?;
        assert!(
            ok && text.contains("Build profile accepted") && !text.contains("Debug"),
            "{text}"
        );
        assert!(!monitor.accepts_input());
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn reviewed_input_pipe_can_close_without_killing_the_process() -> Result<()> {
        let root = crate::store::fixture();
        crate::store::private_dir(&root)?;
        fs::write(root.join("own-fixture"), "")?;
        let mut cmd = fixture("input", &root);
        cmd.stdin(Stdio::piped());
        let monitor = Monitor::default();
        let m = monitor.clone();
        let runner = std::thread::spawn(move || {
            run(&mut cmd, &Cancel::default(), &m, Duration::from_secs(8))
        });
        let start = Instant::now();
        while !monitor.accepts_input() && start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(3));
        }
        for data in [Some(b"one ".to_vec()), Some(b"line\n".to_vec()), None] {
            let (tx, rx) = std::sync::mpsc::channel();
            monitor.submit_input(data, None, move |ok| tx.send(ok).unwrap())?;
            assert!(rx.recv_timeout(Duration::from_secs(2))?);
        }
        assert!(!monitor.accepts_input());
        let (ok, text) = runner.join().unwrap()?;
        assert!(ok && text.contains("one line"), "{text}");
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn root_exit_and_stop_close_descendants_and_return_current_output() -> Result<()> {
        let dir = crate::store::fixture();
        crate::store::private_dir(&dir)?;
        fs::write(dir.join("own-fixture"), "")?;
        let mut launched = Vec::new();
        for mode in ["done", "cancel", "timeout"] {
            let root = dir.join(mode);
            fs::create_dir(&root)?;
            fs::write(root.join("own-fixture"), "")?;
            let mut cmd = fixture(mode, &root);
            let monitor = Monitor::default();
            let cancel = Cancel::default();
            let runner = cancel.clone();
            let output = monitor.clone();
            let limit = if mode == "timeout" {
                Duration::from_millis(850)
            } else {
                Duration::from_secs(6)
            };
            let running = std::thread::spawn(move || run(&mut cmd, &runner, &output, limit));
            let start = Instant::now();
            while !root.join("in-child").exists()
                && !running.is_finished()
                && start.elapsed() < Duration::from_secs(5)
            {
                std::thread::sleep(Duration::from_millis(4))
            }
            assert!(
                root.join("in-child").exists(),
                "child did not start during {mode}"
            );
            if mode == "cancel" {
                while !monitor.current().contains("root reached")
                    && start.elapsed() < Duration::from_secs(1)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(monitor.current().contains("root reached"));
                cancel.store(true, Ordering::Release);
            }
            let result = running.join().unwrap();
            if mode == "done" {
                let (ok, log) = result?;
                assert!(ok && log.contains("root reached"));
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains(if mode == "cancel" {
                            "stopped"
                        } else {
                            "timed out"
                        })
                );
            }
            launched.push(root);
        }
        let (ok, text) = run(
            &mut fixture("both", &dir),
            &Cancel::default(),
            &Monitor::default(),
            Duration::from_secs(10),
        )?;
        assert!(ok && text.len() <= OUTPUT);
        assert!(text.contains("end of standard output") && text.contains("end of standard error"));
        std::thread::sleep(Duration::from_millis(1500));
        for root in launched {
            assert!(!root.join("late-write").exists(), "{root:?} stayed alive");
        }
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
