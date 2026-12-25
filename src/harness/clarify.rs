//! Reformed Agent's clarify_request is an awaiting-response signal.
//! Question text and choices are data. They never enter the command router.
//! Adapted from hermes-tools/src/{tools,backends}/clarify.rs (55c5449, MIT).
use super::*;
use serde_json::Value;
use std::borrow::Cow;

const MAX_CHOICES: usize = 4;
const EXPIRED: &str = "That question is no longer active. Ask the task again.";

#[derive(Debug, Clone)]
pub(super) struct Question {
    text: String,
    choices: Vec<String>,
    next: Next,
}
#[derive(Debug, Clone)]
enum Next {
    Task {
        provider: Option<String>,
        goal: String,
    },
    Directory,
    Tool(decision::Missing),
}

fn safe(text: &str) -> bool {
    let key = normal(text);
    !key.is_empty()
        && !text.chars().any(char::is_control)
        && !sensitive(text)
        && ![
            "password",
            "passcode",
            "api key",
            "api_key",
            "one time code",
            "credit card",
            "secret key",
            "token",
            "confirm ",
            "authorization",
            "approve ",
        ]
        .iter()
        .any(|s| key.contains(s))
}
impl Question {
    pub(super) fn for_task(job: &Job, question: &str, choices: Vec<Value>) -> Result<Self> {
        if job.skill.is_some()
            || job.memory_source.is_some()
            || !job.result_inputs.is_empty()
            || job.answers.len() >= 3
        {
            return Err("This task needs a new request with the missing detail.".into());
        }
        let text = question.trim();
        if !safe(text)
            || text.chars().count() > 125
            || job.answers.iter().any(|(q, _)| normal(q) == normal(text))
        {
            return Err("The agent needs a different question. I stopped this task.".into());
        }
        // Keep Reformed's order and primitive normalization. Refuse to
        // silently trim, merge or renumber choices supplied by the model.
        let normalized: Vec<String> = choices
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(Cow::Borrowed(s.as_str())),
                Value::Number(n) => Some(Cow::Owned(n.to_string())),
                Value::Bool(b) => Some(Cow::Owned(b.to_string())),
                _ => None,
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(MAX_CHOICES)
            .collect();
        if normalized.len() != choices.len()
            || normalized.iter().enumerate().any(|(i, s)| {
                s.chars().count() > 42
                    || !safe(s)
                    || normalized[..i].iter().any(|v| normal(v) == normal(s))
            })
        {
            return Err("The agent needs up to four distinct, short choices.".into());
        }
        Ok(Self {
            text: text.to_owned(),
            choices: normalized,
            next: Next::Task {
                provider: job.provider.clone(),
                goal: clip(&job.goal, 100),
            },
        })
    }
    pub(super) fn tool(text: &str, choices: Vec<String>, next: decision::Missing) -> Self {
        Self {
            text: text.to_owned(),
            choices,
            next: Next::Tool(next),
        }
    }
    pub(super) fn directory() -> Self {
        Self {
            text: "What should I call the new folder?".into(),
            choices: vec![],
            next: Next::Directory,
        }
    }
    pub(super) fn reply(&self, owner: Option<(u64, u64)>) -> Reply {
        let label = match &self.next {
            Next::Task {
                provider: Some(p), ..
            } => format!("Task {} on {p}", owner.map_or(0, |x| x.0)),
            Next::Task { .. } => format!("Task {}", owner.map_or(0, |x| x.0)),
            Next::Directory => "New folder".to_owned(),
            Next::Tool(action) => action.label().into(),
        };
        let hint = if matches!(
            self.next,
            Next::Task {
                provider: Some(_),
                ..
            }
        ) {
            if self.choices.is_empty() {
                "Say “Answer with” to share a reply, or “Cancel”"
            } else {
                "Choose one, or say “Answer with” to share your reply"
            }
        } else if self.choices.is_empty() {
            "Answer naturally or cancel"
        } else {
            "Choose by name or number, or cancel"
        };
        let goal = if let Next::Task { goal, .. } = &self.next {
            Some(goal.clone())
        } else {
            None
        };
        let mut text = match &goal {
            Some(goal) => format!("{label} · {goal}\n{}", self.text),
            None => format!("{label}. {}", self.text),
        };
        for (i, c) in self.choices.iter().enumerate() {
            text.push_str(&format!(" {}. {c}.", i + 1))
        }
        let mut spoken = self.text.clone();
        for (i, c) in self.choices.iter().enumerate() {
            spoken.push_str(if i == 0 {
                " "
            } else if i + 1 == self.choices.len() {
                ", or "
            } else {
                ", "
            });
            spoken.push_str(c);
        }
        if !self.choices.is_empty() {
            spoken.push('?');
        }
        if matches!(
            self.next,
            Next::Task {
                provider: Some(_),
                ..
            }
        ) {
            spoken = format!("{label}. {spoken} {hint}.");
        }
        text.push(' ');
        text.push_str(hint);
        let mut r = Reply::new(Card::Task, text);
        r.spoken = spoken;
        r.view = View::Question {
            label,
            goal,
            text: self.text.clone(),
            choices: self.choices.clone(),
            hint,
        };
        r
    }
    fn answer(&self, line: &str, raw: &str) -> Result<Option<String>> {
        if !self.choices.is_empty() {
            let name = commands::polite(line);
            if let Some(choice) = self.choices.iter().find(|s| normal(s) == name) {
                return Ok(Some(choice.clone()));
            }
            let item = name.strip_prefix("the ").unwrap_or(name);
            let n = match item.strip_suffix(" one").unwrap_or(item) {
                "first" => Some(1),
                "second" => Some(2),
                "third" => Some(3),
                "fourth" => Some(4),
                _ => number(item),
            };
            if let Some(n) = n
                && let Some(choice) = n
                    .checked_sub(1)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| self.choices.get(i))
            {
                return Ok(Some(choice.clone()));
            }
        }
        if let Some(n) = suffix(
            line,
            &[
                "option ",
                "choose option ",
                "choice ",
                "pick number ",
                "choose number ",
            ],
        ) {
            let index = number(n)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| n.checked_sub(1));
            return index
                .and_then(|i| self.choices.get(i))
                .cloned()
                .map(Some)
                .ok_or(
                    "Choose a number on this question or say answer with your response.".into(),
                );
        }
        let prefixes: &[&str] = match self.next {
            Next::Tool(_) => &[],
            Next::Directory => &[
                "call it ",
                "name it ",
                "name the folder ",
                "call the folder ",
                "answer with ",
                "the name is ",
            ],
            Next::Task { .. } => &[
                "answer with ",
                "my answer is ",
                "tell the agent ",
                "reply with ",
            ],
        };
        let value = if let Some(words) = suffix(line, prefixes) {
            recall::spoken_tail(raw, words)
        } else if matches!(
            self.next,
            Next::Task {
                provider: Some(_),
                ..
            }
        ) || !self.choices.is_empty()
        {
            // A cloud follow-up accepts only explicit input or a choice that
            // was already displayed. Don't send an incidental interruption.
            return Ok(None);
        } else {
            recall::spoken_tail(raw, line)
                .trim_end_matches(['.', '!', '?'])
                .trim()
                .to_owned()
        };
        if !safe(&value) || value.len() > 480 {
            return Err("Use a short answer without credentials.".into());
        }
        Ok(Some(value))
    }
}

impl Harness {
    pub(super) fn answer_question(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let Some(Pending {
            action: Action::Clarify(q),
            owner,
            expires,
            ..
        }) = &self.pending
        else {
            return Ok(None);
        };
        if *expires <= Instant::now() {
            self.close_review(Status::Paused, EXPIRED)?;
            return Err(EXPIRED.into());
        }
        if matches!(
            line,
            "repeat the question" | "show choices" | "list choices" | "what are my options"
        ) {
            return Ok(Some(q.reply(*owner)));
        }
        if matches!(
            commands::polite(line),
            "cancel"
                | "deny"
                | "no"
                | "never mind"
                | "nevermind"
                | "be quiet"
                | "hide that"
                | "dismiss"
                | "close that"
                | "hide it"
                | "close settings"
                | "clear highlights"
                | "hide numbers"
                | "clear the screen labels"
        ) || line == "stop"
            || line.starts_with("stop ")
        {
            return Ok(None);
        }
        if line.starts_with("confirm ") || matches!(line, "confirm" | "approve" | "yes") {
            return Ok(Some(q.reply(*owner)));
        }
        if sensitive(raw) || self.providers.contains_key(raw) {
            return Ok(Some(Reply::new(
                Card::Credential,
                "Keep credentials out of voice replies.",
            )));
        }
        let Some(value) = q.answer(line, raw)? else {
            return Ok(None);
        };
        let owner = *owner;
        let question = q.clone();
        self.projects.check()?;
        match question.next {
            Next::Tool(action) => {
                if owner.is_some() {
                    return Err(EXPIRED.into());
                }
                self.pending = None;
                self.complete_tool(action, &value).map(Some)
            }
            Next::Directory => {
                let proposal = self.prepare_directory(&value)?;
                let msg = format!("Create the folder “{proposal}”?");
                let reply = self.review_for(Action::Directory(proposal), msg, owner);
                Ok(Some(reply))
            }
            Next::Task { .. } => {
                let (id, run) = owner.ok_or(EXPIRED)?;
                let mut job = self
                    .profile()
                    .jobs
                    .iter()
                    .find(|j| {
                        j.id == id
                            && j.run == run
                            && j.role == Role::Agent
                            && j.status == Status::Review
                    })
                    .cloned()
                    .ok_or(EXPIRED)?;
                job.answers.push((question.text, value));
                self.pending = None;
                if let Err(e) = self.start(job, None, String::new()) {
                    self.end_chain((id, run), Status::Paused, e.to_string());
                    self.store.save()?;
                    return Err(e);
                }
                Ok(Some(Reply::new(
                    Card::Task,
                    format!("Continuing task {id}."),
                )))
            }
        }
    }
}

pub(super) fn folder_name(raw: &str) -> Option<String> {
    if decision::ai_dispatch::split_compound_clauses(raw).is_some() {
        return None;
    }
    let folded = normal(raw);
    let line = commands::polite(&folded);
    let s = suffix(line, &["make ", "create ", "add "])?;
    let s = s.strip_prefix("me ").unwrap_or(s);
    let s = s.strip_prefix("a ").unwrap_or(s);
    let s = s.strip_prefix("new ").unwrap_or(s);
    let s = s
        .strip_prefix("folder")
        .or_else(|| s.strip_prefix("directory"))?;
    if matches!(
        s,
        "" | " for me" | " here" | " in this project" | " in the workspace"
    ) {
        return Some(String::new());
    }
    let words = suffix(s, &[" named ", " called ", " with the name "])?;
    Some(recall::spoken_tail(raw, words))
}

impl Harness {
    // A single new directory beneath the verified workspace. create_dir()
    // fails on an existing entry instead of accepting an unrelated folder.
    pub(super) fn prepare_directory(&self, name: &str) -> Result<String> {
        self.projects.check()?;
        let name = name.trim().trim_end_matches(['.', '?', '!']);
        let upper = name.to_ascii_uppercase();
        if name.is_empty()
            || name.len() > 100
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || " -_".contains(c))
            || matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ["COM", "LPT"].iter().any(|p| {
                upper
                    .strip_prefix(p)
                    .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
            })
            || name.contains(" and then ")
            || name.to_ascii_lowercase().split_once(" and ").is_some_and(|(_, right)| {
                decision::ai_dispatch::looks_actionable(right)
            })
            || !safe(name)
        {
            return Err(
                "Use one short folder name with letters, digits, spaces, hyphens or underscores."
                    .into(),
            );
        }
        tools::check_component(name.as_ref())?;
        if self.workspace.join(name).try_exists()? {
            return Err(
                "That name already exists in this project. Choose a different name.".into(),
            );
        }
        Ok(name.to_owned())
    }

    pub(super) fn make_directory(&self, name: &str) -> Result<Reply> {
        let name = self.prepare_directory(name)?;
        std::fs::create_dir(self.workspace.join(&name))?;
        self.projects.check()?;
        let path = tools::resolve(&self.workspace, Path::new(&name))?;
        if !path.is_dir() {
            return Err("I couldn't verify the created folder.".into());
        }
        Ok(Reply::new(
            Card::Project,
            format!("Created the folder “{name}”."),
        ))
    }

    pub(super) fn folder_command(&mut self, raw: &str) -> Result<Option<Reply>> {
        let Some(name) = folder_name(raw) else {
            return Ok(None);
        };
        self.projects.check()?;
        if name.is_empty() {
            return Ok(Some(
                self.review(Action::Clarify(Question::directory()), String::new()),
            ));
        }
        let name = self.prepare_directory(&name)?;
        let msg = format!("Create the folder “{name}”?");
        Ok(Some(self.review(Action::Directory(name), msg)))
    }
}
