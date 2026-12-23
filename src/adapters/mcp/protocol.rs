use super::{
    boundary::*,
    client::McpClient,
    transport::{FRAME, McpTransport},
};
use crate::adapters::core::*;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) const VERSION: &str = "2025-11-25";
impl<T: McpTransport> McpClient<T> {
    pub(super) fn rpc(&mut self, method: &str, mut params: Value, op: &Run) -> Fallible<Value> {
        let serial = self.serial.checked_add(1).ok_or_else(denied)?;
        self.serial = serial;
        params["_meta"]["progressToken"] = json!(serial);
        let request = json!({"jsonrpc":"2.0","id":serial,"method":method,"params":params});
        if request.to_string().len() > FRAME {
            return Err(size(FRAME));
        }
        let io = Duration::from_secs(if method.ends_with("/list") || method == "initialize" {
            5
        } else {
            12
        });
        let r = (|| {
            self.wire
                .send_bounded(&request, op.left()?.min(io), op.cancel)?;
            let mut last = None;
            for _ in 0..128 {
                let mut msg = self.wire.recv(op.left()?.min(io), op.cancel)?;
                op.left()?;
                if msg["jsonrpc"] != "2.0" || !msg.is_object() {
                    return Err(malformed());
                }
                if let Some(m) = msg.get("method") {
                    if msg.get("result").is_some()
                        || msg.get("error").is_some()
                        || msg.get("params").is_some_and(|p| !p.is_object())
                    {
                        return Err(malformed());
                    }
                    let method = m.as_str().ok_or_else(malformed)?;
                    if let Some(i) = msg.get("id") {
                        if !(i.is_i64() || i.as_str().is_some_and(|x| x.len() <= 128)) {
                            return Err(malformed());
                        }
                        let reply = if method == "ping" {
                            json!({"jsonrpc":"2.0","id":i,"result":{}})
                        } else {
                            json!({"jsonrpc":"2.0","id":i,"error":{"code":-32601,"message":"Unsupported request"}})
                        };
                        self.wire
                            .send_bounded(&reply, op.left()?.min(io), op.cancel)?;
                        continue;
                    }
                    let p = &msg["params"];
                    match method {
                        "notifications/progress" => {
                            if p["progressToken"] != serial {
                                continue;
                            }
                            let n = p["progress"]
                                .as_f64()
                                .filter(|&v| v >= 0. && v <= (u64::MAX as f64))
                                .ok_or_else(malformed)?;
                            let total = p
                                .get("total")
                                .map(|t| {
                                    t.as_f64()
                                        .filter(|&v| v >= n && v <= u64::MAX as f64)
                                        .ok_or_else(malformed)
                                })
                                .transpose()?;
                            if last.is_some_and(|v| v >= n) {
                                return Err(malformed());
                            }
                            last = Some(n);
                            let raw = p
                                .get("message")
                                .map(|v| {
                                    v.as_str().filter(|s| s.len() <= 4096).ok_or_else(malformed)
                                })
                                .transpose()?
                                .unwrap_or("Working");
                            let safe = if scan_untrusted_text(raw).is_empty() {
                                redact_secrets(raw, &self.wire.secrets())
                            } else {
                                "Working".into()
                            };
                            op.update(
                                "ServerProgress",
                                Some(n as u64),
                                total.map(|v| v as u64),
                                &safe,
                            )?;
                        }
                        "notifications/tools/list_changed" => {
                            self.tools.clear();
                            self.tool_sources.clear();
                            self.epochs[0] += 1
                        }
                        "notifications/resources/list_changed" => {
                            self.resources.clear();
                            self.epochs[1] += 1
                        }
                        "notifications/prompts/list_changed" => {
                            self.prompts.clear();
                            self.epochs[2] += 1
                        }
                        "notifications/cancelled" if p["requestId"] == serial => {
                            return Err(AdapterError::Cancelled);
                        }
                        _ => (),
                    }
                    continue;
                }
                if msg["id"] != serial || msg.get("params").is_some() {
                    return Err(malformed());
                }
                match (msg.get("result"), msg.get("error")) {
                    (Some(v), None) if v.is_object() => return Ok(msg["result"].take()),
                    (None, Some(e)) if e["code"].is_i64() && e["message"].is_string() => {
                        return Err(AdapterError::Transport {
                            message: "Server declined request".into(),
                        });
                    }
                    _ => return Err(malformed()),
                }
            }
            Err(malformed())
        })();
        if let Err(e) = &r {
            if method != "initialize"
                && matches!(e, AdapterError::Cancelled | AdapterError::Timeout { .. })
            {
                let _=self.wire.send_bounded(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":serial}}),Duration::from_millis(50),&CancelToken::standalone());
            }
            // Never hand a stale frame, interrupted stream or poisoned slot to the next turn.
            self.ready = false;
            self.wire.close();
        }
        r
    }
}
