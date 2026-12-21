//! Only interactive programs allocate a terminal. The worker owns its
//! grid, parser, controlling terminal and process. Publish a scrubbed text
//! view, never a stream of control sequences, hyperlinks or clipboard data.
use super::*;
use crate::platform::process::console as host;
use screen::{COLS, ROWS, Screen};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const LIMIT: &str = "[console display limit reached]";
const REFRESH: Duration = Duration::from_millis(40);

#[derive(Default)]
struct Display {
    screen: Screen,
    records: scrub::Records,
    count: usize,
    hidden: Option<&'static str>,
}

fn unsafe_record(bytes: &[u8]) -> bool {
    bytes == scrub::HIDDEN.as_bytes() || bytes == scrub::LONG.as_bytes()
}

impl Display {
    fn feed(&mut self, data: &[u8]) {
        if self.hidden.is_some() {
            return;
        }
        self.count += data.len();
        if self.count > MAX_BYTES {
            self.hidden = Some(LIMIT);
            return;
        }
        // Guard the original records too. Cursor movement or scroll can
        // remove the label of a secret but leave a continuation visible.
        let mut suppress = false;
        self.records.push(data, |b| suppress |= unsafe_record(b));
        if suppress {
            self.hidden = Some(scrub::HIDDEN);
        } else {
            self.screen.feed(data);
        }
    }

    fn publish(&mut self, monitor: &Monitor) {
        let mut text = String::new();
        if self.hidden.is_none() {
            let grid = self.screen.snapshot();
            // Screen the rendered lines again, before clipping. This
            // catches labels assembled by overwriting existing cells.
            if unsafe_record(self.records.remaining().as_bytes())
                || grid.lines().any(scrub::sensitive)
            {
                self.hidden = Some(scrub::HIDDEN);
            } else {
                text = clip(
                    &grid.replace(
                        |c: char| {
                            c.is_control() && c != '\n'
                                || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                        },
                        " ",
                    ),
                    OUTPUT - 128,
                );
            }
        }
        if let Some(note) = self.hidden {
            text = note.to_owned()
        }
        let mut view = monitor.view.lock().unwrap_or_else(|e| e.into_inner());
        let mut frame = ConsoleFrame {
            revision: view.console.map_or(0, |f| f.revision),
            cursor: self.screen.cursor(),
            application_keys: self.screen.application_keys(),
            protected: self.hidden.is_some(),
        };
        if view.console != Some(frame) || view.text != text {
            frame.revision += 1;
            *view = Snapshot {
                text,
                console: Some(frame),
            };
        }
    }

    fn drain(&mut self, stream: &mut impl Pipe) -> io::Result<usize> {
        let mut buf = [0; 8192];
        let mut read = 0;
        while read < TURN {
            match stream.ready(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.feed(&buf[..n]);
                    read += n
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
                #[cfg(unix)]
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(read)
    }
}

struct Attached<'a>(&'a Monitor);
impl Drop for Attached<'_> {
    fn drop(&mut self) {
        self.0
            .input
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

pub(in crate::tools) fn run(
    mut cmd: Command,
    cancel: &Cancel,
    monitor: &Monitor,
    limit: Duration,
) -> Result<(bool, String)> {
    if cancel.load(Ordering::Acquire) {
        return Err("Stopped before launch".into());
    }
    cmd.env("TERM", "xterm-256color")
        .env("COLUMNS", COLS.to_string())
        .env("LINES", ROWS.to_string());
    let (mut process, mut output, input) = host::launch(cmd, COLS as u16, ROWS as u16)?;
    output.prepare()?;
    let mut display = Display::default();
    display.publish(monitor);
    monitor.attach(input, cancel.clone())?;
    let _attached = Attached(monitor);
    let mut changed = false;
    let mut last = None::<Instant>;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("Process stopped. Check any effects already made.".into());
        }
        if monitor.started.elapsed() >= limit {
            return Err("Process timed out. Check any effects already made.".into());
        }
        let bytes = display.drain(&mut output)?;
        changed |= bytes != 0 || display.screen.flush_timeout();
        if let Some(status) = process.try_exit()? {
            // Bound the final drain. ConPTY may forward the final repaint a
            // little after the client becomes signaled. Never wait for EOF.
            #[cfg(windows)]
            for _ in 0..6 {
                display.drain(&mut output)?;
                std::thread::sleep(Duration::from_millis(5));
            }
            display.drain(&mut output)?;
            display.screen.finish();
            display.publish(monitor);
            return Ok((status.success(), format!("{status}\n{}", monitor.current())));
        }
        if changed && last.is_none_or(|when| when.elapsed() >= REFRESH) {
            display.publish(monitor);
            last = Some(Instant::now());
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
    fn feed(d: &mut Display, m: &Monitor, s: &str) {
        for data in s.as_bytes().chunks(3) {
            d.feed(data)
        }
        d.screen.finish();
        d.publish(m);
    }

    #[test]
    fn live_screen_rewrites_unicode_menus_and_hidden_sequences() {
        let mut d = Display::default();
        let m = Monitor::default();
        feed(&mut d, &m, "Progress: 10%\rProgress: 30%\rProgress: 95%\r");
        assert_eq!(m.current(), "Progress: 95%");
        feed(&mut d, &m, "\x1b[2J\x1b[HOne\r\nTwo\x1b[A\r\x1b[KThree");
        assert_eq!(m.current(), "Three\nTwo");
        let before = m.frame();
        feed(
            &mut d,
            &m,
            "\x1b[?1049h\x1b[?25l\x1b[H\x1b[2JBuild\r\n\x1b[7mDebug\x1b[0m\r\nRelease",
        );
        assert_eq!(m.current(), "Build\n▸ Debug\nRelease");
        assert_ne!(m.frame(), before);
        let before = m.frame();
        feed(&mut d, &m, "\x1b[?1h");
        assert_ne!(m.frame(), before);
        assert!(m.frame().unwrap().application_keys);
        feed(&mut d, &m, "\x1b[?1049l");
        assert_eq!(m.current(), "Three\nTwo");
        feed(
            &mut d,
            &m,
            "\x1b[2J\x1b[HHi 🎙 你好 café\x1b]52;c;UXVldWU=\x07\x1b[8mHidden\x1b[28m",
        );
        assert_eq!(m.current(), "Hi 🎙 你好 café");
        let before = m.frame();
        feed(&mut d, &m, "\x1b[0m");
        assert_eq!(m.frame(), before);
        feed(&mut d, &m, "\x1b[2J\x1b[H\x1b[?25h");
        assert!(m.current().is_empty());
    }
    #[test]
    fn secrets_hidden_even_after_rewrite_overflow_and_scroll() {
        for secret in [
            "ok\r\nAPI_\x1b[33mKEY\x1b[0m=hidden".to_owned(),
            "fake_key=hidden\rAPI_".to_owned(),
            format!(
                "-----BEGIN TEST PRIVATE KEY-----\r\n{}",
                "hidden\r\n".repeat(40)
            ),
            format!("{}\x1b[2J\x1b[Hhidden", "x".repeat(17 * 1024)),
        ] {
            let mut d = Display::default();
            let m = Monitor::default();
            feed(&mut d, &m, &secret);
            assert!(
                m.frame().unwrap().protected,
                "{:.20} {:?}",
                secret,
                m.current()
            );
            feed(&mut d, &m, "\x1b[2J\x1b[Hmore");
            assert_eq!(m.current(), scrub::HIDDEN);
        }
        let mut d = Display {
            count: MAX_BYTES,
            ..Default::default()
        };
        let m = Monitor::default();
        feed(&mut d, &m, "secret");
        assert_eq!(m.current(), LIMIT);
    }

    #[test]
    fn reviewed_input_expires_on_screen_change() -> Result<()> {
        let mut d = Display::default();
        let m = Monitor::default();
        m.attach(io::sink(), Cancel::default())?;
        feed(&mut d, &m, "Destination?");
        let stale = m.frame();
        feed(&mut d, &m, "\rReplace file?");
        assert!(
            m.submit_input(Some(b"ok\n".to_vec()), stale, |_| panic!())
                .is_err()
        );
        assert!(
            m.submit_input(Some(b"ok\n".to_vec()), None, |_| panic!())
                .is_err()
        );
        Ok(())
    }
}
