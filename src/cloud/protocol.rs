//! Text-only Responses subset shared by the two providers. Unknown output
//! types never become app actions. Even a complete sentence is provisional
//! until the provider reports a completed response.
use super::*;
use crate::{harness::sensitive, store::Dialogue, tools::normal};
use serde_json::{Value, json};

fn valid_model(id: &str) -> bool {
    (1..=180).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/+".contains(&b))
        && !id.starts_with(['-', ':', '/', '.'])
        && !id.contains("..")
        && !sensitive(&normal(id))
}

pub(super) fn catalog(provider: Provider, v: &Value) -> Result<Vec<String>> {
    let mut models = v["data"]
        .as_array()
        .ok_or("Expected a model list.")?
        .iter()
        .filter(|model| {
            model["architecture"]["output_modalities"]
                .as_array()
                .is_none_or(|m| m.iter().any(|v| v == "text"))
        })
        .filter_map(|model| model["id"].as_str())
        .filter(|s| valid_model(s))
        .filter(|s| match provider {
            Provider::OpenRouter => true,
            Provider::OpenAI => {
                let chat = ["gpt-", "chatgpt-", "o1", "o3", "o4"]
                    .iter()
                    .any(|p| s.starts_with(p));
                chat && ![
                    "audio",
                    "transcrib",
                    "tts",
                    "realtime",
                    "image",
                    "embedding",
                    "-search",
                    "-research",
                    "-instruct",
                    "-moderation",
                ]
                .iter()
                .any(|p| s.contains(p))
            }
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    models.sort_unstable();
    models.dedup();
    if models.is_empty() {
        return Err("No text models were listed for this account.".into());
    }
    // Group short, low-latency candidates near the front. The user still
    // selects each role. A list entry never implicitly chooses a paid model.
    models.sort_by_key(|id| {
        let id = id.to_lowercase();
        (
            !id.ends_with(":free"),
            !["mini", "nano", "flash", "haiku"]
                .iter()
                .any(|s| id.contains(s)),
            id.as_bytes()
                .windows(5)
                .any(|w| w.starts_with(b"-20") && w[3..].iter().all(u8::is_ascii_digit)),
        )
    });
    Ok(models)
}

pub(super) fn message(
    model: &str,
    instruction: &str,
    history: &[Dialogue],
    question: &str,
    agent: bool,
) -> Result<Vec<u8>> {
    if !valid_model(model)
        || question.len() > 4096
        || question.trim().is_empty()
        || sensitive(&normal(question))
    {
        return Err("Check the selected model and keep secrets out of your request.".into());
    }
    let mut input = vec![];
    if !agent {
        for turn in history {
            if !turn.superseded
                && !sensitive(&normal(&turn.request))
                && !sensitive(&normal(&turn.answer))
            {
                input.push(json!({"role":"user","content":turn.request}));
                input.push(json!({"role":"assistant","content":turn.answer}));
            }
        }
    }
    input.push(json!({"role":"user","content":question}));
    let body = serde_json::to_vec(&json!({
        "model":model,"instructions":instruction,"input":input,
        "stream":true,"store":false,"max_output_tokens": if agent{1600}else{900}
    }))?;
    if body.len() > 96 * 1024 {
        return Err("Start a new conversation for a smaller request.".into());
    }
    Ok(body)
}

const INVALID: &str = "The provider returned an unreadable response.";
const FAILED: &str =
    "The provider stopped before completing the response. Try again or say use local.";
const LIMIT: usize = 16 * 1024;

#[derive(Default)]
pub(super) struct Events {
    line: Vec<u8>,
    data: Vec<u8>,
    text: String,
    complete: bool,
    usage: Option<crate::usage::Sample>,
}
impl Events {
    pub fn feed(&mut self, bytes: &[u8], preview: &mut impl FnMut(&str)) -> Result<()> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if self.line.len() + part.len() > 256 * 1024 {
                return Err(INVALID.into());
            }
            self.line.extend_from_slice(part);
            if self.line.last() != Some(&b'\n') {
                continue;
            }
            let line = self.line.trim_ascii_end();
            if line.is_empty() {
                if !self.data.is_empty() {
                    self.event(preview)?;
                    self.data.clear();
                }
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if self.data.len() + data.len() > 256 * 1024 {
                    return Err(INVALID.into());
                }
                if !self.data.is_empty() {
                    self.data.push(b'\n')
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
            self.line.clear();
        }
        Ok(())
    }

    fn event(&mut self, preview: &mut impl FnMut(&str)) -> Result<()> {
        if self.data == b"[DONE]" && self.complete {
            return Ok(());
        }
        if self.complete || self.data == b"[DONE]" {
            return Err(FAILED.into());
        }
        let object: Value = serde_json::from_slice(&self.data).map_err(|_| INVALID)?;
        if !object["error"].is_null() {
            return Err(FAILED.into());
        }
        match object["type"].as_str().ok_or(INVALID)? {
            "response.output_text.delta" => {
                let delta = object["delta"].as_str().ok_or(INVALID)?;
                if self.text.len() + delta.len() > LIMIT || delta.contains('\0') {
                    return Err(INVALID.into());
                }
                self.text.push_str(delta);
                if self.text.len() <= 320 && !sensitive(&normal(&self.text)) {
                    preview(&self.text);
                }
            }
            "response.failed" | "response.incomplete" | "response.cancelled" | "error" => {
                return Err(FAILED.into());
            }
            "response.completed" => {
                let r = &object["response"];
                if r["status"] != "completed" || !r["error"].is_null() {
                    return Err(FAILED.into());
                }
                let mut final_text = String::new();
                for output in r["output"].as_array().ok_or(INVALID)? {
                    match output["type"].as_str() {
                        Some("reasoning") => continue,
                        Some("message") if output["role"] == "assistant" => {}
                        _ => return Err("The model returned an unsupported action.".into()),
                    }
                    for part in output["content"].as_array().ok_or(INVALID)? {
                        let s = match part["type"].as_str() {
                            Some("output_text") => part["text"].as_str(),
                            Some("refusal") => part["refusal"].as_str(),
                            _ => None,
                        }
                        .ok_or(INVALID)?;
                        if s.len() + final_text.len() > LIMIT || s.contains('\0') {
                            return Err(INVALID.into());
                        }
                        final_text.push_str(s)
                    }
                }
                if !self.text.is_empty() && self.text != final_text {
                    return Err("The provider changed the streamed reply. Please try again.".into());
                }
                if final_text.trim().is_empty() {
                    return Err(FAILED.into());
                }
                if sensitive(&normal(&final_text)) {
                    return Err(
                        "The response may contain a credential. I won't read it aloud.".into(),
                    );
                }
                self.usage = crate::usage::Sample::cloud(&r["usage"]);
                self.text = final_text;
                self.complete = true;
            }
            // Ignore provider progress events and hidden reasoning.
            _ => {}
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<(String, Option<crate::usage::Sample>)> {
        if !self.line.is_empty() || !self.data.is_empty() {
            self.feed(b"\n\n", &mut |_| {})?
        }
        if !self.complete {
            return Err(FAILED.into());
        }
        Ok((self.text.trim().to_owned(), self.usage))
    }
}
