//! Voice changes are owned by the local profile even when a hosted chat
//! role is active. No words used in this flow are sent to a provider.
use super::*;
use crate::memory::{Choice, Setting};

impl Harness {
    pub(in crate::harness) fn voice_preference(
        &mut self,
        line: &str,
        raw: &str,
    ) -> Result<Option<Reply>> {
        let request = line.strip_prefix("please ").unwrap_or(line);
        let operation = match request {
            "show voice preferences"
            | "show my voice preferences"
            | "show my chat preferences"
            | "show my conversation preferences"
            | "show my voice profile"
            | "voice preferences" => Op::VoicePreferences,
            "what do you call me"
            | "how do you address me"
            | "how should you address me"
            | "what should you call me"
            | "whats my nickname"
            | "what is my nickname"
            | "what is my preferred name"
            | "whats my preferred name"
            | "what did i ask you to call me" => Op::VoicePreference(Setting::Address),
            "how long should your answers be"
            | "whats my answer length"
            | "what answer length do i prefer"
            | "how long are your answers" => Op::VoicePreference(Setting::Length),
            _ => {
                // In explicit-only mode an incidental statement of taste
                // does not opt the speaker back into profile capture.
                if !self.profile().record_turns && request.starts_with("i prefer ") {
                    return Ok(None);
                }
                let words = spoken_tail(raw, request);
                let Some(choice) = Choice::parse(&words) else {
                    if request.starts_with("always call me ") {
                        return Ok(Some(Reply::new(
                            Card::Memory,
                            "Use one name or two short words, for example, always call me Captain.",
                        )));
                    }
                    return Ok(None);
                };
                if let Choice::Address { name, .. } = &choice {
                    self.preferred_user_name = Some(name.clone());
                }
                Op::Remember(words)
            }
        };
        if !self.memory.connected() {
            return Ok(Some(Reply::new(
                Card::Memory,
                "That preference needs Mnemosyne. Say memory status.",
            )));
        }
        self.stop_chat()?;
        self.request_memory(operation, None, None).map(Some)
    }

    pub(super) fn present_voice_preferences(&mut self, hits: Vec<memory::Hit>) -> Reply {
        let (mut name, mut usage, mut length) = ("No nickname".to_owned(), "Off", "Normal");
        for choice in hits.iter().filter_map(|h| Choice::parse(&h.text)) {
            match choice {
                Choice::Address { name: n, always } => {
                    name = n;
                    usage = if always {
                        "Every local answer"
                    } else {
                        "First local answer"
                    };
                }
                Choice::Brief => length = "Short",
                Choice::Detailed => length = "Detailed",
                _ => {}
            }
        }
        self.memory.sources = hits.iter().map(|h| h.source()).collect();
        self.memory.select(hits);
        let mut reply = Reply::new(
            Card::Memory,
            if usage == "Off" {
                format!("No nickname. {length} local answers.")
            } else {
                format!("{name}. {usage}. {length} answers.")
            },
        );
        reply.view = View::voice_preferences(name, usage, length);
        reply
    }

    pub(super) fn describe_choice(
        &mut self,
        setting: Setting,
        hit: Option<memory::Hit>,
    ) -> Result<Reply> {
        self.memory.sources.clear();
        let Some(hit) = hit else {
            let text = match setting {
                Setting::Address => {
                    "I don't have a saved nickname. Say call me, followed by a name."
                }
                Setting::Length => {
                    "I use the usual answer length. Say keep your answers short, or give me detailed answers."
                }
            };
            return Ok(Reply::new(Card::Memory, text));
        };
        let choice = Choice::parse(&hit.text)
            .filter(|c| c.setting() == setting)
            .ok_or("Ask for your preferences again.")?;
        self.memory.sources.push(hit.source());
        self.memory.select(vec![hit]);
        Ok(Reply::new(Card::Memory, choice.describe()))
    }
}
