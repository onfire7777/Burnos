//! Local model selection has no authority to launch a server or fetch a file.
use super::*;
use crate::models::{Candidate, Library, Selection};
use std::sync::mpsc::TryRecvError;

const PAGE: usize = 4;
const VALID_FOR: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UseFor {
    Chat,
    Agents,
    Both,
}

impl UseFor {
    fn label(self) -> &'static str {
        match self {
            Self::Chat => "conversation",
            Self::Agents => "agents",
            Self::Both => "conversation and agents",
        }
    }
}

enum Pending {
    Scan(Receiver<Vec<Candidate>>),
    Probe {
        cancel: Cancel,
        target: UseFor,
        number: usize,
        result: Receiver<Result<Selection>>,
    },
}

pub(super) struct Picker {
    library: Library,
    pending: Option<Pending>,
    choices: Vec<Candidate>,
    shown: Option<Instant>,
    offset: usize,
}

impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel()
    }
}
impl Picker {
    pub fn new(library: Library) -> Self {
        Self {
            library,
            pending: None,
            choices: Vec::new(),
            shown: None,
            offset: 0,
        }
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn cancel(&mut self) {
        if let Some(Pending::Probe { cancel, .. }) = self.pending.take() {
            cancel.store(true, Ordering::Release);
        }
    }
    fn require_list(&self) -> Result<()> {
        if self.shown.is_none_or(|at| at.elapsed() > VALID_FOR) {
            return Err("Say show models to check the current list first.".into());
        }
        Ok(())
    }

    fn page(&mut self, profile: &Profile) -> Reply {
        let start = self.offset;
        let end = (self.offset + PAGE).min(self.choices.len());
        let n = self.choices.len();
        let mut rows = Vec::new();
        let mut items = Vec::new();
        let mut spoken = Vec::new();
        for (i, item) in self.choices[start..end].iter().enumerate() {
            let label = clip(&item.model.label(), 22);
            let size = match item.bytes {
                0 => "missing".to_owned(),
                b if b < 1_000_000_000 => format!("{} MB", b.div_ceil(1_000_000)),
                b => format!("{:.1} GB", b as f64 / 1e9),
            };
            let index = i + start + 1;
            rows.push(format!("{index}. {label}  ·  {size}"));
            items.push(ModelRow::new(index, &item.model, size.clone(), profile));
            let kind = match &item.model {
                Selection::BuiltIn => "built in".to_owned(),
                Selection::File { .. } => format!("local file, {size}"),
                Selection::Installed { tag, .. }
                    if matches!(tag.as_str(), "0.6b" | "1.7b" | "4b" | "8b" | "14b" | "32b") =>
                {
                    format!("Qwen three {}", tag.to_ascii_uppercase())
                }
                _ => format!("installed, {size}"),
            };
            spoken.push(format!("{index}, {kind}."));
        }
        let speech = if n == 1 {
            rows.push("Add trusted Qwen3 GGUF files in your BurnOS models folder.".into());
            "I see just the built-in model. You can add a local Qwen three file.".to_owned()
        } else {
            let sample = if start == 0 { 2 } else { start + 1 };
            rows.push(format!("Say “Use agent model {sample}”."));
            format!(
                "{} Say use chat model or use agent model, then the number.",
                spoken.join(" ")
            )
        };
        if end < n {
            rows.push("Say “Next models” to see more.".into())
        } else if start != 0 {
            rows.push("Say “Previous models” to go back.".into())
        }
        self.shown = Some(Instant::now());
        Reply {
            delivery: Default::default(),
            view: View::Models { items, total: n },
            card: Card::Models,
            text: rows.join("\n"),
            spoken: speech,
        }
    }
}

fn list_request(line: &str) -> bool {
    matches!(
        line,
        "show models"
            | "list models"
            | "show local models"
            | "list local models"
            | "show my models"
            | "change model"
            | "change the model"
            | "switch model"
            | "switch the model"
            | "switch models"
            | "switch agent model"
            | "switch the agent model"
            | "switch chat model"
            | "switch the chat model"
            | "change models"
            | "which models are available"
            | "what models are available"
    )
}

pub(super) fn picker_request(line: &str) -> bool {
    list_request(line) || parse_choice(line).is_some_and(|(_, word)| number(word).is_some())
}

fn parse_choice(line: &str) -> Option<(UseFor, &str)> {
    let cmd = line
        .strip_prefix("use ")
        .or_else(|| line.strip_prefix("switch to "))
        .or_else(|| line.strip_prefix("set "))?;
    let cmd = cmd.strip_prefix("the ").unwrap_or(cmd);
    for (prefix, role) in [
        ("chat model ", UseFor::Chat),
        ("conversation model ", UseFor::Chat),
        ("agent model ", UseFor::Agents),
        ("work model ", UseFor::Agents),
        ("model ", UseFor::Both),
    ] {
        if let Some(tail) = cmd.strip_prefix(prefix) {
            let tail = tail
                .strip_prefix("number ")
                .or_else(|| tail.strip_prefix("to "))
                .unwrap_or(tail);
            if role == UseFor::Both {
                for (suffix, target) in [
                    (" for chat", UseFor::Chat),
                    (" for conversation", UseFor::Chat),
                    (" for agents", UseFor::Agents),
                    (" for work", UseFor::Agents),
                    (" for both", UseFor::Both),
                ] {
                    if let Some(index) = tail.strip_suffix(suffix) {
                        return Some((target, index));
                    }
                }
            }
            return Some((role, tail));
        }
    }
    None
}

impl Harness {
    pub(super) fn model_status(&self) -> Reply {
        if self.providers.active() {
            return self.provider_status();
        }
        let chat = &self.profile().chat_model;
        let agents = &self.profile().agent_model;
        let custom_chat = self.custom_local_model_label(true);
        let custom_agents = self.custom_local_model_label(false);
        let describe = |model: &Selection, custom: Option<&str>| {
            if let Some(label) = custom {
                return label.to_owned();
            }
            match model {
                Selection::BuiltIn => "the built-in model".to_string(),
                Selection::File { .. } => "your local model file".to_string(),
                Selection::Installed { tag, .. }
                    if matches!(tag.as_str(), "0.6b" | "1.7b" | "4b" | "8b" | "14b" | "32b") =>
                {
                    format!("Qwen three {}", tag.to_ascii_uppercase())
                }
                _ => "an installed local model".to_string(),
            }
        };
        let chat_label = custom_chat.clone().unwrap_or_else(|| chat.label());
        let agents_label = custom_agents.clone().unwrap_or_else(|| agents.label());
        Reply {
            delivery: Default::default(),
            view: View::Facts {
                rows: vec![
                    ("Chat", chat_label.clone()),
                    ("Agents", agents_label.clone()),
                ],
                hint: "Say “Show models” to choose.",
            },
            card: Card::Models,
            text: format!(
                "Chat  ·  {}\nAgents  ·  {}\nSay “Show models” to choose.",
                clip(&chat_label, 45),
                clip(&agents_label, 45)
            ),
            spoken: if chat_label == agents_label {
                format!(
                    "I use {} for chat and agents.",
                    describe(chat, custom_chat.as_deref())
                )
            } else {
                format!(
                    "For chat, I use {}. For agents, I use {}.",
                    describe(chat, custom_chat.as_deref()),
                    describe(agents, custom_agents.as_deref())
                )
            },
        }
    }

    fn commit_choice(&mut self, target: UseFor, number: usize, choice: Selection) -> Result<Reply> {
        let old = (
            self.profile().chat_model.clone(),
            self.profile().agent_model.clone(),
        );
        if target != UseFor::Agents && old.0 != choice {
            self.stop_chat()?;
            self.session.clear();
        }
        let unchanged = (target == UseFor::Agents || old.0 == choice)
            && (target == UseFor::Chat || old.1 == choice)
            && !self.providers.active();
        let p = self.data();
        if target != UseFor::Agents {
            p.chat_model = choice.clone()
        }
        if target != UseFor::Chat {
            p.agent_model = choice.clone()
        }
        if let Err(err) = self.store.save() {
            (self.data().chat_model, self.data().agent_model) = old;
            return Err(err);
        }
        self.deactivate_roles(target != UseFor::Agents, target != UseFor::Chat)?;
        let mut status = self.model_status();
        let name = if choice == Selection::BuiltIn {
            "the built-in model".to_string()
        } else {
            format!("model {number}")
        };
        let state = if unchanged {
            "Already selected"
        } else {
            "Selected"
        };
        let notice = format!(
            "{state} · {number}. {} for {}",
            choice.label(),
            target.label()
        );
        if let View::Facts { rows, .. } = &mut status.view {
            rows.insert(
                0,
                (
                    state,
                    format!("{}. {} · {}", number, choice.label(), target.label()),
                ),
            );
        }
        status.text = format!("{notice}\n{}", status.text);
        status.spoken = if unchanged {
            format!(
                "Model {number} is already selected for {}. That's {name}.",
                target.label()
            )
        } else {
            format!("I'll use {name} for {}.", target.label())
        };
        Ok(status)
    }

    pub(super) fn poll_models(&mut self) -> Result<Option<Reply>> {
        if self.pending.is_some() || self.muted || self.input_off || self.dictating {
            self.picker.cancel();
            return Ok(None);
        }
        let Some(pending) = self.picker.pending.as_ref() else {
            return Ok(None);
        };
        let reply = match pending {
            Pending::Scan(ticket) => match ticket.try_recv() {
                Err(TryRecvError::Empty) => return Ok(None),
                result => {
                    self.picker.pending = None;
                    self.picker.choices = result.map_err(|_| "Local model scan failed.")?;
                    self.picker.offset = 0;
                    self.picker.page(&self.store.data)
                }
            },
            Pending::Probe {
                target,
                number,
                result,
                ..
            } => match result.try_recv() {
                Err(TryRecvError::Empty) => return Ok(None),
                result => {
                    let (target, number) = (*target, *number);
                    self.picker.pending = None;
                    let choice = result
                        .map_err(|_| "Model check stopped. Your choices haven't changed.")??;
                    self.commit_choice(target, number, choice)?
                }
            },
        };
        Ok(Some(reply))
    }

    pub(super) fn model_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        match line {
            request if list_request(request) => {
                self.picker.shown = None;
                let library = self.picker.library.clone();
                let (tx, rx) = mpsc::channel();
                std::thread::Builder::new()
                    .name("local model list".into())
                    .spawn(move || {
                        let _ = tx.send(library.list());
                    })?;
                self.picker.pending = Some(Pending::Scan(rx));
                return Ok(Some(Reply::silent(Card::Models, "Checking local models…")));
            }
            "model status"
            | "show model settings"
            | "model settings"
            | "what model are you"
            | "what model are you using"
            | "which model are you using"
            | "what models are you using"
            | "what model am i using" => return Ok(Some(self.model_status())),
            "next models" | "show more models" | "previous models" => {
                self.picker.require_list()?;
                let start = self.picker.offset;
                self.picker.offset = if line == "previous models" {
                    start.saturating_sub(PAGE)
                } else if start + PAGE < self.picker.choices.len() {
                    start + PAGE
                } else {
                    start
                };
                return Ok(Some(self.picker.page(&self.store.data)));
            }
            "restore default models"
            | "reset models"
            | "use built in model"
            | "use the built in model"
            | "use built-in model"
            | "use the built-in model"
            | "use default model"
            | "use the default model" => {
                self.reset_custom_local_models_to_builtin();
                return self
                    .commit_choice(UseFor::Both, 1, Selection::BuiltIn)
                    .map(Some);
            }
            _ => {}
        }
        // Keep malformed picker replies local. Never dispatch a model
        // selection to an agent, or guess a file from garbled speech.
        if self.picker.require_list().is_ok()
            && ["use agent ", "use chat ", "set agent ", "switch to agent "]
                .iter()
                .any(|p| line.starts_with(p))
            && crate::speech::script_mismatch(line)
        {
            let mut choices = self.picker.page(&self.store.data);
            choices.spoken = "I didn't catch the model number. Say use agent model, or use chat model, then the number.".into();
            return Ok(Some(choices));
        }
        let Some((target, word)) = parse_choice(line) else {
            return Ok(None);
        };
        let is_numeric_choice = number(if word == "too" { "two" } else { word })
            .and_then(|i| usize::try_from(i).ok())
            .is_some_and(|i| i > 0);
        if !is_numeric_choice && self.picker.require_list().is_err() {
            return Ok(None);
        }
        self.picker.require_list()?;
        // Parakeet can hear the same Kokoro prompt as “2” or “too”.
        // Restrict the alias to the active, numbered model list.
        let n = number(if word == "too" { "two" } else { word })
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i > 0)
            .ok_or("Say a model number from the list.")?;
        let candidate = self
            .picker
            .choices
            .get(n - 1)
            .filter(|_| n > self.picker.offset && n <= self.picker.offset + PAGE)
            .ok_or("Choose a number on the current page. Say show models to start again.")?
            .clone();
        if candidate.model == Selection::BuiltIn {
            return self.commit_choice(target, n, candidate.model).map(Some);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let result = self.model.probe(candidate, cancel.clone())?;
        self.picker.pending = Some(Pending::Probe {
            target,
            number: n,
            cancel,
            result,
        });
        Ok(Some(Reply::silent(
            Card::Models,
            format!(
                "Checking model {n} for {}…\nSay “Cancel” to keep your current choice.",
                target.label()
            ),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Desktop, Detached},
        store::fixture,
    };
    use std::fs;
    fn open(dir: &Path) -> Harness {
        let mut h =
            Harness::open(dir, dir.join("absent"), None, Desktop::new(Detached, true)).unwrap();
        // Never discover, read or depend on a developer's own models.
        h.picker.library.managed_only();
        h
    }

    fn say(h: &mut Harness, text: &str) -> Reply {
        let mut r = h.hear(text);
        let start = Instant::now();
        while h.busy() {
            if let Some(result) = h.poll() {
                r = result;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "Timed out: {text}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        r
    }

    #[test]
    fn model_followups_stay_in_the_picker_and_acknowledge_an_unchanged_choice() -> Result<()> {
        let dir = fixture();
        let mut h = open(&dir);
        assert_eq!(say(&mut h, "Switch the model").card, Card::Models);
        let r = h.hear("Use agent модель ту.");
        assert_eq!(r.card, Card::Models, "{r:?}");
        assert!(h.profile().jobs.is_empty());
        assert!(h.profile().agent_model == Selection::BuiltIn);
        let r = h.hear("Use agent model one.");
        assert_eq!(r.card, Card::Models, "{r:?}");
        assert!(
            r.text.contains("1") && r.text.contains("Built-in") && r.spoken.contains("already"),
            "{r:?}"
        );
        assert!(matches!(r.view, View::Facts { .. }));
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn numbered_choices_are_fresh_bounded_and_can_be_interrupted() -> Result<()> {
        let dir = fixture();
        let mut h = open(&dir);
        assert_eq!(h.hear("use model 1").card, Card::Error);
        for i in 0..6 {
            fs::write(
                dir.join(format!("models/choice-{i}.gguf")),
                b"GGUF\x02\0\0\0a completely invalid file",
            )?;
        }
        let page = say(&mut h, "show models");
        assert_eq!(page.card, Card::Models);
        assert!(page.text.contains("4. choice-2"));
        assert!(!page.spoken.contains("choice-2"));
        assert_eq!(h.hear("use agent model five").card, Card::Error);
        assert!(h.hear("next models").text.contains("5. choice-3"));
        assert_eq!(
            h.hear("use model 999999999999999999999999").card,
            Card::Error
        );
        assert_eq!(say(&mut h, "use model five").card, Card::Error);
        assert_eq!(h.profile().chat_model, Selection::BuiltIn);
        assert!(h.hear("previous models").text.contains("1. Built-in"));
        for line in ["cancel", "stop", "model status", "mute"] {
            h.hear("use model three for agents");
            assert!(h.picker.busy());
            h.hear(line);
            assert!(!h.picker.busy());
            assert_eq!(h.profile().agent_model, Selection::BuiltIn);
        }
        h.hear("unmute");
        h.picker.shown = Some(Instant::now() - VALID_FOR);
        assert_eq!(h.hear("use model two").card, Card::Error);
        h.hear("show models");
        h.close_input(false)?;
        assert!(!h.picker.busy());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_stale_probe_cannot_save_a_model_or_replace_an_approval() -> Result<()> {
        let dir = fixture();
        let mut h = open(&dir);
        let selection = Selection::File {
            name: "agent.gguf".into(),
            sha256: "a".repeat(64),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, result) = mpsc::channel();
        h.picker.pending = Some(Pending::Probe {
            target: UseFor::Chat,
            number: 2,
            cancel: cancel.clone(),
            result,
        });
        tx.send(Ok(selection))?;
        h.review(Action::Clear, "Clear history?".into());
        assert!(h.poll().is_none());
        assert!(cancel.load(Ordering::Acquire));
        assert!(h.pending.is_some());
        assert_eq!(h.profile().chat_model, Selection::BuiltIn);
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires BURNOS_QWEN"]
    fn real_file_probe_role_routing_restart_and_recovery() -> Result<()> {
        let dir = fixture();
        let mut h = open(&dir);
        let weight = dir.join("models/local.gguf");
        fs::copy(std::env::var("BURNOS_QWEN")?, &weight)?;
        assert!(say(&mut h, "list local models").text.contains("2. local"));
        let status = say(&mut h, "Use chat model too.");
        assert_eq!(status.card, Card::Models, "{status:?}");
        assert_eq!(h.profile().agent_model, Selection::BuiltIn);
        let model = h.profile().chat_model.clone();
        assert!(matches!(&model,Selection::File{sha256,..} if sha256.len()==64));
        // This fixture deliberately has no built-in model. If dispatch
        // ignores the role setting, either the agent or chat assertion fails.
        let r = say(&mut h, "What is the capital of France?");
        assert_eq!(r.card, Card::Caption, "{r:?}");
        assert!(!r.spoken.is_empty());
        assert!(
            say(&mut h, "start an agent to explain compiler warnings")
                .text
                .contains("missing")
        );
        drop(h);
        let mut h = open(&dir);
        assert_eq!(h.profile().chat_model, model);
        assert!(h.hear("model status").text.contains("Chat  ·  local"));
        assert_eq!(
            say(&mut h, "What is the capital of Japan?").card,
            Card::Caption
        );
        assert!(say(&mut h, "show models").text.contains("2. local"));
        assert!(
            say(&mut h, "use model two for agents")
                .spoken
                .contains("for agents")
        );
        assert_eq!(h.profile().agent_model, model);
        assert_eq!(h.profile().active_chat().len(), 2);
        assert_eq!(h.hear("use the built-in model").card, Card::Models);
        assert_eq!(h.profile().chat_model, Selection::BuiltIn);
        assert_eq!(h.profile().agent_model, Selection::BuiltIn);
        assert_eq!(h.profile().active_chat().len(), 2);
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
