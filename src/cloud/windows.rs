//! Synchronous WinHTTP calls stay on a worker. The controlling request
//! can be cancelled without blocking voice controls on a network read.
use super::*;
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
};
use windows_sys::Win32::Networking::WinHttp::*;

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a Handle exclusively owns a successful WinHTTP return.
        unsafe {
            WinHttpCloseHandle(self.0);
        }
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

pub(super) fn start(target: Address, exchange: Exchange, sink: Sink) -> Result<()> {
    std::thread::Builder::new()
        .name("burnos-provider-http".into())
        .spawn(move || {
            if perform(target, exchange, &sink).is_err() {
                sink.fail(UNAVAILABLE)
            }
        })?;
    Ok(())
}
fn perform(target: Address, exchange: Exchange, sink: &Sink) -> Result<()> {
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
        let r = handle(WinHttpOpenRequest(
            c.0,
            method.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        ))?;
        check(WinHttpSetOption(
            r.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&raw const disable).cast(),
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
            r.0,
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
        check(WinHttpReceiveResponse(r.0, null_mut()))?;
        let mut code = 0u32;
        let mut size = size_of::<u32>() as u32;
        check(WinHttpQueryHeaders(
            r.0,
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
            check(WinHttpQueryHeaders(
                r.0,
                WINHTTP_QUERY_CONTENT_TYPE,
                null(),
                mime.as_mut_ptr().cast(),
                &mut n,
                null_mut(),
            ))?;
            let count = mime.iter().position(|n| *n == 0).unwrap_or(mime.len());
            if !sink.accepts_type(&String::from_utf16_lossy(&mime[..count])) {
                return Ok(());
            }
        }
        let mut buf = [0u8; 8192];
        while sink.active() {
            let mut n = 0;
            check(WinHttpReadData(
                r.0,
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
