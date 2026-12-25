//! Native HTTPS on both platforms. Fixed provider routes with session
//! credentials, or a user-reviewed GET without credentials. The system
//! validates certificates and hostnames for both.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::mpsc::{self, Receiver, Sender};

pub(super) enum Event {
    Chunk(Vec<u8>),
    Done,
    Failed(&'static str),
}

struct Sink {
    page: bool,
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
    fn accepts_type(&self, mime: &str) -> bool {
        if !self.page
            || matches!(
                mime.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "text/html" | "application/xhtml+xml"
            )
        {
            return true;
        }
        self.fail("The destination did not return an HTML page.");
        false
    }
    fn status(&self, code: u32) -> bool {
        if code == 200 && self.active() && !self.accepted.swap(true, Ordering::AcqRel) {
            return true;
        }
        if self.page {
            self.fail(match code {
                300..=399 => "That site redirected the request. Try the final address or open it in your browser.",
                401 | 403 => "The site requires access. Open it in your regular browser.",
                404 => "I couldn't find that page.",
                _ => "That site didn't return a readable page.",
            });
            return false;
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
            self.fail(if self.page {
                "That page is too large for the reader."
            } else {
                "The provider returned an unexpected or oversized reply."
            });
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
    #[cfg(windows)]
    _session: windows::Session,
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
    host: String,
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
            host: "127.0.0.1".into(),
            port,
            path,
            secure: false,
        });
    }
    Ok(Address {
        host: connection.provider.host().into(),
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
    start(
        target,
        Exchange::Provider {
            key: connection.key.clone(),
            body,
        },
        cancel,
        until,
        limit,
    )
}

// Site reads have no slot for a key or upload. The provider path only
// accepts the origins and routes selected by address() above.
enum Exchange {
    Provider {
        key: Arc<Secret>,
        body: Option<Vec<u8>>,
    },
    Page,
}
fn start(
    target: Address,
    exchange: Exchange,
    cancel: &Cancel,
    until: Instant,
    limit: usize,
) -> Result<Stream> {
    let (tx, rx) = mpsc::channel();
    let closed = Arc::new(AtomicBool::new(false));
    let sink = Sink {
        page: matches!(exchange, Exchange::Page),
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
    let session = mac::Session::start(target, exchange, sink)?;
    #[cfg(windows)]
    let session = windows::Session::start(target, exchange, sink)?;
    Ok(Stream {
        rx,
        closed,
        #[cfg(target_os = "macos")]
        _session: session,
        #[cfg(windows)]
        _session: session,
    })
}

fn decode_html(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

fn collect_html(stream: &Stream, cancel: &Cancel, until: Instant) -> Result<String> {
    let mut bytes = vec![];
    while !cancel.load(Ordering::Acquire) && Instant::now() < until {
        match stream.poll()? {
            None => continue,
            Some(Event::Chunk(chunk)) => bytes.extend(chunk),
            Some(Event::Done) => return Ok(decode_html(bytes)),
            Some(Event::Failed(UNAVAILABLE)) => {
                return Err("That site isn't available to the reader.".into());
            }
            Some(Event::Failed(msg)) => return Err(msg.into()),
        }
    }
    Err("Page request stopped or timed out.".into())
}

pub(crate) fn public_html(page: &crate::web::PageUrl, cancel: &Cancel) -> Result<String> {
    page.check_host()?;
    let until = Instant::now() + Duration::from_secs(16);
    let target = Address {
        host: page.host().to_string(),
        path: page.path().to_string(),
        port: 443,
        secure: true,
    };
    let stream = start(target, Exchange::Page, cancel, until, 1024 * 1024)?;
    collect_html(&stream, cancel, until)
}

#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod mac;
#[cfg(windows)]
#[path = "windows.rs"]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::{fixture, flag, read};
    use std::io::Write;
    #[test]
    fn reader_never_sends_provider_data_or_replays_cookies() -> Result<()> {
        let (conn, server) = fixture(
            Provider::OpenAI,
            |mut socket| {
                let (heads, body) = read(&mut socket);
                let headers = heads.to_ascii_lowercase();
                assert!(headers.starts_with("get /news/one http/"));
                assert!(headers.contains("text/html") && body.is_empty());
                for forbidden in [
                    "authorization:",
                    "cookie:",
                    "referer:",
                    crate::cloud::tests::FAKE,
                ] {
                    assert!(!headers.contains(forbidden));
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=UTF-8\r\nSet-Cookie: sample=blocked; Path=/\r\nContent-Length: 10\r\nConnection: close\r\n\r\n<p>Yes</p>").unwrap();
            },
            2,
        );
        for _ in 0..2 {
            let until = Instant::now() + Duration::from_secs(5);
            let target = Address {
                host: "127.0.0.1".into(),
                path: "/News/One".into(),
                port: conn.test_port.unwrap(),
                secure: false,
            };
            let s = start(target, Exchange::Page, &flag(), until, 1024)?;
            let mut got = Vec::new();
            loop {
                assert!(Instant::now() < until);
                match s.poll()? {
                    None => continue,
                    Some(Event::Chunk(b)) => got.extend(b),
                    Some(Event::Done) => break,
                    Some(Event::Failed(why)) => return Err(why.into()),
                }
            }
            assert_eq!(got, b"<p>Yes</p>");
        }
        server.join().unwrap();
        Ok(())
    }

    #[test]
    fn html_reader_decodes_iso_8859_1_lossily_and_rejects_missing_content_type() -> Result<()> {
        let (conn, server) = fixture(
            Provider::OpenAI,
            |mut socket| {
                let (heads, _) = read(&mut socket);
                if heads.starts_with("GET /latin1 ") {
                    let body = b"<p>Caf\xe9</p>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=ISO-8859-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(resp.as_bytes()).unwrap();
                    socket.write_all(body).unwrap();
                } else {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
                        .unwrap();
                }
            },
            2,
        );
        let port = conn.test_port.unwrap();
        let cancel = flag();
        let until = Instant::now() + Duration::from_secs(5);
        let s1 = start(
            Address {
                host: "127.0.0.1".into(),
                path: "/latin1".into(),
                port,
                secure: false,
            },
            Exchange::Page,
            &cancel,
            until,
            1024,
        )?;
        let html = collect_html(&s1, &cancel, until)?;
        assert_eq!(html, "<p>Caf\u{FFFD}</p>");

        let s2 = start(
            Address {
                host: "127.0.0.1".into(),
                path: "/no-mime".into(),
                port,
                secure: false,
            },
            Exchange::Page,
            &cancel,
            until,
            1024,
        )?;
        let err = collect_html(&s2, &cancel, until).unwrap_err().to_string();
        assert_eq!(err, "The destination did not return an HTML page.");
        server.join().unwrap();
        Ok(())
    }
}
