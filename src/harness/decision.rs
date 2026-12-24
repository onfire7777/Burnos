//! Turn one prediction into a typed operation. Only the original speaker
//! supplies arguments. Never feed generated speech back to hear().
use super::*;
use crate::intent::{Intent as I, Prediction};
mod assignment;
pub(super) use assignment::{Team, literal_read};
mod desktop;
mod project;
mod requests;
#[derive(Clone, Debug)]
pub(super) enum Missing {
    Program {
        intent: I,
        request: String,
        cwd: PathBuf,
        terminal: Option<u64>,
    },
    Executable {
        mode: tools::TerminalMode,
        cwd: PathBuf,
        terminal: Option<u64>,
    },
    Application,
}
impl Missing {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Program { .. } => "Project tools",
            Self::Application => "Application",
            Self::Executable { .. } => "Terminal program",
        }
    }
}

pub(super) const INTRO: &str = "I can work with your files, use apps and websites, or ask other agents to help. Tell me what you want to get done. You can interrupt me at any time.";

// Keep explanations, negations and hypothetical speech out of tool dispatch.
fn discussion(line: &str) -> bool {
    line.contains(['"', '“', '”', '\u{60}'])
        || line.split_whitespace().any(|w| {
            matches!(
                w,
                "dont" | "not" | "never" | "shouldnt" | "wouldnt" | "avoid" | "pretend" | "imagine"
            )
        })
        || [
            "how do i ",
            "how can i ",
            "how would i ",
            "what if ",
            "when i told you ",
            "what would you do if ",
            "what do i do ",
            "why would ",
            "if i ",
            "if you ",
            "should i ",
            "why did ",
            "what happens ",
            "tell me how ",
            "explain how ",
        ]
        .iter()
        .any(|p| line.starts_with(p))
}

impl Harness {
    pub(super) fn ask_tool(&mut self, text: &str, choices: Vec<String>, action: Missing) -> Reply {
        self.review(
            Action::Clarify(clarify::Question::tool(text, choices, action)),
            String::new(),
        )
    }
    pub(super) fn complete_tool(&mut self, action: Missing, value: &str) -> Result<Reply> {
        match action {
            Missing::Executable {
                mode,
                cwd,
                terminal,
            } => {
                if cwd != self.cwd() || terminal != self.profile().current {
                    return Err("The active terminal changed. Please ask again.".into());
                }
                self.review_installed_program(value, mode)
            }
            Missing::Application => {
                let name = normal(value);
                applications::valid_name(&name)?;
                let review = format!("Open {name}?");
                Ok(self.review(Action::FocusApp(name, None), review))
            }
            Missing::Program {
                intent,
                request,
                cwd,
                terminal,
            } => {
                if cwd != self.cwd() || terminal != self.profile().current {
                    return Err("The active terminal changed. Please ask again.".into());
                }
                self.program_choice(intent, &request, value)
            }
        }
    }
    pub(super) fn decide(
        &mut self,
        p: &Prediction,
        line: &str,
        raw: &str,
    ) -> Result<Option<Reply>> {
        if discussion(line) {
            if line.starts_with("dont ")
                || line.starts_with("do not ")
                || line.starts_with("never ")
            {
                return Ok(Some(Reply::new(
                    Card::Caption,
                    "Understood. I haven't taken any action.",
                )));
            }
            return Ok(None);
        }
        // This check stays after an explicit refusal and before every
        // inferred operation, including the terminal expert. Addressed
        // controls and exact session commands remain available.
        if p.conversational() {
            return Ok(None);
        }
        // Preserve the ordinary model's decision unless the interactive
        // expert has grounded evidence in this request or an open prompt.
        let plain = commands::polite(line);
        if let Some(terminal) = p.console.as_deref()
            && terminal.score >= 0.32
            && terminal.margin >= 0.075
            && let Some(result) = self.console_goal(terminal, plain, raw)?
        {
            return Ok(Some(result));
        }
        // Raw model scores and top-two separation, not probabilities.
        if p.score < 0.32 || p.margin < 0.075 {
            return Ok(None);
        }
        let target = p.target.as_deref();
        // Explicit addresses must resolve in the named UI, even when a
        // word (like “Find”) resembles a file-search request.
        let command = crate::desktop::Command::parse(plain, raw);
        if matches!(&command, Some(c) if !matches!(c, crate::desktop::Command::Click(_) | crate::desktop::Command::Type(_)))
        {
            return self.control_command(line, raw);
        }
        if matches!(p.intent, I::Find | I::Launch | I::Click | I::Read)
            && let Some(r) = self.reader_command(plain, raw)?
        {
            return Ok(Some(r));
        }
        let result = match p.intent {
            I::Talk | I::Discuss | I::Work | I::Delegate | I::Pair => return Ok(None),
            I::Launch
            | I::Apps
            | I::Observe
            | I::Controls
            | I::ReadSelection
            | I::ScrollDown
            | I::ScrollUp
            | I::Click
            | I::Fill
            | I::Grid
            | I::Visit
            | I::SearchWeb
            | I::Page
            | I::PageControls => return self.computer_goal(p, plain, raw),
            I::RunConsole
            | I::RunProgram
            | I::ConsoleKey
            | I::ConsoleType
            | I::ConsoleSend
            | I::ConsoleAsk
            | I::ConsoleClose => return Ok(None),
            I::Version
            | I::Test
            | I::Build
            | I::Check
            | I::Changes
            | I::Branch
            | I::Commits
            | I::GitStatus
            | I::Files
            | I::Count
            | I::Find
            | I::Read
            | I::Terminal
            | I::Output
            | I::Watch => return self.project_goal(p.intent, p.target.as_deref(), plain),
            I::Tasks | I::Explain | I::Result | I::Usage => {
                let id = target.and_then(number);
                if p.intent == I::Usage
                    && id.is_none()
                    && !line.contains("task")
                    && !line.contains("agent")
                {
                    return Ok(Some(self.chat_usage()));
                }
                if p.intent == I::Tasks && id.is_none() {
                    return self.open_tasks(false, false, None).map(Some);
                }
                if id.is_none() && line.split_whitespace().any(|w| number(w).is_some()) {
                    return Ok(None);
                }
                let task = self.select(id, false)?;
                if task.role == Role::Talk {
                    return Ok(None);
                }
                let id = task.id;
                match p.intent {
                    I::Explain => self.explain_results(&[id], raw)?,
                    I::Usage => self.task_usage(task),
                    I::Tasks => self.task_action(id, "show")?,
                    _ => self.task_action(id, "read")?,
                }
            }
            I::Plan | I::Todo => {
                if p.intent == I::Plan {
                    self.plan_page(None, 0)?
                } else {
                    use crate::store::plan::{Priority, Todo};
                    let Some(title) = target else {
                        return Ok(None);
                    };
                    let (action, review) = self.propose_todo(Todo::Create {
                        title: title.into(),
                        description: None,
                        priority: Priority::Medium,
                    })?;
                    self.review(action, review)
                }
            }
            I::Save | I::Recall => {
                if !self.memory.connected() {
                    return Ok(Some(Reply::new(Card::Memory, recall::OFFLINE)));
                }
                use crate::memory::Operation;
                if p.intent == I::Save {
                    let Some(fact) = target.filter(|s| personal::declarative(s)) else {
                        return Ok(None);
                    };
                    self.review(
                        Action::VoiceMemory(fact.to_owned()),
                        format!("Remember “{fact}” in Mnemosyne?"),
                    )
                } else {
                    let op = target.map_or(Operation::Recent, |q| {
                        Operation::Recall(q.trim_start_matches("about ").into())
                    });
                    self.speech_memory(op)?
                }
            }
            I::Notes => return Ok(None),
            I::Skills => return self.records("list skills", raw),
            I::Models => self.model_status(),
            I::Settings | I::Voice | I::Faster | I::Slower | I::Louder | I::Quieter => {
                if line.contains("model")
                    || line.contains("memory")
                    || line.contains("provider")
                    || line.contains("microphone")
                    || line.contains("accessibility")
                    || line.contains("system settings")
                    || line.contains("system preferences")
                    || line.contains("settings app")
                {
                    return Ok(None);
                }
                return self.settings(match p.intent {
                    I::Faster => "speak faster",
                    I::Slower => "speak slower",
                    I::Louder => "louder",
                    I::Quieter => "quieter",
                    I::Voice => "show voices",
                    _ => "open settings",
                });
            }
            I::Help => Reply::new(Card::Welcome, INTRO),
            I::ClearTasks => {
                if self.profile().jobs.iter().all(|j| j.role == Role::Talk) {
                    Reply::new(Card::Task, "There are no tasks to clear.")
                } else {
                    self.review(
                        Action::ClearTasks,
                        "Clear all task history? Your chat history and Mnemosyne memories stay."
                            .into(),
                    )
                }
            }
        };
        Ok(Some(result))
    }

    fn pursue(&mut self, raw: &str) -> Result<Reply> {
        let route = self
            .providers
            .route(&Role::Agent)
            .map(|r| (r.label(), r.grant));
        self.create_job(raw, Role::Agent, None, String::new(), JobInput::Goal(route))
    }
    pub(super) fn open_request(
        &mut self,
        decision: Option<&Prediction>,
        raw: &str,
    ) -> Result<Reply> {
        // Never drop a qualifier from a job by sending only a guessed substring.
        if let Some(p) = decision
            && !p.conversational()
            && !discussion(&normal(raw))
        {
            match p.intent {
                I::Delegate | I::Pair if p.score >= 0.32 => return self.assign(p, raw),
                I::Work if p.score >= 0.29 && p.conversation < p.score => return self.pursue(raw),
                I::Test | I::Check | I::Find | I::Build | I::Read | I::Todo
                    if p.score >= 0.26 && p.conversation < p.score =>
                {
                    return self.pursue(raw);
                }
                I::Talk | I::Discuss => {}
                _ => {}
            }
        }
        self.voice_job(raw, Role::Talk)
    }
}
