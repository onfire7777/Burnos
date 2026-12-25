//! Synchronous WinHTTP calls stay on a worker. The controlling request
//! can be cancelled without blocking voice controls on a network read.
use super::*;
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
    sync::Mutex,
};
use windows_sys::Win32::{Foundation::GetLastError, Networking::WinHttp::*};

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a Handle exclusively owns a successful WinHTTP return.
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

struct CancelState {
    handle: *mut c_void,
    cancelled: bool,
}
// SAFETY: All reads, writes, and handle ownership transfers on the raw
// WinHTTP request pointer are serialized through `CancelHandle`'s Mutex so
// `WinHttpCloseHandle` is invoked at most once.
unsafe impl Send for CancelState {}

struct CancelHandle(Mutex<CancelState>);

impl CancelHandle {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(CancelState {
            handle: null_mut(),
            cancelled: false,
        })))
    }

    fn attach(self: &Arc<Self>, raw: *mut c_void) -> Result<Option<RequestHandle>> {
        if raw.is_null() {
            return Err(UNAVAILABLE.into());
        }
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled {
            drop(state);
            // SAFETY: `raw` is a fresh WinHTTP request handle owned exclusively here.
            unsafe {
                WinHttpCloseHandle(raw);
            }
            return Ok(None);
        }
        state.handle = raw;
        Ok(Some(RequestHandle {
            raw,
            shared: Arc::clone(self),
        }))
    }

    fn close(&self) {
        let raw = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.cancelled = true;
            std::mem::replace(&mut state.handle, null_mut())
        };
        if !raw.is_null() {
            // SAFETY: `raw` was transferred out of `state.handle`, so this is
            // the sole `WinHttpCloseHandle` call for the request handle.
            unsafe {
                WinHttpCloseHandle(raw);
            }
        }
    }
}

struct RequestHandle {
    raw: *mut c_void,
    shared: Arc<CancelHandle>,
}

impl Drop for RequestHandle {
    fn drop(&mut self) {
        let raw = {
            let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut state.handle, null_mut())
        };
        if !raw.is_null() {
            // SAFETY: `raw` was still owned by `state.handle`, so this is the
            // sole `WinHttpCloseHandle` call for the request handle.
            unsafe {
                WinHttpCloseHandle(raw);
            }
        }
    }
}

pub(super) struct Session(Arc<CancelHandle>);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn handle(ptr: *mut c_void) -> Result<Handle> {
    if ptr.is_null() {
        Err(UNAVAILABLE.into())
    } else {
        Ok(Handle(ptr))
    }
}
fn check(ok: i32) -> Result<()> {
    if ok == 0 {
        Err(UNAVAILABLE.into())
    } else {
        Ok(())
    }
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

impl Session {
    pub(super) fn start(target: Address, exchange: Exchange, sink: Sink) -> Result<Self> {
        let cancel = CancelHandle::new();
        let worker_cancel = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("burnos-provider-http".into())
            .spawn(move || {
                if perform(target, exchange, &sink, &worker_cancel).is_err() {
                    sink.fail(UNAVAILABLE)
                }
            })?;
        Ok(Self(cancel))
    }
}

fn perform(
    target: Address,
    exchange: Exchange,
    sink: &Sink,
    cancel: &Arc<CancelHandle>,
) -> Result<()> {
    if !sink.active() {
        return Ok(());
    }
    let (key, body) = match exchange {
        Exchange::Provider { key, body } => (Some(key), body),
        Exchange::Page => (None, None),
    };
    let post = body.is_some();
    let bytes = body.as_deref().unwrap_or_default();
    let len = u32::try_from(bytes.len())?;
    let agent = wide("BurnOS/2");
    let host = wide(&target.host);
    let path = wide(&target.path);
    let method = wide(if post { "POST" } else { "GET" });
    let flags = if target.secure {
        WINHTTP_FLAG_SECURE
    } else {
        0
    };
    let disable =
        WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
    let decompression = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
    // SAFETY: synchronous API, zero-terminated OS strings and no callbacks.
    // Requests, body and session stay alive through the last blocking call.
    // No certificate or hostname validation options are relaxed.
    unsafe {
        let s = handle(WinHttpOpen(
            agent.as_ptr(),
            if target.secure {
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
            } else {
                WINHTTP_ACCESS_TYPE_NO_PROXY
            },
            null(),
            null(),
            0,
        ))?;
        check(WinHttpSetTimeouts(s.0, 5000, 6000, 12000, 20000))?;
        let c = handle(WinHttpConnect(s.0, host.as_ptr(), target.port, 0))?;
        let Some(r) = cancel.attach(WinHttpOpenRequest(
            c.0,
            method.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        ))?
        else {
            return Ok(());
        };
        check(WinHttpSetOption(
            r.raw,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&raw const disable).cast(),
            size_of::<u32>() as u32,
        ))?;
        check(WinHttpSetOption(
            r.raw,
            WINHTTP_OPTION_DECOMPRESSION,
            (&raw const decompression).cast(),
            size_of::<u32>() as u32,
        ))?;
        if !sink.active() {
            return Ok(());
        }
        let mut headers = Vec::with_capacity(key.as_ref().map_or(0, |s| s.0.len()) + 180);
        if let Some(key) = &key {
            headers.extend("Authorization: Bearer ".encode_utf16());
            headers.extend(key.as_str().encode_utf16());
            headers.extend("\r\nCache-Control: no-store\r\n".encode_utf16());
            headers.extend(
                if post {
                    "Content-Type: application/json\r\nAccept: text/event-stream\r\n"
                } else {
                    "Accept: application/json\r\n"
                }
                .encode_utf16(),
            );
        } else {
            headers.extend(
                "Cache-Control: no-store\r\nAccept: text/html, application/xhtml+xml\r\n"
                    .encode_utf16(),
            );
        }
        let ok = WinHttpSendRequest(
            r.raw,
            headers.as_ptr(),
            headers.len() as u32,
            if post { bytes.as_ptr().cast() } else { null() },
            len,
            len,
            0,
        );
        wipe(&mut headers);
        check(ok)?;
        if !sink.active() {
            return Ok(());
        }
        check(WinHttpReceiveResponse(r.raw, null_mut()))?;
        let mut code = 0u32;
        let mut size = size_of::<u32>() as u32;
        check(WinHttpQueryHeaders(
            r.raw,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut code).cast(),
            &mut size,
            null_mut(),
        ))?;
        if !sink.status(code) {
            return Ok(());
        }
        if sink.page {
            let mut mime = [0u16; 256];
            let mut n = std::mem::size_of_val(&mime) as u32;
            let content_type = if WinHttpQueryHeaders(
                r.raw,
                WINHTTP_QUERY_CONTENT_TYPE,
                null(),
                mime.as_mut_ptr().cast(),
                &mut n,
                null_mut(),
            ) != 0
            {
                let count = mime.iter().position(|n| *n == 0).unwrap_or(mime.len());
                String::from_utf16_lossy(&mime[..count])
            } else if GetLastError() == ERROR_WINHTTP_HEADER_NOT_FOUND {
                String::new()
            } else {
                return Err(UNAVAILABLE.into());
            };
            if !sink.accepts_type(&content_type) {
                return Ok(());
            }
        }
        let mut buf = [0u8; 8192];
        while sink.active() {
            let mut n = 0;
            check(WinHttpReadData(
                r.raw,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut n,
            ))?;
            if n == 0 {
                sink.finish();
                break;
            }
            if !sink.chunk(&buf[..n as usize]) {
                break;
            }
        }
    }
    Ok(())
}
