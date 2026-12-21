//! One authority for speech, replay and the orb. Model messages never enter hear().
use crate::{
    Result,
    brain::{self, Event, Request},
    store::{Dialogue, Fact, Job, Profile, Role, Status, Store, Terminal, now},
    tools::{self, Bundle, Cancel, Edit, Program, clip, normal, number},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    Welcome,
    Caption,
    Settings,
    Voice,
    Volume,
    Privacy,
    Terminal,
    Task,
    Approval,
    Memory,
    Skill,
    Note,
    Desktop,
    Error,
    Credential,
}
impl Card {
    pub fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome to BurnOS",
            Self::Caption => "BurnOS",
            Self::Settings => "Voice settings",
            Self::Voice => "Voice",
            Self::Volume => "Volume",
            Self::Privacy => "Local mode",
            Self::Terminal => "Terminal",
            Self::Task => "Tasks",
            Self::Approval => "Review action",
            Self::Memory => "Memory",
            Self::Skill => "Skills",
            Self::Note => "Notes",
            Self::Desktop => "Computer",
            Self::Error => "Needs attention",
            Self::Credential => "Connect an account",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub card: Card,
    pub text: String,
    pub spoken: String,
}
impl Reply {
    pub fn new(card: Card, text: impl Into<String>) -> Self {
        let text = text.into();
        let spoken = clip(&text, 330);
        Self { card, text, spoken }
    }
    pub fn silent(card: Card, text: impl Into<String>) -> Self {
        Self {
            card,
            text: text.into(),
            spoken: String::new(),
        }
    }
    pub fn quiet() -> Self {
        Self::silent(Card::Caption, "")
    }
    pub fn error(e: impl std::fmt::Display) -> Self {
        Self::new(Card::Error, e.to_string())
    }
}
#[derive(Clone, Debug)]
enum Action {
    Edit(Edit),
    Execute(Program, u64, PathBuf),
    Forget(String),
    Clear,
    Skill(String, String, String),
    Desktop(crate::desktop::Proposal),
}
#[derive(Debug)]
struct Pending {
    action: Action,
    expires: Instant,
    words: String,
}
pub struct Harness {
    pub store: Store,
    pub muted: bool,
    pub dictating: bool,
    pub awake: bool,
    pub quit: bool,
    pub input_off: bool,
    pub desktop: crate::desktop::Desktop,
    pub epoch: u64,
    pub speech_epoch: u64,
    pub workspace: PathBuf,
    pub last_reply: String,
    pub last_dictation: String,
    pub last_page: usize,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    model: SyncSender<Request>,
    running: BTreeMap<u64, Cancel>,
    pending: Option<Pending>,
    undo: Option<Edit>,
    pub awaiting_setup: bool,
}
impl Drop for Harness {
    fn drop(&mut self) {
        for flag in self.running.values() {
            flag.store(true, Ordering::Release);
        }
    }
}
impl Harness {
    pub fn open(
        dir: &Path,
        model: PathBuf,
        workspace: Option<&Path>,
        desktop: crate::desktop::Desktop,
    ) -> Result<Self> {
        let store = Store::open(dir)?;
        let root = workspace
            .map(Path::to_path_buf)
            .unwrap_or_else(|| store.workspace())
            .canonicalize()?;
        if !root.is_dir() || root.parent().is_none() {
            return Err("Select a working folder, not an entire drive".into());
        }
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            awake: store.data.wake.is_none(),
            store,
            model: brain::start(model),
            tx,
            rx,
            running: BTreeMap::new(),
            workspace: root,
            pending: None,
            undo: None,
            muted: false,
            dictating: false,
            quit: false,
            input_off: false,
            epoch: 0,
            speech_epoch: 0,
            desktop,
            last_reply: String::new(),
            last_dictation: String::new(),
            last_page: 0,
            awaiting_setup: false,
        })
    }
    pub fn profile(&self) -> &Profile {
        &self.store.data
    }
    pub fn busy(&self) -> bool {
        !self.running.is_empty()
    }
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
    fn data(&mut self) -> &mut Profile {
        &mut self.store.data
    }
    fn bump_speech(&mut self) {
        self.speech_epoch += 1;
    }
    fn cancel(&mut self, id: u64, pause: bool) -> Result<()> {
        let j = self
            .data()
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or("Unknown task")?;
        if j.status != Status::Running {
            return Err("That task is not running".into());
        }
        j.status = if j.role == Role::Terminal {
            Status::Unconfirmed
        } else if pause {
            Status::Paused
        } else {
            Status::Cancelled
        };
        j.progress = "Stop requested".into();
        if let Some(flag) = self.running.remove(&id) {
            flag.store(true, Ordering::Release)
        }
        self.store.save()
    }
    pub fn hard_stop(&mut self) -> Reply {
        self.pending = None;
        self.epoch += 1;
        self.bump_speech();
        self.dictating = false;
        self.last_dictation.clear();
        for (_, flag) in std::mem::take(&mut self.running) {
            flag.store(true, Ordering::Release)
        }
        for job in &mut self.data().jobs {
            if job.status == Status::Running {
                job.status = if job.role == Role::Terminal {
                    Status::Unconfirmed
                } else {
                    Status::Cancelled
                };
                job.progress = "Stopped".into();
            }
        }
        self.desktop.clear();
        if let Err(e) = self.store.save() {
            return Reply::error(e);
        }
        Reply::silent(Card::Caption, "Stopped")
    }
    pub fn toggle(&mut self) -> Reply {
        self.bump_speech();
        self.pending = None;
        self.muted = !self.muted;
        if self.muted {
            Reply::silent(Card::Caption, "Muted")
        } else {
            Reply::new(Card::Caption, "Listening.")
        }
    }

    fn describe_job(job: &Job) -> String {
        let state = match job.status {
            Status::Running => &job.progress,
            Status::Paused => "Paused",
            Status::Cancelled => "Stopped",
            Status::Finished => "Finished",
            Status::Failed => "Failed",
            Status::Unconfirmed => "Outcome unconfirmed",
        };
        format!("Task {}. {state}. {}", job.id, clip(&job.goal, 95))
    }
    fn select(&self, id: Option<u64>, active: bool) -> Result<&Job> {
        if let Some(id) = id {
            return self
                .profile()
                .jobs
                .iter()
                .find(|j| j.id == id)
                .ok_or_else(|| "I don't have that task".into());
        }
        let mut jobs = self
            .profile()
            .jobs
            .iter()
            .rev()
            .filter(|j| !active || j.status == Status::Running);
        let first = jobs.next().ok_or(if active {
            "Nothing is running."
        } else {
            "There are no tasks yet."
        })?;
        if active && jobs.next().is_some() {
            return Err("Which task? Say list tasks, then use its number.".into());
        }
        Ok(first)
    }
    fn new_job(
        &mut self,
        goal: &str,
        role: Role,
        program: Option<Program>,
        context: String,
    ) -> Result<Reply> {
        if goal.len() > 4096 || goal.trim().is_empty() {
            return Err("Give me a shorter, nonempty task".into());
        }
        let p = self.data();
        if p.jobs.len() >= 100 {
            let n = p
                .jobs
                .iter()
                .position(|j| {
                    matches!(
                        j.status,
                        Status::Cancelled | Status::Failed | Status::Finished
                    )
                })
                .ok_or("Finish or clear old tasks first")?;
            p.jobs.remove(n);
        }
        let id = p.next_id;
        p.next_id += 1;
        let terminal = if role == Role::Terminal {
            p.current
        } else {
            None
        };
        let cwd = terminal
            .and_then(|id| p.terminals.get(&id))
            .map(|t| t.cwd.clone())
            .unwrap_or_default();
        let job = Job {
            id,
            role,
            goal: goal.to_owned(),
            run: 0,
            status: Status::Paused,
            result: String::new(),
            progress: String::new(),
            created: now(),
            terminal,
            cwd,
            evidence: vec![],
        };
        self.start(job, program, context)
    }
    fn start(&mut self, mut job: Job, program: Option<Program>, context: String) -> Result<Reply> {
        if self.running.len() >= 4 {
            return Err("Four jobs are active. Stop one before starting more.".into());
        }
        if job.role == Role::Terminal && program.is_none() {
            return Err("Terminal commands must be reviewed again".into());
        }
        job.run += 1;
        job.status = Status::Running;
        job.progress = "Queued".into();
        job.result.clear();
        job.evidence.clear();
        let id = job.id;
        let p = self.data();
        if let Some(slot) = p.jobs.iter_mut().find(|j| j.id == id) {
            *slot = job.clone()
        } else {
            p.jobs.push(job.clone())
        }
        self.store.save()?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.insert(id, cancel.clone());
        let req = Request {
            job: job.clone(),
            context,
            root: self.workspace.clone(),
            events: self.tx.clone(),
            cancel,
        };
        let task = normal(&job.goal);
        if let Some(program) = program {
            std::thread::spawn(move || {
                req.step("Running");
                let res = tools::execute(&program, &req.root, &req.job.cwd, &req.cancel)
                    .and_then(|(ok, text)| if ok { Ok(text) } else { Err(text.into()) });
                req.finish(res, vec![format!("Program: {}", program.display())])
            });
        } else if job.role == Role::Agent
            && (matches!(task.as_str(), "list files" | "count files")
                || task.starts_with("find ")
                || task.starts_with("read file "))
        {
            std::thread::spawn(move || {
                req.step("Checking workspace");
                let result = if let Some(s) = task.strip_prefix("find ") {
                    tools::search(&req.root, &req.job.cwd, s, &req.cancel)
                } else if let Some(s) = task.strip_prefix("read file ") {
                    tools::read(&req.root, &req.job.cwd.join(tools::file_name(s)))
                } else if task == "count files" {
                    std::fs::read_dir(&req.root)
                        .map(|dir| {
                            format!(
                                "{} visible files.",
                                dir.filter_map(|r| r.ok())
                                    .filter(|e| e.file_type().is_ok_and(|t| t.is_file())
                                        && !e.file_name().to_string_lossy().starts_with('.'))
                                    .count()
                            )
                        })
                        .map_err(Into::into)
                } else {
                    tools::list(&req.root, &req.job.cwd)
                };
                req.finish(result, vec![format!("Workspace read: {task}")])
            });
        } else if let Err(e) = self.model.try_send(req) {
            match e {
                mpsc::TrySendError::Full(r) | mpsc::TrySendError::Disconnected(r) => r,
            }
            .finish(Err("Model queue unavailable".into()), vec![]);
        }
        Ok(match job.role {
            Role::Talk => Reply::silent(Card::Caption, "Thinking"),
            Role::Terminal => Reply::new(Card::Terminal, format!("Running task {id}.")),
            Role::Agent => Reply::new(Card::Task, format!("Started task {id}.")),
        })
    }
    fn apply_event(&mut self, event: Event) -> Result<Option<Reply>> {
        let (id, run) = match &event {
            Event::Step(id, run, _) | Event::Done { id, run, .. } => (*id, *run),
        };
        let Some(job) = self
            .store
            .data
            .jobs
            .iter_mut()
            .find(|j| j.id == id && j.run == run && j.status == Status::Running)
        else {
            return Ok(None);
        };
        match event {
            Event::Step(_, _, label) => {
                job.progress = label;
                Ok(None)
            }
            Event::Done {
                success,
                answer,
                trace,
                ..
            } => {
                self.running.remove(&id);
                job.status = if success {
                    Status::Finished
                } else {
                    Status::Failed
                };
                job.result = answer.clone();
                job.evidence = trace;
                job.progress.clear();
                if let Some(t) = job
                    .terminal
                    .and_then(|i| self.store.data.terminals.get_mut(&i))
                {
                    t.last = answer.clone()
                }
                if success && job.role == Role::Talk {
                    let history = &mut self.store.data.history;
                    history.push(Dialogue {
                        request: job.goal.clone(),
                        answer: answer.clone(),
                    });
                    if history.len() > 16 {
                        history.remove(0);
                    }
                }
                let reply = match job.role {
                    Role::Talk => {
                        Reply::new(if success { Card::Caption } else { Card::Error }, answer)
                    }
                    _ => {
                        let mut r = Reply::new(
                            if job.role == Role::Terminal {
                                Card::Terminal
                            } else {
                                Card::Task
                            },
                            format!(
                                "Task {id} {}. {answer}",
                                if success { "finished" } else { "failed" }
                            ),
                        );
                        r.spoken = clip(&r.text, 185);
                        r
                    }
                };
                self.store.save()?;
                if self.muted || self.dictating || self.pending.is_some() || !self.awake {
                    return Ok(None);
                }
                self.last_reply = reply.text.clone();
                self.last_page = page_end(&reply);
                Ok(Some(reply))
            }
        }
    }
    pub fn poll(&mut self) -> Option<Reply> {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.expires < Instant::now())
        {
            self.pending = None;
            return Some(Reply::silent(Card::Approval, "Request expired"));
        }
        while let Ok(event) = self.rx.try_recv() {
            match self.apply_event(event) {
                Ok(None) => {}
                Ok(reply) => return reply,
                Err(e) => return Some(Reply::error(e)),
            }
        }
        None
    }
    fn review(&mut self, action: Action, summary: String) -> Reply {
        use std::hash::{BuildHasher, RandomState};
        let words = [
            "amber", "blue", "green", "silver", "yellow", "red", "orange", "purple",
        ];
        let rand = RandomState::new().hash_one((self.epoch, self.speech_epoch, now()));
        let phrase = format!(
            "confirm {} {}",
            words[(rand % 8) as usize],
            words[((rand >> 8) % 8) as usize]
        );
        self.pending = Some(Pending {
            action,
            expires: Instant::now() + Duration::from_secs(30),
            words: phrase.clone(),
        });
        Reply::new(
            Card::Approval,
            format!("{} Say {phrase}, or cancel.", clip(&summary, 240)),
        )
    }
    fn confirm(&mut self, words: &str) -> Result<Reply> {
        let Some(p) = self.pending.take() else {
            return Err("Nothing is waiting for approval.".into());
        };
        if p.words != words || p.expires <= Instant::now() {
            return Err("Confirmation expired or did not match. Nothing was run.".into());
        }
        match p.action {
            Action::Edit(edit) => {
                edit.apply(&self.workspace)?;
                self.undo = edit.before.as_ref().map(|s| Edit {
                    name: edit.name.clone(),
                    before: Some(edit.after.clone()),
                    after: s.clone(),
                });
                Ok(Reply::new(
                    Card::Note,
                    format!("Saved and verified {}.", edit.name),
                ))
            }
            Action::Execute(program, id, cwd) => {
                if self.profile().current != Some(id) || self.cwd() != cwd {
                    return Err("Terminal changed. Please ask again.".into());
                }
                self.new_job(
                    &program.display(),
                    Role::Terminal,
                    Some(program),
                    String::new(),
                )
            }
            Action::Forget(needle) => {
                let before = self.profile().facts.len();
                self.data()
                    .facts
                    .retain(|f| !normal(&f.text).contains(&needle));
                let count = before - self.profile().facts.len();
                self.store.save()?;
                Ok(Reply::new(
                    Card::Memory,
                    format!("Forgot {count} saved facts."),
                ))
            }
            Action::Clear => {
                self.hard_stop();
                let p = self.data();
                p.history.clear();
                p.jobs.clear();
                p.terminals.clear();
                p.current = None;
                self.last_reply.clear();
                self.undo = None;
                self.store.save()?;
                Ok(Reply::new(
                    Card::Memory,
                    "Conversation and task history cleared. Explicit memories kept.",
                ))
            }
            Action::Skill(name, digest, goal) => {
                let b = Bundle::load(&self.store.dir.join("skills"), &name)?;
                if b.hash != digest {
                    return Err("The skill changed. Please review it again.".into());
                }
                self.data().skill_pins.insert(name, digest);
                self.store.save()?;
                self.new_job(&goal, Role::Agent, None, b.content)
            }
            Action::Desktop(proposal) => {
                Ok(Reply::new(Card::Desktop, self.desktop.perform(&proposal)?))
            }
        }
    }
    fn cwd(&self) -> PathBuf {
        self.profile()
            .current
            .and_then(|i| self.profile().terminals.get(&i))
            .map(|t| t.cwd.clone())
            .unwrap_or_default()
    }
    fn open_terminal(&mut self) -> Result<u64> {
        let p = self.data();
        if p.terminals.len() >= 12 {
            return Err("Close a terminal before opening more.".into());
        }
        let id = p.next_terminal;
        p.next_terminal += 1;
        p.terminals.insert(id, Terminal::default());
        p.current = Some(id);
        self.store.save()?;
        Ok(id)
    }
    fn terminal(&mut self, line: &str) -> Result<Reply> {
        let card = |s: String| Reply::new(Card::Terminal, s);
        match line {
            "open a terminal" | "open terminal" | "new terminal" | "start terminal"
            | "start a terminal" => {
                let id = self.open_terminal()?;
                return Ok(card(format!(
                    "Terminal {id} ready. Say list files, change folder, or run tests."
                )));
            }
            "show terminals" | "list terminals" | "switch terminal" => {
                let list = self
                    .profile()
                    .terminals
                    .keys()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>();
                return Ok(card(if list.is_empty() {
                    "No terminals open.".into()
                } else {
                    format!(
                        "Terminals {}. Current {}.",
                        list.join(", "),
                        self.profile().current.unwrap_or(0)
                    )
                }));
            }
            "close terminal" | "close the terminal" => {
                let i = self.profile().current.ok_or("No terminal is open")?;
                if self
                    .profile()
                    .jobs
                    .iter()
                    .any(|j| j.terminal == Some(i) && j.status == Status::Running)
                {
                    return Err("Stop the terminal task first".into());
                }
                let p = self.data();
                p.terminals.remove(&i);
                p.current = p.terminals.keys().next_back().copied();
                self.store.save()?;
                return Ok(card(format!("Closed terminal {i}.")));
            }
            _ => {}
        }
        if let Some(id) = suffix(
            line,
            &["switch to terminal ", "select terminal ", "use terminal "],
        ) {
            let id = number(id).ok_or("Say the terminal number")?;
            if !self.profile().terminals.contains_key(&id) {
                return Err("That terminal is not open".into());
            }
            self.data().current = Some(id);
            self.store.save()?;
            return Ok(card(format!("Switched to terminal {id}.")));
        }
        let id = match self.profile().current {
            Some(i) => i,
            None => self.open_terminal()?,
        };
        let cwd = self.cwd();
        let line = line.strip_prefix("terminal ").unwrap_or(line);
        let text = if matches!(
            line,
            "list files" | "list the files" | "ls" | "show files" | "list folder" | "dir"
        ) {
            tools::list(&self.workspace, &cwd)?
        } else if matches!(
            line,
            "where am i" | "current directory" | "working directory" | "pwd"
        ) {
            if cwd.as_os_str().is_empty() {
                "Workspace root".into()
            } else {
                cwd.display().to_string()
            }
        } else if matches!(
            line,
            "read the output" | "read output" | "show output" | "terminal output" | "output"
        ) {
            let last = &self.profile().terminals[&id].last;
            return Ok(card(if last.is_empty() {
                "No output yet.".into()
            } else {
                last.clone()
            }));
        } else if let Some(p) = suffix(
            line,
            &[
                "change folder to ",
                "change directory to ",
                "cd ",
                "open folder ",
            ],
        ) {
            let next = match p {
                "up" | "parent" | ".." => cwd.parent().unwrap_or(Path::new("")).to_owned(),
                "root" => PathBuf::new(),
                _ => cwd.join(tools::file_name(p)),
            };
            if !tools::resolve(&self.workspace, &next)?.is_dir() {
                return Err("Expected a folder".into());
            }
            let message = if next.as_os_str().is_empty() {
                "Workspace root".to_string()
            } else {
                next.display().to_string()
            };
            self.data().terminals.get_mut(&id).unwrap().cwd = next;
            message
        } else if let Some(p) = suffix(line, &["read file ", "show file ", "cat "]) {
            tools::read(&self.workspace, &cwd.join(tools::file_name(p)))?
        } else if let Some(q) = suffix(
            line,
            &[
                "search files for ",
                "find in files ",
                "search workspace for ",
            ],
        ) {
            return self.new_job(&format!("find {q}"), Role::Agent, None, String::new());
        } else {
            let program = Program::parse(line.strip_prefix("run program ").unwrap_or(line))?;
            let where_ = if cwd.as_os_str().is_empty() {
                "the workspace".into()
            } else {
                cwd.display().to_string()
            };
            let summary = format!(
                "Run {} in terminal {id}, {where_}? Project code will have your account's access.",
                program.display()
            );
            return Ok(self.review(Action::Execute(program, id, cwd), summary));
        };
        self.data().terminals.get_mut(&id).unwrap().last = text.clone();
        self.store.save()?;
        Ok(card(text))
    }
    fn tasks(&mut self, line: &str) -> Result<Option<Reply>> {
        let card = |s: String| Some(Reply::new(Card::Task, s));
        if matches!(
            line,
            "what are you working on"
                | "list tasks"
                | "show tasks"
                | "task status"
                | "what are you doing"
                | "show agents"
                | "list agents"
                | "list subagents"
                | "status"
        ) {
            let list = self
                .profile()
                .jobs
                .iter()
                .rev()
                .filter(|j| {
                    j.status == Status::Running
                        || matches!(
                            line,
                            "list tasks"
                                | "show tasks"
                                | "list agents"
                                | "show agents"
                                | "list subagents"
                        )
                })
                .take(8)
                .map(Self::describe_job)
                .collect::<Vec<_>>();
            return Ok(card(if list.is_empty() {
                "Nothing is running.".into()
            } else {
                list.join(" ")
            }));
        }
        if let Some(goal) = suffix(
            line,
            &[
                "start a subagent to ",
                "start a sub agent to ",
                "start an agent to ",
                "ask an agent to ",
                "delegate ",
                "create a task to ",
                "start a task to ",
                "work on ",
                "in the background ",
                "start an agent for ",
            ],
        ) {
            return self
                .new_job(goal, Role::Agent, None, String::new())
                .map(Some);
        }
        if let Some(goal) = suffix(line, &["do this instead ", "do that instead ", "instead "]) {
            return self.steer(None, goal).map(Some);
        }
        if let Some(rest) = suffix(
            line,
            &["tell task ", "steer task ", "tell agent ", "redirect task "],
        ) {
            let (id, goal) = rest
                .split_once(" to ")
                .ok_or("Say tell task one to, then give the new goal.")?;
            return self
                .steer(Some(number(id).ok_or("Unknown task number")?), goal)
                .map(Some);
        }
        for action in [
            "stop", "cancel", "pause", "resume", "read", "show", "retry", "continue", "review",
        ] {
            let Some(object) = line.strip_prefix(action).and_then(|s| s.strip_prefix(' ')) else {
                continue;
            };
            let id = if matches!(
                object,
                "it" | "that"
                    | "task"
                    | "the task"
                    | "the result"
                    | "last task"
                    | "last result"
                    | "the last task"
                    | "the agent"
                    | "agent"
                    | "work"
            ) {
                None
            } else if let Some(n) = suffix(
                object,
                &[
                    "task ",
                    "agent ",
                    "subagent ",
                    "result for task ",
                    "the result of task ",
                ],
            ) {
                Some(number(n).ok_or("Say the task number")?)
            } else {
                continue;
            };
            match action {
                "stop" | "pause" | "cancel" => {
                    let id = self.select(id, true)?.id;
                    self.cancel(id, action == "pause")?;
                    self.bump_speech();
                    return Ok(card(format!("Task {id}. Stop requested.")));
                }
                "read" | "review" | "show" => {
                    let job = self.select(id, false)?;
                    let data = if action == "review" {
                        job.evidence.join(". ")
                    } else {
                        job.result.clone()
                    };
                    return Ok(card(format!("{} {data}", Self::describe_job(job))));
                }
                _ => {
                    let job = if id.is_none() {
                        self.profile()
                            .jobs
                            .iter()
                            .rev()
                            .find(|j| {
                                j.role != Role::Terminal
                                    && matches!(
                                        j.status,
                                        Status::Paused | Status::Cancelled | Status::Failed
                                    )
                            })
                            .ok_or("No interrupted task to retry")?
                    } else {
                        self.select(id, false)?
                    };
                    if job.status == Status::Running {
                        return Err("Already running".into());
                    }
                    return self.start(job.clone(), None, self.context()).map(Some);
                }
            }
        }
        Ok(None)
    }
    fn steer(&mut self, id: Option<u64>, goal: &str) -> Result<Reply> {
        let mut job = self.select(id, true)?.clone();
        if job.role == Role::Terminal {
            return Err("Stop this process before asking for a different command".into());
        }
        self.cancel(job.id, true)?;
        job.goal = goal.into();
        self.start(job, None, self.context())
    }
    fn context(&self) -> String {
        let mut lines = self
            .profile()
            .facts
            .iter()
            .rev()
            .take(8)
            .map(|f| clip(&f.text, 150))
            .collect::<Vec<_>>();
        for h in self.profile().history.iter().rev().take(3).rev() {
            lines.push(format!(
                "Prior request: {}\nPrior reply: {}",
                clip(&h.request, 120),
                clip(&h.answer, 250)
            ))
        }
        lines.join("\n")
    }
    fn settings(&mut self, line: &str) -> Result<Option<Reply>> {
        let settings = |s: String| Some(Reply::new(Card::Settings, s));
        match line {
            "open settings" | "open app settings" | "settings" | "show settings"
            | "show preferences" | "preferences" | "change settings" => {
                let p = self.profile();
                return Ok(settings(format!(
                    "Local voice. Volume {} percent. Orb size {}. Say change voice, set wake word, set pause, volume fifty, or make the orb smaller.",
                    p.volume, p.size
                )));
            }
            "change voice" | "change your voice" | "show voices" | "list voices" => {
                return Ok(Some(Reply::new(
                    Card::Voice,
                    "Say use voice one, two, or three. One is smooth, two is crisp, three is compact.",
                )));
            }
            "turn the volume up" | "volume up" | "louder" => {
                self.data().volume = (self.profile().volume + 10).min(100)
            }
            "turn the volume down" | "volume down" | "quieter" => {
                self.data().volume = self.profile().volume.saturating_sub(10).max(5)
            }
            "make the orb smaller" | "smaller orb" => {
                self.data().size = self.profile().size.saturating_sub(20).max(140)
            }
            "make the orb larger" | "make the orb bigger" | "bigger orb" => {
                self.data().size = (self.profile().size + 20).min(320)
            }
            "always on top" | "keep on top" => self.data().topmost = true,
            "disable always on top" => self.data().topmost = false,
            "disable wake word" | "turn off wake word" => {
                self.data().wake = None;
                self.awake = true;
            }
            "use local mode" | "stay offline" | "use this offline" | "use local" | "go offline"
            | "privacy" => {
                return Ok(Some(Reply::new(
                    Card::Privacy,
                    "Voice recognition and the local model run on this computer. Say turn off the microphone to close input.",
                )));
            }
            "sign in"
            | "sign in with chatgpt"
            | "connect openrouter"
            | "add an api key"
            | "show api key"
            | "connect an account" => {
                return Ok(Some(Reply::new(
                    Card::Credential,
                    "Local mode is available. Account sign-in is not enabled in this build. Do not say your key aloud.",
                )));
            }
            "turn off the microphone" | "turn off microphone" | "close microphone" => {
                self.hard_stop();
                self.input_off = true;
                self.muted = true;
                return Ok(Some(Reply::silent(
                    Card::Privacy,
                    "Microphone off. Click the orb to restart.",
                )));
            }
            "go to sleep" | "wait for wake word" => {
                let word = self
                    .profile()
                    .wake
                    .as_ref()
                    .ok_or("Set a wake word first.")?
                    .clone();
                self.awake = false;
                return Ok(Some(Reply::new(
                    Card::Voice,
                    format!("Waiting for {word}."),
                )));
            }
            _ => {
                if let Some(s) = suffix(
                    line,
                    &[
                        "set volume to ",
                        "set the volume to ",
                        "volume ",
                        "set volume ",
                    ],
                ) {
                    let v = amount(s.trim_end_matches(" percent").trim_end_matches('%'))
                        .ok_or("Say a volume from five to one hundred")?;
                    self.data().volume = v.clamp(5, 100) as u8;
                } else if let Some(s) = suffix(line, &["set orb size to ", "orb size "]) {
                    self.data().size = amount(s)
                        .ok_or("Use a size from 140 to 320")?
                        .clamp(140, 320) as u32;
                } else if let Some(s) = suffix(line, &["use voice ", "switch to voice ", "voice "])
                {
                    self.data().voice = match number(s) {
                        Some(1) => "slt",
                        Some(2) => "kal16",
                        Some(3) => "kal",
                        _ => return Err("Choose voice one, two, or three.".into()),
                    }
                    .into();
                } else if let Some(s) = suffix(
                    line,
                    &["set wake word to ", "set the wake word to ", "wake word "],
                ) {
                    if s.len() < 3
                        || s.len() > 40
                        || !s.chars().all(|c| c.is_alphanumeric() || c == ' ')
                    {
                        return Err("Use a short, distinctive wake word".into());
                    }
                    self.data().wake = Some(s.to_owned());
                    self.awake = true;
                } else if let Some(s) =
                    suffix(line, &["set pause to ", "set pause ", "pause length "])
                {
                    self.data().pause_ms = amount(s.trim_end_matches(" milliseconds"))
                        .ok_or("Say the pause in milliseconds")?
                        .clamp(140, 2000) as u32;
                } else if let Some(s) = suffix(line, &["set sensitivity to ", "sensitivity "]) {
                    self.data().threshold = 0.051
                        - 0.0005
                            * (amount(s)
                                .ok_or("Say sensitivity from 1 to 100")?
                                .clamp(1, 100) as f32);
                } else {
                    return Ok(None);
                }
            }
        }
        self.store.save()?;
        let p = self.profile();
        if line.contains("volume") || matches!(line, "quieter" | "louder") {
            return Ok(Some(Reply::new(
                Card::Volume,
                format!("Volume {} percent.", p.volume),
            )));
        }
        Ok(settings(if line.contains("orb") {
            format!("Orb size {}.", p.size)
        } else if line.contains("pause") {
            format!("Pause {} milliseconds.", p.pause_ms)
        } else {
            "Settings saved.".into()
        }))
    }
    fn records(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let card = |c, s: String| Some(Reply::new(c, s));
        if let Some(text) = suffix(line, &["remember that ", "remember "]) {
            if self.profile().facts.len() >= 500 {
                return Err("Memory is full. Forget a fact first.".into());
            }
            if !self.profile().facts.iter().any(|f| normal(&f.text) == text) {
                self.data().facts.push(Fact {
                    text: text.into(),
                    created: now(),
                    source: "explicit user request".into(),
                });
                self.store.save()?;
            }
            return Ok(card(Card::Memory, "Remembered on this device.".into()));
        }
        if let Some(text) = suffix(line, &["forget about ", "forget "]) {
            let n = self
                .profile()
                .facts
                .iter()
                .filter(|f| normal(&f.text).contains(text))
                .count();
            if n == 0 {
                return Err("No saved fact matches".into());
            }
            return Ok(Some(self.review(
                Action::Forget(text.into()),
                format!("Forget {n} saved facts matching {text}?"),
            )));
        }
        if matches!(
            line,
            "what do you remember" | "show memory" | "list memories"
        ) || line.starts_with("recall ")
            || line.starts_with("what do you remember about ")
        {
            let needle = suffix(line, &["recall ", "what do you remember about "]).unwrap_or("");
            let text = self
                .profile()
                .facts
                .iter()
                .rev()
                .filter(|f| normal(&f.text).contains(needle))
                .map(|f| f.text.as_str())
                .collect::<Vec<_>>()
                .join(". ");
            return Ok(card(
                Card::Memory,
                if text.is_empty() {
                    "No matching memories.".into()
                } else {
                    clip(&text, tools::OUTPUT)
                },
            ));
        }
        if line == "clear history" {
            return Ok(Some(self.review(
                Action::Clear,
                "Stop tasks and clear conversation, task and terminal history?".into(),
            )));
        }
        if line == "show history" || line.starts_with("search history for ") {
            let q = line.strip_prefix("search history for ").unwrap_or("");
            let text = self
                .profile()
                .history
                .iter()
                .rev()
                .map(|d| format!("{} — {}", d.request, d.answer))
                .filter(|t| normal(t).contains(q))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(card(
                Card::Memory,
                if text.is_empty() {
                    "No matching conversation.".into()
                } else {
                    clip(&text, tools::OUTPUT)
                },
            ));
        }
        if let Some(note) = suffix(
            line,
            &[
                "write note ",
                "write a note called ",
                "create note ",
                "create a note called ",
                "update note ",
            ],
        ) {
            let (name, body) = note
                .split_once(" saying ")
                .ok_or("Say write note, a name, then saying and the text.")?;
            let content = raw
                .to_ascii_lowercase()
                .find(" saying ")
                .map(|i| raw[i + 8..].trim())
                .unwrap_or(body);
            let edit = Edit::propose(&self.workspace, name.into(), content.into())?;
            let summary = if let Some(old) = &edit.before {
                format!(
                    "Replace {} in {name} with {}?",
                    clip(old, 64),
                    clip(content, 112)
                )
            } else {
                format!("Save note {name} saying {content}?")
            };
            return Ok(Some(self.review(Action::Edit(edit), summary)));
        }
        if line == "undo edit" || line == "undo last edit" {
            let undo = self
                .undo
                .clone()
                .ok_or("No previous note edit in this session")?;
            return Ok(Some(self.review(
                Action::Edit(undo.clone()),
                format!("Restore {} to {}?", undo.name, undo.after),
            )));
        }
        if let Some(name) = suffix(line, &["read note ", "show note "]) {
            return Ok(card(
                Card::Note,
                tools::read(&self.workspace, Path::new(&tools::note_name(name)?))?,
            ));
        }
        let root = self.store.dir.join("skills");
        if line == "list skills" || line == "show skills" {
            return Ok(card(Card::Skill, tools::list(&root, Path::new(""))?));
        }
        if let Some(text) = suffix(line, &["use skill ", "run skill ", "show skill "]) {
            let (name, goal) = text
                .split_once(" to ")
                .unwrap_or((text, "Describe the workflow and what it needs."));
            let b = Bundle::load(&root, name)?;
            if line.starts_with("show ") {
                return Ok(card(Card::Skill, clip(&b.content, tools::OUTPUT)));
            }
            if b.content.len() > 2600 {
                return Err(
                    "Skill exceeds this model's local context limit. Split it first.".into(),
                );
            }
            if self.profile().skill_pins.get(&b.name) != Some(&b.hash) {
                let msg = format!(
                    "Review {name}, {} text files, revision {}. Use it as local guidance for {goal}?",
                    b.files,
                    &b.hash[..8]
                );
                return Ok(Some(
                    self.review(Action::Skill(b.name, b.hash, goal.into()), msg),
                ));
            }
            return self.new_job(goal, Role::Agent, None, b.content).map(Some);
        }
        Ok(None)
    }
    pub fn hear(&mut self, raw: &str) -> Reply {
        let line = normal(raw);
        let reply = self.route(&line, raw).unwrap_or_else(Reply::error);
        if !reply.text.is_empty()
            && !matches!(reply.card, Card::Approval | Card::Credential | Card::Error)
            && !matches!(
                line.as_str(),
                "read more" | "continue reading" | "repeat that" | "say that again"
            )
        {
            self.last_reply = reply.text.clone();
            self.last_page = page_end(&reply);
        }
        reply
    }
    fn route(&mut self, mut line: &str, raw: &str) -> Result<Reply> {
        if line.is_empty() {
            return Ok(Reply::quiet());
        }
        if raw.len() > 4096 {
            return Err("Please use a shorter phrase.".into());
        }
        if self.input_off {
            return Ok(Reply::quiet());
        }
        if matches!(line, "emergency stop" | "stop everything" | "force stop") {
            return Ok(self.hard_stop());
        }
        if matches!(line, "mute" | "stop listening" | "mute yourself") {
            self.dictating = false;
            self.muted = false;
            return Ok(self.toggle());
        }
        if self.dictating && !self.muted {
            if matches!(
                line,
                "stop transcription" | "stop dictation" | "stop typing" | "end dictation"
            ) {
                self.dictating = false;
                return Ok(Reply::new(Card::Voice, "Dictation stopped."));
            }
            self.desktop.dictate(raw)?;
            self.last_dictation = clip(
                &format!("{} {}", self.last_dictation, raw.trim())
                    .trim()
                    .to_string(),
                tools::OUTPUT,
            );
            return Ok(Reply::silent(Card::Voice, "Typing"));
        }
        if matches!(
            line,
            "unmute" | "start listening" | "resume listening" | "listen again"
        ) {
            self.muted = true;
            self.awake = true;
            return Ok(self.toggle());
        }
        if matches!(
            line,
            "start dictation" | "start transcription" | "begin dictation" | "begin transcription"
        ) {
            self.desktop.begin_dictation()?;
            self.awake = true;
            self.muted = false;
            self.dictating = true;
            self.pending = None;
            self.last_dictation.clear();
            return Ok(Reply::silent(Card::Voice, "Dictating"));
        }
        if self.muted {
            return Ok(Reply::quiet());
        }
        let wake = self.profile().wake.clone();
        if let Some(wake) = wake {
            if line == wake {
                self.awake = true;
                return Ok(Reply::new(Card::Voice, "Listening."));
            }
            if let Some(rest) = line.strip_prefix(&wake).and_then(|s| s.strip_prefix(' ')) {
                self.awake = true;
                line = rest
            }
            if !self.awake {
                return Ok(Reply::quiet());
            }
        }
        if [
            "my api key is ",
            "my password is ",
            "bearer ",
            "sk-",
            "api key is ",
            "ghp_",
        ]
        .iter()
        .any(|s| line.contains(s))
        {
            return Ok(Reply::new(
                Card::Credential,
                "Please keep credentials out of speech.",
            ));
        }
        if matches!(
            line,
            "stop" | "stop that" | "cancel everything" | "stop all tasks"
        ) {
            return Ok(self.hard_stop());
        }
        if line == "stop talking" || line == "be quiet" {
            self.bump_speech();
            return Ok(Reply::quiet());
        }
        if matches!(line, "cancel" | "never mind" | "nevermind" | "deny" | "no")
            && self.pending.take().is_some()
        {
            return Ok(Reply::new(Card::Approval, "Cancelled."));
        }
        if line.starts_with("confirm ") || matches!(line, "approve" | "confirm" | "yes") {
            return self.confirm(line);
        }
        if self.pending.is_some() {
            self.pending = None;
        }
        if matches!(
            line,
            "quit burnos" | "quit burn os" | "exit burnos" | "exit burn os"
        ) {
            self.quit = true;
            return Ok(self.hard_stop());
        }
        if matches!(
            line,
            "what can i say" | "help" | "show commands" | "show help"
        ) {
            return Ok(Reply::new(
                Card::Welcome,
                "Try open a terminal, start a subagent to list files, remember that, open settings, read note, start dictation, or what are you working on. Say stop at any time.",
            ));
        }
        if matches!(line, "repeat that" | "say that again") {
            return Ok(Reply::new(Card::Caption, self.last_reply.clone()));
        }
        if matches!(line, "read more" | "continue reading") {
            let more = &self.last_reply[self.last_reply.floor_char_boundary(self.last_page)..];
            if more.is_empty() {
                return Ok(Reply::new(Card::Caption, "That's everything."));
            }
            let reply = Reply::new(Card::Caption, more);
            self.last_page += page_end(&reply);
            return Ok(reply);
        }
        if matches!(line, "hide that" | "dismiss" | "close settings") {
            return Ok(Reply::quiet());
        }
        if matches!(
            line,
            "read that back" | "read the last transcription back" | "read back my dictation"
        ) {
            return Ok(Reply::new(
                Card::Voice,
                if self.last_dictation.is_empty() {
                    "Nothing dictated this session.".into()
                } else {
                    self.last_dictation.clone()
                },
            ));
        }
        if let Some(r) = self.settings(line)? {
            return Ok(r);
        }
        if let Some(r) = self.records(line, raw)? {
            return Ok(r);
        }
        let task_line = match line {
            "pick up where we left off" | "resume" | "resume last task" => "resume task",
            "read the result back" => "read the result",
            other => other,
        };
        if let Some(r) = self.tasks(task_line)? {
            return Ok(r);
        }
        if line.contains("terminal")
            || matches!(
                line,
                "list files"
                    | "list the files"
                    | "ls"
                    | "show files"
                    | "dir"
                    | "where am i"
                    | "pwd"
                    | "current directory"
                    | "read the output"
                    | "show output"
                    | "read output"
                    | "run tests"
                    | "run the tests"
                    | "check the build"
                    | "build the project"
                    | "show changes"
            )
            || suffix(
                line,
                &[
                    "git ",
                    "cargo ",
                    "rustc ",
                    "run program ",
                    "cd ",
                    "open folder ",
                    "change directory to ",
                    "change folder to ",
                    "read file ",
                    "show file ",
                    "cat ",
                    "search files for ",
                    "find in files ",
                    "search workspace for ",
                ],
            )
            .is_some()
        {
            return self.terminal(line);
        }
        if matches!(
            line,
            "what is on screen"
                | "whats on screen"
                | "read the screen"
                | "what app is open"
                | "show controls"
        ) {
            return Ok(Reply::new(Card::Desktop, self.desktop.describe()?));
        }
        if let Some(cmd) = crate::desktop::Command::parse(line, raw) {
            let proposal = self.desktop.propose(cmd)?;
            if self.desktop.preview_only {
                return Ok(Reply::new(
                    Card::Desktop,
                    format!("Preview only. {}", proposal.summary()),
                ));
            }
            if proposal.needs_review() {
                let msg = proposal.summary();
                return Ok(self.review(Action::Desktop(proposal), msg));
            }
            return Ok(Reply::new(Card::Desktop, self.desktop.perform(&proposal)?));
        }
        self.new_job(line, Role::Talk, None, self.context())
    }
}
fn suffix<'a>(s: &'a str, options: &[&str]) -> Option<&'a str> {
    options
        .iter()
        .find_map(|p| s.strip_prefix(p))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
fn page_end(reply: &Reply) -> usize {
    let len = if reply.text == reply.spoken {
        reply.spoken.len()
    } else {
        reply.spoken.trim_end_matches('…').len()
    };
    reply.text.floor_char_boundary(len.min(reply.text.len()))
}
fn amount(s: &str) -> Option<u64> {
    number(s).or(match s {
        "thirty" => Some(30),
        "forty" => Some(40),
        "fifty" => Some(50),
        "sixty" => Some(60),
        "seventy" => Some(70),
        "eighty" => Some(80),
        "ninety" => Some(90),
        "one hundred" => Some(100),
        _ => None,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Backend, Command, Desktop, Proposal, Target},
        store::fixture,
    };
    use std::{cell::RefCell, fs, rc::Rc};
    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Vec<String>>>, Rc<RefCell<u32>>);
    impl Backend for Fake {
        fn focus(&mut self) -> Result<Target> {
            Ok(Target {
                pid: *self.1.borrow() as i32,
                window: "Editor".into(),
                focus: "Text".into(),
                editable: true,
                secure: false,
            })
        }
        fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
            Ok(vec!["Find".into(), "OK".into(), "OK".into()])
        }
        fn dispatch(&mut self, p: &Proposal) -> Result<String> {
            self.0.borrow_mut().push(match &p.command {
                Command::Type(t) => t.clone(),
                other => format!("{other:?}"),
            });
            Ok("Dispatched".into())
        }
    }
    fn open(dir: &Path, fake: Fake) -> Harness {
        Harness::open(dir, dir.join("absent"), None, Desktop::new(fake, false)).unwrap()
    }
    fn run(f: impl FnOnce(&mut Harness, Fake)) {
        let dir = fixture();
        let fake = Fake::default();
        let mut h = open(&dir, fake.clone());
        f(&mut h, fake);
        drop(h);
        fs::remove_dir_all(dir).unwrap()
    }
    fn wait(h: &mut Harness) {
        let start = Instant::now();
        while h.busy() {
            h.poll();
            assert!(start.elapsed() < Duration::from_secs(6));
            std::thread::sleep(Duration::from_millis(2))
        }
    }
    #[test]
    fn dictation_is_literal_and_muted_input_is_discarded() {
        run(|h, f| {
            h.hear("start transcription");
            for s in ["Open settings", "stop task one", "remember that x"] {
                h.hear(s);
            }
            assert_eq!(f.0.borrow().len(), 3);
            assert!(h.profile().facts.is_empty());
            h.toggle();
            h.hear("this should never be typed");
            assert_eq!(f.0.borrow().len(), 3);
            h.toggle();
            h.hear("typing resumed");
            assert_eq!(f.0.borrow().len(), 4);
            h.hear("mute");
            h.hear("unmute");
            assert!(!h.dictating);
            h.hear("do not start dictation");
            assert!(!h.dictating);
        })
    }
    #[test]
    fn approval_consumed_once_and_bound_to_target() {
        run(|h, f| {
            assert_eq!(h.hear("click OK").card, Card::Error);
            assert_eq!(h.hear("click Find").card, Card::Approval);
            let token = h.pending.as_ref().unwrap().words.clone();
            *f.1.borrow_mut() = 2;
            assert_eq!(h.hear(&token).card, Card::Error);
            assert!(f.0.borrow().is_empty());
            h.hear("click Find");
            let token = h.pending.as_ref().unwrap().words.clone();
            assert_eq!(h.hear(&token).card, Card::Desktop);
            h.hear(&token);
            assert_eq!(f.0.borrow().len(), 1);
            h.hear("type hello");
            h.pending.as_mut().unwrap().expires = Instant::now() - Duration::from_secs(1);
            let token = h.pending.as_ref().unwrap().words.clone();
            h.hear(&token);
            assert_eq!(f.0.borrow().len(), 1)
        })
    }
    #[test]
    fn wake_gate_and_no_model_needed_for_settings() {
        run(|h, _| {
            h.hear("set wake word to Aurora");
            h.hear("go to sleep");
            h.hear("Remember that this is a test.");
            assert!(h.profile().facts.is_empty());
            h.hear("Aurora, open settings");
            assert!(h.awake);
            assert_eq!(h.hear("set volume to fifty").card, Card::Volume);
            assert_eq!(h.profile().volume, 50);
            assert_eq!(h.hear("my api key is fictional").card, Card::Credential);
            assert!(h.profile().jobs.is_empty())
        })
    }
    #[test]
    fn cancellation_and_steering_reject_stale_results() {
        run(|h, _| {
            h.hear("start a subagent to list files");
            assert!(h.busy());
            h.hear("tell task one to count files");
            let stale = Event::Done {
                id: 1,
                run: 1,
                success: true,
                answer: "stale".into(),
                trace: vec![],
            };
            assert!(h.apply_event(stale).unwrap().is_none());
            wait(h);
            assert!(h.hear("read task one").text.contains("0 visible files"));
            h.hear("start a subagent to count files");
            h.hear("stop task two");
            wait(h);
            h.poll();
            assert_eq!(h.profile().jobs[1].status, Status::Cancelled);
            h.hear("pick up where we left off");
            wait(h);
            assert_eq!(h.profile().jobs[1].status, Status::Finished);
            h.hear("start an agent to count files");
            h.hard_stop();
            h.poll();
            assert!(!h.busy());
            assert_eq!(h.profile().jobs[2].status, Status::Cancelled);
        })
    }
    #[test]
    fn terminal_and_agent_voice_loop() {
        run(|h, _| {
            h.hear("Open a terminal.");
            h.hear("open another terminal");
            h.hear("new terminal");
            h.hear("switch to terminal one");
            assert_eq!(h.profile().current, Some(1));
            assert_eq!(
                h.hear("write note sample saying Two red balloons").card,
                Card::Approval
            );
            assert!(!h.workspace.join("sample.md").exists());
            let words = h.pending.as_ref().unwrap().words.clone();
            h.hear(&words);
            assert_eq!(h.hear("read note sample").text, "Two red balloons");
            assert!(h.hear("list files").text.contains("sample.md"));
            h.hear("start a subagent to find balloons");
            wait(h);
            assert!(h.hear("read the result").text.contains("balloons"));
            assert_eq!(h.hear("run the tests").card, Card::Approval);
            h.hear("cancel");
            assert!(!h.busy());
            assert_eq!(h.hear("rustc --version").card, Card::Approval);
            let words = h.pending.as_ref().unwrap().words.clone();
            h.hear(&words);
            wait(h);
            assert!(h.hear("read the output").text.contains("rustc"));
        })
    }
    #[test]
    fn restart_isolation_and_erasure() {
        let dir = fixture();
        let other = fixture();
        let mut h = open(&dir, Fake::default());
        h.hear("remember that Aurora is a workshop");
        h.hear("start a subagent to list files");
        drop(h);
        let mut h = open(&dir, Fake::default());
        assert_eq!(h.profile().jobs[0].status, Status::Paused);
        assert_eq!(h.profile().facts[0].source, "explicit user request");
        assert!(h.hear("recall aurora").text.contains("workshop"));
        let mut alt = open(&other, Fake::default());
        assert!(!alt.hear("recall aurora").text.contains("workshop"));
        drop(alt);
        h.hear("forget aurora");
        let key = h.pending.as_ref().unwrap().words.clone();
        h.hear(&key);
        drop(h);
        let h = open(&dir, Fake::default());
        assert!(h.profile().facts.is_empty());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(other).unwrap();
    }
}
