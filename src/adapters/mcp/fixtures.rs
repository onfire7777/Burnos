//! Fictional endpoints only. Production hostnames are never resolved.
use crate::adapters::core::*;
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};
pub const URL: &str = "https://fruit.test/mcp";
pub fn response(v: Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        final_url: String::new(),
        headers: [("content-type".into(), "application/json".into())].into(),
        body: v.to_string().into_bytes(),
        truncated: false,
    }
}
pub fn accepted() -> HttpResponse {
    HttpResponse {
        status: 202,
        body: vec![],
        ..response(Value::Null)
    }
}
pub fn sse(items: Vec<Value>) -> HttpResponse {
    HttpResponse {
        headers: [(
            "content-type".into(),
            "text/event-stream; charset=utf-8".into(),
        )]
        .into(),
        body: items
            .into_iter()
            .map(|v| format!("data: {v}\r\n\r\n"))
            .collect::<String>()
            .into_bytes(),
        ..response(Value::Null)
    }
}
pub struct Mock {
    pub replies: Mutex<VecDeque<HttpResponse>>,
    pub sent: Mutex<Vec<HttpRequest>>,
}
impl Mock {
    pub fn new(v: Vec<HttpResponse>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(v.into()),
            sent: Mutex::default(),
        })
    }
}
impl HttpTransport for Mock {
    fn execute(
        &self,
        req: &HttpRequest,
        _: &TimeoutBudget,
        c: &CancelToken,
        _: Option<&dyn ProgressSink>,
    ) -> Result<HttpResponse, AdapterError> {
        c.check()?;
        assert_eq!(req.allow_redirects, 0);
        self.sent.lock().unwrap().push(req.clone());
        let mut r = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(super::boundary::timeout)?;
        if r.final_url.is_empty() {
            r.final_url = req.url.clone()
        }
        Ok(r)
    }
}
struct Local(Mutex<TcpStream>);
impl HttpTransport for Local {
    fn execute(
        &self,
        req: &HttpRequest,
        _: &TimeoutBudget,
        c: &CancelToken,
        _: Option<&dyn ProgressSink>,
    ) -> Result<HttpResponse, AdapterError> {
        let mut stream = self.0.lock().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        stream
            .write_all(
                format!(
                    "POST /fixture HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
                    req.body.as_deref().unwrap_or_default().len()
                )
                .as_bytes(),
            )
            .unwrap();
        stream
            .write_all(req.body.as_deref().unwrap_or_default())
            .unwrap();
        loop {
            c.check()?;
            match stream.read(&mut [0; 1]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                _ => return Err(super::boundary::offline()),
            }
        }
    }
}
pub fn loopback_stall() -> (Arc<dyn HttpTransport>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    let handle = std::thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        let mut data = [0; 1024];
        while let Ok(n) = peer.read(&mut data) {
            if n == 0 {
                break;
            }
        }
    });
    (Arc::new(Local(Mutex::new(socket))), handle)
}
