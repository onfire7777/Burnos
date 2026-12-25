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
    active_calls: usize,
}
// SAFETY: All reads, writes, active-call reference counts, and handle ownership
// transfers on the raw WinHTTP request pointer are serialized through
// `CancelHandle`'s Mutex so `WinHttpCloseHandle` is invoked at most once and
// never while any WinHTTP API call holds or is about to pass the handle.
unsafe impl Send for CancelState {}

struct CancelHandle(Mutex<CancelState>);

impl CancelHandle {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(CancelState {
            handle: null_mut(),
            cancelled: false,
            active_calls: 0,
        })))
    }

    fn attach_with(
        self: &Arc<Self>,
        raw: *mut c_void,
        close_fn: impl FnOnce(*mut c_void),
    ) -> Result<Option<RequestHandle>> {
        if raw.is_null() {
            return Err(UNAVAILABLE.into());
        }
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled {
            drop(state);
            close_fn(raw);
            return Ok(None);
        }
        state.handle = raw;
        Ok(Some(RequestHandle {
            shared: Arc::clone(self),
        }))
    }

    fn attach(self: &Arc<Self>, raw: *mut c_void) -> Result<Option<RequestHandle>> {
        self.attach_with(raw, close_winhttp_handle)
    }

    fn close_with(&self, close_fn: impl FnOnce(*mut c_void)) {
        let raw = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.cancelled = true;
            if state.active_calls == 0 {
                std::mem::replace(&mut state.handle, null_mut())
            } else {
                // Defer closing until the last active WinHTTP call completes.
                null_mut()
            }
        };
        if !raw.is_null() {
            close_fn(raw);
        }
    }

    fn close(&self) {
        self.close_with(close_winhttp_handle);
    }

    fn begin_call(&self) -> Option<*mut c_void> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled || state.handle.is_null() {
            return None;
        }
        state.active_calls += 1;
        Some(state.handle)
    }

    fn end_call_with(&self, close_fn: impl FnOnce(*mut c_void)) {
        let raw = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.active_calls = state.active_calls.saturating_sub(1);
            if state.active_calls == 0 && state.cancelled {
                std::mem::replace(&mut state.handle, null_mut())
            } else {
                null_mut()
            }
        };
        if !raw.is_null() {
            close_fn(raw);
        }
    }
}

fn close_winhttp_handle(raw: *mut c_void) {
    // SAFETY: Caller has extracted exclusive ownership of a valid WinHTTP
    // HINTERNET with `active_calls == 0`, so this is the sole close call.
    unsafe {
        WinHttpCloseHandle(raw);
    }
}

struct ActiveCall<'a> {
    raw: *mut c_void,
    shared: &'a CancelHandle,
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.shared.end_call_with(close_winhttp_handle);
    }
}

struct RequestHandle {
    shared: Arc<CancelHandle>,
}

impl RequestHandle {
    fn begin_call(&self) -> Option<ActiveCall<'_>> {
        let raw = self.shared.begin_call()?;
        Some(ActiveCall {
            raw,
            shared: &self.shared,
        })
    }

    fn call<T>(&self, op: impl FnOnce(*mut c_void) -> T) -> Option<T> {
        let guard = self.begin_call()?;
        Some(op(guard.raw))
    }
}

impl Drop for RequestHandle {
    fn drop(&mut self) {
        let raw = {
            let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.active_calls == 0 {
                std::mem::replace(&mut state.handle, null_mut())
            } else {
                state.cancelled = true;
                null_mut()
            }
        };
        if !raw.is_null() {
            close_winhttp_handle(raw);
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
        let Some(ok) = r.call(|raw| {
            WinHttpSetOption(
                raw,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw const disable).cast(),
                size_of::<u32>() as u32,
            )
        }) else {
            return Ok(());
        };
        check(ok)?;
        let Some(ok) = r.call(|raw| {
            WinHttpSetOption(
                raw,
                WINHTTP_OPTION_DECOMPRESSION,
                (&raw const decompression).cast(),
                size_of::<u32>() as u32,
            )
        }) else {
            return Ok(());
        };
        check(ok)?;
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
        let sent = r.call(|raw| {
            WinHttpSendRequest(
                raw,
                headers.as_ptr(),
                headers.len() as u32,
                if post { bytes.as_ptr().cast() } else { null() },
                len,
                len,
                0,
            )
        });
        wipe(&mut headers);
        let Some(ok) = sent else {
            return Ok(());
        };
        check(ok)?;
        if !sink.active() {
            return Ok(());
        }
        let Some(ok) = r.call(|raw| WinHttpReceiveResponse(raw, null_mut())) else {
            return Ok(());
        };
        check(ok)?;
        let mut code = 0u32;
        let mut size = size_of::<u32>() as u32;
        let Some(ok) = r.call(|raw| {
            WinHttpQueryHeaders(
                raw,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut code).cast(),
                &mut size,
                null_mut(),
            )
        }) else {
            return Ok(());
        };
        check(ok)?;
        if !sink.status(code) {
            return Ok(());
        }
        if sink.page {
            let mut mime = [0u16; 256];
            let mut n = std::mem::size_of_val(&mime) as u32;
            let Some((ok, last_err)) = r.call(|raw| {
                let ok = WinHttpQueryHeaders(
                    raw,
                    WINHTTP_QUERY_CONTENT_TYPE,
                    null(),
                    mime.as_mut_ptr().cast(),
                    &mut n,
                    null_mut(),
                );
                let err = if ok == 0 { GetLastError() } else { 0 };
                (ok, err)
            }) else {
                return Ok(());
            };
            let content_type = if ok != 0 {
                let count = mime.iter().position(|n| *n == 0).unwrap_or(mime.len());
                String::from_utf16_lossy(&mime[..count])
            } else if last_err == ERROR_WINHTTP_HEADER_NOT_FOUND {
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
            let Some(ok) = r.call(|raw| {
                WinHttpReadData(
                    raw,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                )
            }) else {
                return Ok(());
            };
            check(ok)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn cancel_handle_defers_close_until_active_call_finishes_and_never_double_closes() {
        let closed = AtomicUsize::new(0);
        let dummy = std::ptr::dangling_mut::<c_void>();
        let cancel = CancelHandle::new();

        // Attach handle under normal conditions.
        let req = cancel
            .attach_with(dummy, |_| {
                closed.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap()
            .expect("attached request");
        assert_eq!(closed.load(Ordering::SeqCst), 0);

        // Worker starts a WinHTTP call.
        let ptr = cancel.begin_call().expect("active call acquires handle");
        assert_eq!(ptr, dummy);

        // Concurrent cancel while call is in flight MUST NOT close the handle yet.
        cancel.close_with(|_| {
            closed.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(closed.load(Ordering::SeqCst), 0);

        // Any subsequent call attempt sees cancellation immediately and never gets the handle.
        assert!(cancel.begin_call().is_none());

        // Ending the in-flight call triggers the single deferred close.
        cancel.end_call_with(|p| {
            assert_eq!(p, dummy);
            closed.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        // Subsequent close / RequestHandle drop never double-close.
        cancel.close_with(|_| {
            closed.fetch_add(1, Ordering::SeqCst);
        });
        drop(req);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancel_before_attach_closes_immediately_and_cancel_between_calls_prevents_reuse() {
        let closed = AtomicUsize::new(0);
        let dummy = std::ptr::dangling_mut::<c_void>();

        // Case 1: cancelled before attach -> attach closes handle and returns Ok(None).
        let pre_cancelled = CancelHandle::new();
        pre_cancelled.close_with(|_| {
            closed.fetch_add(1, Ordering::SeqCst);
        });
        let attached = pre_cancelled
            .attach_with(dummy, |p| {
                assert_eq!(p, dummy);
                closed.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        assert!(attached.is_none());
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        // Case 2: cancelled between calls (active_calls == 0) -> closes immediately, next call is None.
        let cancel = CancelHandle::new();
        let req = cancel
            .attach_with(dummy, |_| {
                closed.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap()
            .unwrap();
        assert_eq!(cancel.begin_call(), Some(dummy));
        cancel.end_call_with(|_| {
            closed.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        cancel.close_with(|p| {
            assert_eq!(p, dummy);
            closed.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(closed.load(Ordering::SeqCst), 2);
        assert!(cancel.begin_call().is_none());
        drop(req);
        assert_eq!(closed.load(Ordering::SeqCst), 2);
    }
}
