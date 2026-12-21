//! User-selected hosted text inference. The app never reads a provider key
//! from a transcript, environment, model output or another client's profile.
mod protocol;
mod wire;
pub(crate) use wire::public_html;

use crate::{Result, tools::Cancel};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    OpenAI,
    OpenRouter,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAI => "OpenAI",
            Self::OpenRouter => "OpenRouter",
        }
    }
    pub(crate) fn host(self) -> &'static str {
        match self {
            Self::OpenAI => "api.openai.com",
            Self::OpenRouter => "openrouter.ai",
        }
    }
    fn root(self) -> &'static str {
        match self {
            Self::OpenAI => "/v1",
            Self::OpenRouter => "/api/v1",
        }
    }
}

/// A session key is deliberately neither Debug nor serializable. Multiple
/// in-flight requests can hold the same allocation until cancellation.
pub(crate) struct Secret(Vec<u8>);

pub(crate) fn wipe<T: Default + Copy>(slice: &mut [T]) {
    for item in slice {
        // SAFETY: these are exclusively owned elements, only u8/u16 buffers.
        // Volatile stores keep the compiler from dropping this final clear.
        unsafe {
            std::ptr::write_volatile(item, T::default());
        }
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0)
    }
}
impl Secret {
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Self> {
        let key = Self(bytes);
        if !(12..=512).contains(&key.0.len())
            || !key
                .0
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(b))
        {
            return Err("That key doesn't look valid. Enter the key in the private field.".into());
        }
        Ok(key)
    }
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("ASCII provider key")
    }
}

#[derive(Clone)]
pub(crate) struct Connection {
    pub provider: Provider,
    key: Arc<Secret>,
    #[cfg(test)]
    test_port: Option<u16>,
}

impl Connection {
    pub fn new(provider: Provider, key: Secret) -> Self {
        Self {
            provider,
            key: Arc::new(key),
            #[cfg(test)]
            test_port: None,
        }
    }

    pub(crate) fn contains_key(&self, text: &str) -> bool {
        text.contains(self.key.as_str())
    }

    fn stream(
        &self,
        path: &str,
        body: Option<Vec<u8>>,
        cancel: &Cancel,
        mut data: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let infer = body.is_some();
        let limit = if infer {
            2 * 1024 * 1024
        } else {
            8 * 1024 * 1024
        };
        let until = Instant::now() + Duration::from_secs(if infer { 60 } else { 20 });
        let stream = wire::request(self, path, body, cancel, until, limit)?;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("Stopped.".into());
            }
            if Instant::now() >= until {
                return Err("The provider took too long. Try again or say use local.".into());
            }
            match stream.poll()? {
                Some(wire::Event::Chunk(bytes)) => data(&bytes)?,
                Some(wire::Event::Done) => return Ok(()),
                Some(wire::Event::Failed(message)) => return Err(message.into()),
                None => {}
            }
        }
    }

    fn get(&self, path: &str, cancel: &Cancel) -> Result<serde_json::Value> {
        let mut bytes = vec![];
        self.stream(path, None, cancel, |chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })?;
        serde_json::from_slice(&bytes).map_err(|_| "Unexpected model service response.".into())
    }

    pub fn catalog(&self, cancel: &Cancel) -> Result<Vec<String>> {
        if self.provider == Provider::OpenRouter {
            // Its model index can be public. Verify the bearer separately.
            let status = self.get("/key", cancel)?;
            if !status["data"].is_object() {
                return Err("OpenRouter could not verify this key.".into());
            }
        }
        let models = self.get("/models", cancel)?;
        let entries = protocol::catalog(self.provider, &models)?;
        if entries.iter().any(|m| self.contains_key(m)) {
            return Err("Invalid provider catalog.".into());
        }
        Ok(entries)
    }
}

#[derive(Clone)]
pub(crate) struct Route {
    pub connection: Connection,
    pub model: String,
    pub grant: u64,
}
impl Route {
    pub fn label(&self) -> String {
        format!("{} · {}", self.connection.provider.name(), self.model)
    }
    pub fn answer(
        &self,
        instruction: &str,
        history: &[crate::store::Dialogue],
        question: &str,
        agent: bool,
        cancel: &Cancel,
        mut preview: impl FnMut(&str),
    ) -> Result<(String, Option<crate::usage::Sample>)> {
        let body = protocol::message(&self.model, instruction, history, question, agent)?;
        if self.connection.contains_key(std::str::from_utf8(&body)?) {
            return Err("Keep the provider key in the private field.".into());
        }
        let mut stream = protocol::Events::guarded(&self.connection.key);
        self.connection
            .stream("/responses", Some(body), cancel, |bytes| {
                stream.feed(bytes, &mut |s| {
                    if !self.connection.contains_key(s) {
                        preview(s)
                    }
                })
            })?;
        let (text, usage) = stream.finish()?;
        if self.connection.contains_key(&text) {
            return Err("The response may contain a credential.".into());
        }
        Ok((text, usage))
    }
}

#[cfg(test)]
pub(crate) mod tests;
