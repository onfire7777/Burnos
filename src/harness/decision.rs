//! Turn one prediction into a typed operation. Only the original speaker
//! supplies arguments. Never feed generated speech back to hear().
use super::*;
use crate::intent::{Intent as I, Prediction};
#[path = "ai_dispatch.rs"]
pub(crate) mod ai_dispatch;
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
// Natural approval-preference phrasings ("don't ask for confirmation words")
// are exempted so they reach settings or AI routing rather than generic refusal.
pub(super) fn discussion(line: &str) -> bool {
    if ai_dispatch::is_approval_preference(line) {
        return false;
    }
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

fn is_action_intent(intent: I) -> bool {
    !matches!(intent, I::Talk | I::Discuss)
}

fn speech_setting_command(intent: I, line: &str) -> &'static str {
    let words = |terms: &[&str]| {
        line.split_whitespace()
            .any(|w| terms.contains(&w))
    };
    match intent {
        I::Louder | I::Quieter => {
            if words(&["up", "louder", "raise", "increase", "boost", "higher"]) {
                "louder"
            } else if words(&["down", "quieter", "lower", "softer", "decrease", "drop"]) {
                "quieter"
            } else if intent == I::Louder {
                "louder"
            } else {
                "quieter"
            }
        }
        I::Faster | I::Slower => {
            if words(&["faster", "quicker", "speed"]) && !words(&["slower", "slow", "reduce"]) {
                "speak faster"
            } else if words(&["slower", "slow", "reduce"]) {
                "speak slower"
            } else if intent == I::Faster {
                "speak faster"
            } else {
                "speak slower"
            }
        }
        I::Voice => "show voices",
        _ => "open settings",
    }
}

fn search_web_false_positive(p: &Prediction, plain: &str, raw: &str) -> bool {
    let target = p.target.as_deref().map(normal).unwrap_or_default();
    if target == plain || target == normal(raw) {
        return true;
    }
    let has_search_verb = [
        "search",
        "google",
        "look up",
        "look for",
        "online",
        "web",
        "internet",
        "bing",
        "duckduckgo",
        "youtube",
    ]
    .iter()
    .any(|cue| plain.contains(cue));
    !has_search_verb
        && [
            "what is ",
            "whats ",
            "who is ",
            "why is ",
            "how does ",
            "describe ",
            "explain ",
        ]
        .iter()
        .any(|q| plain.starts_with(q))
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
        // Rescue unambiguous action-vs-action ties (e.g. Files vs Work,
        // Louder vs Quieter, Faster vs Slower, SearchWeb vs Delegate) when
        // the dialogue classifier strongly favors action.
        if p.score < 0.32 {
            return Ok(None);
        }
        if p.margin < 0.075 {
            let strong_action = is_action_intent(p.intent)
                && is_action_intent(p.runner_up)
                && p.conversation + 0.12 < p.score;
            if !strong_action {
                return Ok(None);
            }
            match p.intent {
                I::Louder | I::Quieter | I::Faster | I::Slower => {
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
                    return self.settings(speech_setting_command(p.intent, line));
                }
                I::Files
                    if p.score >= 0.40
                        && p.runner_up == I::Work
                        && !plain.contains(" and ")
                        && !plain.contains(" then ") =>
                {
                    return self.project_goal(I::Files, None, plain);
                }
                I::SearchWeb
                    if p.target.is_some() && !search_web_false_positive(p, plain, raw) =>
                {
                    return self.computer_goal(p, plain, raw);
                }
                _ => return Ok(None),
            }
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
                return self.settings(speech_setting_command(p.intent, line));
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

    pub(super) fn pursue(&mut self, raw: &str) -> Result<Reply> {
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
        let norm = normal(raw);
        let plain = commands::polite(&norm);
        // Never drop a qualifier from a job by sending only a guessed substring.
        if let Some(p) = decision
            && !p.conversational()
            && !discussion(&norm)
        {
            match p.intent {
                I::Delegate | I::Pair if p.score >= 0.32 && p.conversation < p.score => {
                    return self.assign(p, raw);
                }
                I::Work if p.score >= 0.29 && p.conversation < p.score => return self.pursue(raw),
                I::Test | I::Check | I::Find | I::Build | I::Read | I::Todo
                    if p.score >= 0.26 && p.conversation < p.score =>
                {
                    return self.pursue(raw);
                }
                I::SearchWeb
                    if p.score >= 0.30
                        && p.conversation + 0.12 < p.score
                        && !search_web_false_positive(p, plain, raw) =>
                {
                    if let Some(reply) = self.computer_goal(p, plain, raw)? {
                        return Ok(reply);
                    }
                    return self.pursue(raw);
                }
                I::Talk | I::Discuss => {}
                // Strong non-conversational action intents that missed decide()'s
                // margin threshold (e.g. Count vs Files, Launch vs SearchWeb)
                // engage AI tool planning instead of falling into tool-blind Talk.
                _ if p.score >= 0.30
                    && p.conversation + 0.12 < p.score
                    && plain.split_whitespace().count() >= 2 =>
                {
                    return self.pursue(raw);
                }
                _ => {}
            }
        }
        let conv_score = decision.map(|p| p.conversation);
        let reply = self.voice_job(raw, Role::Talk)?;
        if let Some(score) = conv_score
            && let Some(job) = self.profile().jobs.last()
            && job.role == Role::Talk
        {
            self.talk_conv_scores.insert(job.id, score);
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    fn prediction(
        intent: I,
        score: f32,
        conversation: f32,
        runner_up: I,
        margin: f32,
        target: Option<&str>,
    ) -> Prediction {
        Prediction {
            intent,
            score,
            conversation,
            runner_up,
            margin,
            target: target.map(str::to_owned),
            value: None,
            console: None,
            workers: Vec::new(),
        }
    }

    #[test]
    fn discussion_allows_approval_preference_but_blocks_action_refusals() {
        assert!(!discussion("dont make me say approval words anymore"));
        assert!(!discussion("stop asking me to confirm everything"));
        assert!(discussion("dont turn off confirmation words"));
        assert!(discussion("dont close safari"));
        assert!(discussion("how do i close safari on a mac"));
    }

    #[test]
    fn action_vs_action_margin_rescue_preserves_q8_q10_and_fixes_volume_speed_files() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, true),
        )?;
        h.model = brain::Dispatcher::dormant();

        // Q8: Describe a beach in two sentences (conv 0.509 > Work 0.431) -> stays Talk.
        let q8 = prediction(I::Work, 0.431, 0.509, I::Pair, 0.108, None);
        let r = h.open_request(Some(&q8), "Describe a beach in two sentences.")?;
        assert_eq!(r.card, Card::Caption, "{r:?}");
        assert_eq!(h.profile().jobs.last().unwrap().role, Role::Talk);
        h.hard_stop();

        // Q10: What is an example of a palindrome? (conv 0.465 > SearchWeb 0.337, full-utterance target) -> stays Talk.
        let q10 = prediction(
            I::SearchWeb,
            0.337,
            0.465,
            I::Discuss,
            0.119,
            Some("What is an example of a palindrome"),
        );
        assert!(
            h.decide(
                &q10,
                "what is an example of a palindrome",
                "What is an example of a palindrome?"
            )?
            .is_none()
        );
        let r = h.open_request(Some(&q10), "What is an example of a palindrome?")?;
        assert_eq!(r.card, Card::Caption, "{r:?}");
        assert_eq!(h.profile().jobs.last().unwrap().role, Role::Talk);
        h.hard_stop();

        // Tight Louder/Quieter tie with explicit "up" resolves to Louder, not Quieter.
        let before_vol = h.profile().volume;
        let vol = prediction(I::Quieter, 0.430, 0.157, I::Louder, 0.072, None);
        let r = h
            .decide(
                &vol,
                "turn the volume up a little bit",
                "Turn the volume up a little bit",
            )?
            .expect("volume rescued");
        assert_eq!(r.card, Card::Volume, "{r:?}");
        assert!(h.profile().volume > before_vol);

        // Tight Faster/Slower tie with explicit "faster" resolves to Faster.
        let before_speed = h.profile().speed;
        let speed = prediction(I::Faster, 0.349, 0.109, I::Slower, 0.026, None);
        let r = h
            .decide(
                &speed,
                "can you speak a little faster please",
                "Can you speak a little faster please?",
            )?
            .expect("speed rescued");
        assert_eq!(r.card, Card::Settings, "{r:?}");
        assert!(h.profile().speed > before_speed);

        // Tight Files/Work tie ("What is in this folder?") resolves directly to Files.
        let files = prediction(I::Files, 0.481, -0.029, I::Work, 0.072, None);
        let r = h
            .decide(&files, "what is in this folder", "What is in this folder?")?
            .expect("files rescued");
        assert_eq!(r.card, Card::Terminal, "{r:?}");

        // Tight Count/Files tie ("What files do I have and how many?") escalates to Agent.
        let count_tie = prediction(I::Count, 0.413, -0.074, I::Files, 0.003, None);
        assert!(
            h.decide(
                &count_tie,
                "what files do i have in here and how many are there",
                "What files do I have in here and how many are there?"
            )?
            .is_none()
        );
        let r = h.open_request(
            Some(&count_tie),
            "What files do I have in here and how many are there?",
        )?;
        assert_eq!(r.card, Card::Task, "{r:?}");
        assert_eq!(h.profile().jobs.last().unwrap().role, Role::Agent);
        h.hard_stop();

        // Low-margin SearchWeb with genuine query ("Look up how to make sourdough bread") succeeds.
        let search = prediction(
            I::SearchWeb,
            0.347,
            0.024,
            I::Delegate,
            0.064,
            Some("how to make sourdough bread"),
        );
        let r = h
            .decide(
                &search,
                "look up how to make sourdough bread",
                "Look up how to make sourdough bread",
            )?
            .expect("search rescued");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        assert!(r.text.contains("sourdough bread"), "{r:?}");

        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn wave5b_hotfixes_console_key_chord_single_word_pause_and_tag_question() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, true),
        )?;
        h.model = brain::Dispatcher::dormant();

        // W10: "press command shift p" must NOT be hijacked by console_goal ("command").
        let console_pred = Prediction {
            intent: I::ConsoleKey,
            score: 0.60,
            conversation: 0.05,
            runner_up: I::Talk,
            margin: 0.40,
            target: None,
            value: Some("p".into()),
            console: None,
            workers: Vec::new(),
        };
        assert!(
            h.console_goal(
                &console_pred,
                "press command shift p",
                "press command shift p"
            )?
            .is_none(),
            "console_goal must yield key chords to desktop KeyChord handler"
        );

        // I09: single-word "pause" must NOT escalate to Role::Agent via open_request catch-all.
        let pause_pred = prediction(I::Observe, 0.48, 0.05, I::Controls, 0.02, None);
        let r = h.open_request(Some(&pause_pred), "pause")?;
        assert_eq!(r.card, Card::Caption, "{r:?}");
        assert_eq!(h.profile().jobs.last().unwrap().role, Role::Talk);
        h.hard_stop();

        // I07: tag-question "close call right?" must NOT trigger desktop controls.
        let tag_pred = prediction(I::Click, 0.55, 0.05, I::Observe, 0.25, Some("call"));
        assert!(
            h.decide(&tag_pred, "close call right", "close call right?")?
                .is_none(),
            "tag question 'close call right?' must not trigger desktop controls"
        );

        // I08: "shut the front door" must NOT qualify as actionable for Talk->Agent escalation.
        assert!(!ai_dispatch::looks_actionable("shut the front door"));
        assert!(ai_dispatch::looks_actionable("shut Calculator down"));
        assert!(ai_dispatch::looks_actionable("shut down Safari"));

        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
