use super::boundary::*;
use crate::adapters::core::*;
use serde_json::Value;
use std::time::Duration;
pub(super) const FRAME: usize = 2 * 1024 * 1024;
/// Single-owner connection. Implementations must bound send as well as receive.
pub trait McpTransport {
    fn send(&mut self, msg: &Value) -> Fallible<()>;
    fn recv(&mut self, timeout: Duration, cancel: &CancelToken) -> Fallible<Value>;
    fn close(&mut self);
    fn send_bounded(&mut self, v: &Value, _: Duration, c: &CancelToken) -> Fallible<()> {
        c.check()?;
        self.send(v)
    }
    fn protocol(&mut self, _: &str) {}
    fn kind(&self) -> &'static str {
        "in-process"
    }
    fn secrets(&self) -> Vec<&str> {
        vec![]
    }
}
use crate::platform::process::Process;
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::Instant,
};

pub struct McpServerConfig(Endpoint);
enum Endpoint {
    Https(String),
    Stdio(PathBuf, String),
}
impl McpServerConfig {
    /// Exact matches in an operator-reviewed, immutable catalog only.
    pub fn https(url: &str, reviewed: &[&str]) -> Fallible<Self> {
        origin(url)?;
        if !reviewed.contains(&url) {
            return Err(denied());
        }
        Ok(Self(Endpoint::Https(url.into())))
    }
    /// Fixed native executable, no args, PATH lookup, shell or interpreter strings.
    pub fn stdio(path: &Path, reviewed: &[(PathBuf, String)]) -> Fallible<Self> {
        let (_, hash) = reviewed
            .iter()
            .find(|(p, _)| p == path)
            .ok_or_else(denied)?;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(denied)?
            .to_ascii_lowercase();
        if !path.is_absolute()
            || !path.is_file()
            || path.canonicalize().map_err(|_| denied())? != path
            || !label(&stem)
            || matches!(
                stem.as_str(),
                "sh" | "bash"
                    | "zsh"
                    | "cmd"
                    | "powershell"
                    | "pwsh"
                    | "env"
                    | "python"
                    | "node"
                    | "osascript"
            )
            || cfg!(windows)
                && path
                    .extension()
                    .is_none_or(|e| !e.eq_ignore_ascii_case("exe"))
        {
            return Err(denied());
        }
        // Do not let an allowlist entry invoke an interpreter via a shebang.
        // The exact digest is checked again at launch, not derived from this header.
        let mut file = std::fs::File::open(path).map_err(|_| denied())?;
        let mut magic = [0; 4];
        file.read_exact(&mut magic).map_err(|_| denied())?;
        let native = if cfg!(windows) {
            magic.starts_with(b"MZ")
        } else if cfg!(target_os = "macos") {
            matches!(
                u32::from_be_bytes(magic),
                0xcffaedfe | 0xfeedfacf | 0xcafebabe | 0xcafebabf
            )
        } else {
            magic == *b"\x7fELF"
        };
        if !native || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(denied());
        }
        Ok(Self(Endpoint::Stdio(path.into(), hash.clone())))
    }
}
pub(super) fn frame(reader: &mut impl BufRead) -> Fallible<Value> {
    let mut b = Vec::new();
    let n = reader
        .take(FRAME as u64 + 1)
        .read_until(b'\n', &mut b)
        .map_err(|_| offline())?;
    if n > FRAME {
        return Err(size(FRAME));
    }
    if !b.ends_with(b"\n") {
        return Err(malformed());
    }
    parse_json(&b)
}
fn received<T>(rx: &Receiver<Fallible<T>>, d: Duration, c: &CancelToken) -> Fallible<T> {
    let start = Instant::now();
    loop {
        c.check()?;
        let left = d.checked_sub(start.elapsed()).ok_or_else(timeout)?;
        match rx.recv_timeout(left.min(Duration::from_millis(5))) {
            Ok(v) => {
                c.check()?;
                return v;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(offline()),
            Err(_) => (),
        }
    }
}
type WriteJob = (Vec<u8>, SyncSender<Fallible<()>>);
pub struct StdioMcpTransport {
    child: Option<Process>,
    writer: SyncSender<WriteJob>,
    reader: Receiver<Fallible<Value>>,
}
impl StdioMcpTransport {
    pub fn launch(config: McpServerConfig) -> Fallible<Self> {
        let Endpoint::Stdio(path, hash) = config.0 else {
            return Err(denied());
        };
        // Catalog paths must live in a trusted, non-writable installation directory.
        if !crate::hash_file(&path)
            .map_err(|_| denied())?
            .eq_ignore_ascii_case(&hash)
        {
            return Err(denied());
        }
        let mut child = Process::launch(
            Command::new(path)
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .map_err(|_| offline())?;
        let mut input = child.child.stdin.take().ok_or_else(offline)?;
        let mut output = BufReader::new(child.child.stdout.take().ok_or_else(offline)?);
        let (writer, rx) = mpsc::sync_channel::<WriteJob>(1);
        let (tx, reader) = mpsc::sync_channel(2);
        thread::Builder::new()
            .spawn(move || {
                while let Ok((b, done)) = rx.recv() {
                    let r = input
                        .write_all(&b)
                        .and_then(|_| input.flush())
                        .map_err(|_| offline());
                    if done.send(r).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| offline())?;
        thread::Builder::new()
            .spawn(move || {
                loop {
                    let r = frame(&mut output);
                    let stop = r.is_err();
                    if tx.send(r).is_err() || stop {
                        break;
                    }
                }
            })
            .map_err(|_| offline())?;
        Ok(Self {
            child: Some(child),
            writer,
            reader,
        })
    }
}
impl McpTransport for StdioMcpTransport {
    fn send(&mut self, v: &Value) -> Fallible<()> {
        self.send_bounded(v, Duration::from_secs(5), &CancelToken::standalone())
    }
    fn send_bounded(&mut self, v: &Value, d: Duration, c: &CancelToken) -> Fallible<()> {
        c.check()?;
        if self.child.is_none() {
            return Err(offline());
        }
        let mut b = v.to_string().into_bytes();
        b.push(b'\n');
        if b.len() > FRAME {
            return Err(size(FRAME));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.writer.try_send((b, tx)).map_err(|_| offline())?;
        received(&rx, d, c)
    }
    fn recv(&mut self, d: Duration, c: &CancelToken) -> Fallible<Value> {
        c.check()?;
        if self.child.is_none() {
            return Err(offline());
        }
        received(&self.reader, d, c)
    }
    fn close(&mut self) {
        self.child.take();
        while self.reader.try_recv().is_ok() {}
    }
    fn kind(&self) -> &'static str {
        "stdio"
    }
}
/// Optional streaming extension to the frozen, buffered HttpTransport seam.
/// Emit complete SSE data fields only after checking status, origin, session
/// and media type. Return the final JSON response, without replaying events.
pub trait McpEventStream: HttpTransport {
    fn execute_events(
        &self,
        request: &HttpRequest,
        budget: &TimeoutBudget,
        c: &CancelToken,
        emit: &mut dyn FnMut(&[u8]) -> Fallible<()>,
    ) -> Fallible<HttpResponse>;
}
#[derive(Clone)]
enum Backend {
    Buffered(Arc<dyn HttpTransport>),
    Streaming(Arc<dyn McpEventStream>),
}
enum Incoming {
    Event(Value),
    End(HttpResponse),
}
struct Flight {
    rx: Receiver<Fallible<Incoming>>,
    stop: CancelToken,
    url: String,
    limit: usize,
}
impl Drop for Flight {
    fn drop(&mut self) {
        self.stop.cancel()
    }
}
// Even a faulty injected transport cannot tie up the voice turn or create
// unbounded workers. OS implementations must stop I/O on cancellation.
struct Slot;
static BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
impl Drop for Slot {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}
impl Flight {
    fn start(
        http: Backend,
        req: HttpRequest,
        d: Duration,
        limit: usize,
        io: u64,
        c: &CancelToken,
    ) -> Fallible<Self> {
        use std::sync::atomic::Ordering::Relaxed;
        c.check()?;
        if d.is_zero() {
            return Err(timeout());
        }
        if BUSY.fetch_add(1, Relaxed) >= 16 {
            BUSY.fetch_sub(1, Relaxed);
            return Err(offline());
        }
        let slot = Slot;
        let budget = TimeoutBudget {
            connect_timeout: d.min(Duration::from_secs(3)),
            io_timeout: d.min(Duration::from_secs(io)),
            total_timeout: d,
            max_response_bytes: limit,
            max_items: 16,
        };
        let stop = CancelToken::standalone();
        let cancel = stop.clone();
        let parent = c.clone();
        let url = req.url.clone();
        let (tx, rx) = mpsc::sync_channel(2);
        thread::Builder::new()
            .spawn(move || {
                let _slot = slot;
                let mut left = limit;
                let run = || {
                    cancel.check()?;
                    parent.check()?;
                    let response = match http {
                        Backend::Buffered(h) => h.execute(&req, &budget, &cancel, None),
                        Backend::Streaming(h) => {
                            h.execute_events(&req, &budget, &cancel, &mut |bytes| {
                                cancel.check()?;
                                parent.check()?;
                                left = left.checked_sub(bytes.len()).ok_or_else(|| size(limit))?;
                                tx.send(Ok(Incoming::Event(parse_json(bytes)?)))
                                    .map_err(|_| offline())
                            })
                        }
                    };
                    match response {
                        Ok(r) if r.truncated || r.body.len() > left => Err(size(limit)),
                        Ok(r) => Ok(Incoming::End(r)),
                        Err(AdapterError::Cancelled) => Err(AdapterError::Cancelled),
                        Err(AdapterError::Timeout { .. }) => Err(timeout()),
                        Err(AdapterError::SizeLimitExceeded { .. }) => Err(size(limit)),
                        Err(_) => Err(offline()),
                    }
                };
                let _ = tx.send(run());
            })
            .map_err(|_| offline())?;
        Ok(Self {
            rx,
            stop,
            url,
            limit,
        })
    }
    fn next(&self, d: Duration, c: &CancelToken) -> Fallible<Incoming> {
        let item = received(&self.rx, d, c)?;
        if let Incoming::End(r) = &item {
            if r.final_url != self.url || (300..400).contains(&r.status) {
                return Err(denied());
            }
            if r.headers.len() > 64
                || r.headers
                    .iter()
                    .any(|(k, v)| k.len() > 128 || v.len() > 8192 || v.contains(['\r', '\n']))
            {
                return Err(size(self.limit));
            }
        }
        Ok(item)
    }
}
pub(crate) fn exchange(
    http: Arc<dyn HttpTransport>,
    req: HttpRequest,
    op: &Run,
    auth: bool,
) -> Fallible<HttpResponse> {
    let (limit, io) = if auth {
        (256 * 1024, 6)
    } else {
        (1024 * 1024, 12)
    };
    let d = op.left()?;
    let f = Flight::start(Backend::Buffered(http), req, d, limit, io, op.cancel)?;
    let Incoming::End(r) = f.next(op.left()?, op.cancel)? else {
        return Err(malformed());
    };
    op.left()?;
    Ok(r)
}
pub(crate) fn media(r: &HttpResponse) -> Fallible<&str> {
    r.headers
        .get("content-type")
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .ok_or_else(malformed)
}

pub struct StreamableHttpMcpTransport {
    url: String,
    backend: Backend,
    version: String,
    session: Option<String>,
    pending: Option<Flight>,
    queue: std::collections::VecDeque<Value>,
    closed: bool,
}
impl StreamableHttpMcpTransport {
    pub fn new(config: McpServerConfig, http: Arc<dyn HttpTransport>) -> Fallible<Self> {
        Self::build(config, Backend::Buffered(http))
    }
    pub fn streaming(config: McpServerConfig, http: Arc<dyn McpEventStream>) -> Fallible<Self> {
        Self::build(config, Backend::Streaming(http))
    }
    fn build(cfg: McpServerConfig, backend: Backend) -> Fallible<Self> {
        let Endpoint::Https(url) = cfg.0 else {
            return Err(denied());
        };
        Ok(Self {
            url,
            backend,
            version: super::protocol::VERSION.into(),
            session: None,
            pending: None,
            queue: Default::default(),
            closed: false,
        })
    }
    fn collect(&mut self, r: HttpResponse) -> Fallible<()> {
        if r.status != 200 {
            return Err(status(r.status));
        }
        let next_session = if let Some(s) = r.headers.get("mcp-session-id") {
            if !(1..=256).contains(&s.len())
                || !s.bytes().all(|b| b.is_ascii_graphic())
                || self.session.as_ref().is_some_and(|old| old != s)
            {
                return Err(malformed());
            }
            Some(s.clone())
        } else {
            None
        };
        let mut frames = Vec::new();
        match media(&r)?.to_ascii_lowercase().as_str() {
            "application/json" => frames.push(parse_json(&r.body)?),
            "text/event-stream" => {
                let mut data = String::new();
                for line in std::str::from_utf8(&r.body)
                    .map_err(|_| malformed())?
                    .lines()
                {
                    if line.is_empty() && !data.is_empty() {
                        if frames.len() >= 128 {
                            return Err(malformed());
                        }
                        frames.push(parse_json(data.as_bytes())?);
                        data.clear();
                    } else if let Some(field) = line.strip_prefix("data:") {
                        data.push_str(field.trim_start());
                        data.push('\n')
                    }
                }
                if !data.is_empty() {
                    return Err(malformed());
                }
            }
            _ => return Err(malformed()),
        }
        // This POST owns one response; never stash a second result for a future ID.
        if frames.is_empty() || frames.iter().rev().skip(1).any(|v| !is_method_frame(v)) {
            return Err(malformed());
        }
        if let Some(s) = next_session {
            self.session = Some(s);
        }
        self.queue.extend(frames);
        Ok(())
    }
}
fn is_method_frame(v: &Value) -> bool {
    v.get("method").and_then(Value::as_str).is_some()
        && v.get("result").is_none()
        && v.get("error").is_none()
}
fn status(code: u16) -> AdapterError {
    AdapterError::HttpStatus {
        status: code,
        message: "Connector request failed".into(),
    }
}
impl McpTransport for StreamableHttpMcpTransport {
    fn send(&mut self, v: &Value) -> Fallible<()> {
        self.send_bounded(v, Duration::from_secs(12), &CancelToken::standalone())
    }
    fn send_bounded(&mut self, v: &Value, d: Duration, c: &CancelToken) -> Fallible<()> {
        if self.closed {
            return Err(offline());
        }
        let request = v.get("id").is_some() && v.get("method").is_some();
        if request && (self.pending.is_some() || !self.queue.is_empty()) {
            return Err(malformed());
        }
        if v["method"] == "notifications/cancelled" {
            self.pending.take();
            self.queue.clear()
        }
        let mut headers = std::collections::BTreeMap::from([
            (
                "Accept".into(),
                "application/json, text/event-stream".into(),
            ),
            ("Content-Type".into(), "application/json".into()),
            ("MCP-Protocol-Version".into(), self.version.clone()),
        ]);
        if let Some(s) = &self.session {
            headers.insert("Mcp-Session-Id".into(), s.clone());
        }
        let body = v.to_string().into_bytes();
        if body.len() > FRAME {
            return Err(size(FRAME));
        }
        let flight = Flight::start(
            self.backend.clone(),
            HttpRequest {
                method: HttpMethod::Post,
                url: self.url.clone(),
                headers,
                body: Some(body),
                allow_redirects: 0,
            },
            d,
            FRAME,
            12,
            c,
        )?;
        if request {
            self.pending = Some(flight)
        } else {
            match flight.next(d, c)? {
                Incoming::End(r) if r.status == 202 && r.body.is_empty() => (),
                Incoming::End(r) => return Err(status(r.status)),
                _ => return Err(malformed()),
            }
        }
        Ok(())
    }
    fn recv(&mut self, d: Duration, c: &CancelToken) -> Fallible<Value> {
        if let Err(err) = c.check() {
            self.pending.take();
            return Err(err);
        }
        if self.closed {
            return Err(offline());
        }
        if self.queue.is_empty() {
            let item = match self.pending.as_ref().ok_or_else(malformed)?.next(d, c) {
                Ok(item) => item,
                Err(err) => {
                    self.pending.take();
                    return Err(err);
                }
            };
            match item {
                Incoming::Event(v) if is_method_frame(&v) => return Ok(v),
                Incoming::Event(_) => {
                    self.pending.take();
                    return Err(malformed());
                }
                Incoming::End(r) => {
                    self.pending.take();
                    self.collect(r)?
                }
            }
        }
        self.queue.pop_front().ok_or_else(malformed)
    }
    fn close(&mut self) {
        self.pending.take();
        self.queue.clear();
        self.closed = true;
        self.session = None
    }
    fn kind(&self) -> &'static str {
        "streamable-http"
    }
    fn protocol(&mut self, v: &str) {
        self.version = v.into()
    }
    fn secrets(&self) -> Vec<&str> {
        self.session.as_deref().into_iter().collect()
    }
}
