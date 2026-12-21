//! A single-owner MCP stdio connection. Only the app constructs a transport.
//! The two pipe threads bound both frames and queues. A stalled server cannot
//! block a window event, and an expired call is never replayed automatically.
use crate::{Result, platform::process::Process};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};

const MAX_FRAME: u64 = 2 * 1024 * 1024;
const PROTOCOL: &str = "2025-11-25";

pub(crate) struct Connection {
    process: Process,
    write: Option<SyncSender<Vec<u8>>>,
    read: Receiver<Value>,
    serial: u64,
    cancel: Option<crate::tools::Cancel>,
    pub name: String,
    pub version: String,
}

fn frame(input: &mut impl BufRead) -> Option<Value> {
    let mut bytes = Vec::new();
    let n = input
        .take(MAX_FRAME + 1)
        .read_until(b'\n', &mut bytes)
        .ok()?;
    if n as u64 > MAX_FRAME || !bytes.ends_with(b"\n") {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    (value.get("jsonrpc")?.as_str()? == "2.0").then_some(value)
}

impl Connection {
    pub fn launch(command: &mut Command) -> Result<Self> {
        Self::start(command, PROTOCOL, None)
    }

    /// Keep the browser's older, explicitly pinned MCP dialect out of
    /// Mnemosyne's version negotiation and structured tool responses.
    pub fn browser(command: &mut Command, cancel: crate::tools::Cancel) -> Result<Self> {
        Self::start(command, "2024-11-05", Some(cancel))
    }

    fn start(
        command: &mut Command,
        protocol: &'static str,
        cancel: Option<crate::tools::Cancel>,
    ) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = Process::launch(command)?;
        let mut output = process.child.stdin.take().ok_or("MCP input unavailable")?;
        let mut input = BufReader::new(
            process
                .child
                .stdout
                .take()
                .ok_or("MCP output unavailable")?,
        );
        let (write, outgoing) = mpsc::sync_channel::<Vec<u8>>(3);
        let (incoming, read) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            while let Ok(line) = outgoing.recv() {
                if output
                    .write_all(&line)
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            while let Some(value) = frame(&mut input) {
                if incoming.send(value).is_err() {
                    break;
                }
            }
        });
        let mut connection = Self {
            process,
            write: Some(write),
            read,
            serial: 0,
            cancel,
            name: String::new(),
            version: String::new(),
        };
        let reply = connection.rpc(
            "initialize",
            json!({
                "clientInfo":{"name":"BurnOS","version":env!("CARGO_PKG_VERSION")},
                "protocolVersion":protocol,"capabilities":{}
            }),
            Duration::from_secs(18),
        )?;
        if reply["protocolVersion"] != protocol || !reply["capabilities"]["tools"].is_object() {
            return Err("Incompatible MCP server".into());
        }
        connection.name = reply["serverInfo"]["name"]
            .as_str()
            .ok_or("Missing MCP name")?
            .to_owned();
        connection.version = reply["serverInfo"]["version"]
            .as_str()
            .ok_or("Missing MCP version")?
            .to_owned();
        connection.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok(connection)
    }

    fn check(&self) -> Result<()> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err("MCP session closed".into());
        }
        Ok(())
    }
    fn send(&self, value: Value) -> Result<()> {
        self.check()?;
        let mut bytes = serde_json::to_vec(&value)?;
        if bytes.len() >= MAX_FRAME as usize {
            return Err("MCP request too large".into());
        }
        bytes.push(b'\n');
        self.write
            .as_ref()
            .ok_or("MCP connection closed")?
            .try_send(bytes)
            .map_err(|_| "MCP transport unavailable")?;
        Ok(())
    }

    pub fn rpc(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let end = Instant::now() + timeout;
        self.serial += 1;
        self.send(json!({"jsonrpc":"2.0","method":method,"id":self.serial,"params":params}))?;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("MCP time limit".into());
            }
            self.check()?;
            let wait = if self.cancel.is_some() {
                remaining.min(Duration::from_millis(50))
            } else {
                remaining
            };
            let mut reply = match self.read.recv_timeout(wait) {
                Ok(reply) => reply,
                Err(mpsc::RecvTimeoutError::Timeout) if wait < remaining => continue,
                Err(_) => return Err("MCP stopped or timed out".into()),
            };
            if let Some(method) = reply["method"].as_str() {
                // A server can ping us. Never execute callbacks, open links or
                // forward an unsolicited request to the user command router.
                if let Some(id) = reply.get("id") {
                    let value = if method == "ping" {
                        json!({"jsonrpc":"2.0","id":id,"result":{}})
                    } else {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported method"}})
                    };
                    self.send(value)?;
                }
                continue;
            }
            if reply["id"] != self.serial
                || reply.get("error").is_some()
                || !reply["result"].is_object()
            {
                return Err("Invalid MCP response".into());
            }
            return Ok(reply["result"].take());
        }
    }

    pub fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let mut result = self.rpc(
            "tools/call",
            json!({"name":name,"arguments":arguments}),
            Duration::from_secs(12),
        )?;
        if result["isError"] == true {
            return Err("The MCP server declined this operation".into());
        }
        if let Some(v) = result
            .get_mut("structuredContent")
            .filter(|v| v.is_object())
        {
            return Ok(v.take());
        }
        let text = result["content"][0]["text"]
            .as_str()
            .ok_or("MCP did not return structured data")?;
        Ok(serde_json::from_str(text)?)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.write.take();
        if self.check().is_err() {
            return;
        }
        let end = Instant::now() + Duration::from_millis(450);
        while Instant::now() < end {
            if self.process.try_exit().is_ok_and(|s| s.is_some()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Process::drop closes the whole service group on timeout.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stdio_framing_bounds_and_version() {
        let line = b"{\"jsonrpc\":\"2.0\",\"id\":1}\n";
        assert!(frame(&mut line.as_slice()).is_some());
        assert!(frame(&mut &line[..line.len() - 1]).is_none());
        assert!(frame(&mut b"{}\n".as_slice()).is_none());
        assert!(frame(&mut b"{\"jsonrpc\":\"1.0\"}\n".as_slice()).is_none());
        let mut long = vec![b' '; MAX_FRAME as usize];
        long.extend_from_slice(line);
        assert!(frame(&mut long.as_slice()).is_none());
    }
}
