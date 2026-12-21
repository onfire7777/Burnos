//! Native HTTPS on both platforms. The application constructs the entire
//! origin and path. OS trust and hostname checks are never overridden.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::mpsc::{self, Receiver, Sender};

pub(super) enum Event {
    Chunk(Vec<u8>),
    Done,
    Failed(&'static str),
}

struct Sink {
    tx: Sender<Event>,
    cancel: Cancel,
    closed: Cancel,
    until: Instant,
    room: AtomicUsize,
    chunks: AtomicUsize,
    accepted: AtomicBool,
}

impl Sink {
    fn active(&self) -> bool {
        !self.cancel.load(Ordering::Acquire)
            && !self.closed.load(Ordering::Acquire)
            && Instant::now() < self.until
    }
    fn end(&self, event: Event) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(event);
        }
    }
    fn fail(&self, message: &'static str) {
        self.end(Event::Failed(message))
    }
    fn status(&self, code: u32) -> bool {
        if code == 200 && self.active() && !self.accepted.swap(true, Ordering::AcqRel) {
            return true;
        }
        self.fail(match code {
            300..=399 => {
                "The provider redirected this request. BurnOS stopped before following it."
            }
            401 | 403 => "Access denied. Check the key and model permissions.",
            402 => "The provider requires credit for this model.",
            429 => "The provider has reached a usage or rate limit.",
            400 | 404 | 422 => "The model or request is unavailable. Choose a different model.",
            _ => "The provider did not accept this request.",
        });
        false
    }
    fn chunk(&self, bytes: &[u8]) -> bool {
        if !self.active() {
            return false;
        }
        if bytes.is_empty() {
            return true;
        }
        let spend = |room: &AtomicUsize, n: usize| {
            room.try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(n))
                .is_ok()
        };
        if !self.accepted.load(Ordering::Acquire)
            || !spend(&self.room, bytes.len())
            || !spend(&self.chunks, 1)
        {
            self.fail("The provider returned an unexpected or oversized reply.");
            return false;
        }
        self.tx.send(Event::Chunk(bytes.to_vec())).is_ok()
    }
    fn finish(&self) {
        if self.accepted.load(Ordering::Acquire) {
            self.end(Event::Done)
        } else {
            self.fail(UNAVAILABLE)
        }
    }
}

const UNAVAILABLE: &str = "Could not reach the provider. Check the connection or say use local.";

pub(super) struct Stream {
    rx: Receiver<Event>,
    closed: Cancel,
    #[cfg(target_os = "macos")]
    _session: mac::Session,
}
impl Stream {
    pub(super) fn poll(&self) -> Result<Option<Event>> {
        match self.rx.recv_timeout(Duration::from_millis(35)) {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(UNAVAILABLE.into()),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

struct Address {
    host: &'static str,
    port: u16,
    path: String,
    secure: bool,
}
fn address(connection: &Connection, path: &str, infer: bool) -> Result<Address> {
    if !matches!(
        (path, infer),
        ("/models", false) | ("/key", false) | ("/responses", true)
    ) {
        return Err("Unknown provider operation.".into());
    }
    let path = format!("{}{path}", connection.provider.root());
    #[cfg(test)]
    if let Some(port) = connection.test_port {
        return Ok(Address {
            host: "127.0.0.1",
            port,
            path,
            secure: false,
        });
    }
    Ok(Address {
        host: connection.provider.host(),
        port: 443,
        path,
        secure: true,
    })
}

pub(super) fn request(
    connection: &Connection,
    path: &str,
    body: Option<Vec<u8>>,
    cancel: &Cancel,
    until: Instant,
    limit: usize,
) -> Result<Stream> {
    let target = address(connection, path, body.is_some())?;
    let (tx, rx) = mpsc::channel();
    let closed = Arc::new(AtomicBool::new(false));
    let sink = Sink {
        tx,
        closed: closed.clone(),
        cancel: cancel.clone(),
        until,
        room: AtomicUsize::new(limit),
        chunks: AtomicUsize::new(16384),
        accepted: AtomicBool::new(false),
    };
    if !sink.active() {
        return Err("Stopped.".into());
    }
    #[cfg(target_os = "macos")]
    let session = mac::Session::start(target, &connection.key, body, sink)?;
    #[cfg(windows)]
    windows::start(target, connection.key.clone(), body, sink)?;
    Ok(Stream {
        rx,
        closed,
        #[cfg(target_os = "macos")]
        _session: session,
    })
}
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod mac;
#[cfg(windows)]
#[path = "windows.rs"]
mod windows;
