//! Voice operations bind to the application task ledger. A transcript from
//! chat is never an agent handle, even when the displayed numbers overlap.
use super::*;

mod board;
mod goals;
mod results;
pub(super) use board::Board;
use goals::Launch;

#[derive(Clone, Copy)]
enum Target<'a> {
    Latest { agent: bool },
    Number { id: u64, agent: bool },
    Goal { phrase: &'a str, agent: bool },
    Position { pos: &'a str, agent: bool },
}

fn target(object: &str) -> Result<Option<Target<'_>>> {
    let object = object.strip_prefix("the ").unwrap_or(object);
    if matches!(
        object,
        "it" | "that" | "task" | "result" | "last task" | "last result" | "work"
    ) {
        return Ok(Some(Target::Latest { agent: false }));
    }
    if matches!(object, "agent" | "subagent" | "sub agent" | "last agent") {
        return Ok(Some(Target::Latest { agent: true }));
    }
    let object = suffix(
        object,
        &["result of ", "result for ", "evidence for ", "output for "],
    )
    .unwrap_or(object);
    for name in ["task", "agent", "subagent", "sub agent"] {
        if let Some(n) = object.strip_prefix(name).and_then(|r| r.strip_prefix(' ')) {
            if let Some(phrase) = suffix(n, &["working on ", "about ", "called "]) {
                if phrase.len() > 140 || !phrase.chars().any(char::is_alphanumeric) {
                    return Err("Say a short phrase from the goal or its task number.".into());
                }
                return Ok(Some(Target::Goal {
                    phrase,
                    agent: name != "task",
                }));
            }
            let id = number(n).ok_or("Say the task number, or say show agents.")?;
            return Ok(Some(Target::Number {
                id,
                agent: name != "task",
            }));
        }
    }
    let (pos, noun) = object.split_once(' ').unwrap_or((object, ""));
    if matches!(
        noun,
        "task" | "agent" | "subagent" | "sub agent" | "one" | ""
    ) && matches!(
        pos,
        "first" | "second" | "third" | "fourth" | "1st" | "2nd" | "3rd" | "4th" | "other"
    ) {
        return Ok(Some(Target::Position {
            pos,
            agent: !matches!(noun, "task"),
        }));
    }
    Ok(None)
}

fn command(line: &str) -> Option<(&str, &str)> {
    if let Some(obj) = suffix(
        line,
        &[
            "show token usage for ",
            "show context for ",
            "show usage for ",
            "read usage for ",
            "how many tokens did ",
        ],
    ) {
        let obj = if line.starts_with("how many tokens did ") {
            obj.strip_suffix(" use")?
        } else {
            obj
        };
        return Some(("usage", obj));
    }
    if let Some(obj) = suffix(line, &["show ", "read ", "check "])
        && let Some(name) = [
            " token usage",
            " context window",
            " usage",
            " context",
            " tokens",
        ]
        .iter()
        .find_map(|end| obj.strip_suffix(end))
    {
        return Some(("usage", name));
    }
    if let Some(obj) = line.strip_prefix("what did ").and_then(|s| {
        s.strip_suffix(" find")
            .or_else(|| s.strip_suffix(" say"))
            .or_else(|| s.strip_suffix(" return"))
    }) {
        return Some(("read", obj));
    }
    if let Some(obj) = suffix(
        line,
        &[
            "show the evidence for ",
            "read the evidence for ",
            "show evidence for ",
        ],
    ) {
        return Some(("review", obj));
    }
    let (action, object) = line.split_once(' ')?;
    match action {
        // This recognizer variant can only read. Never infer stop from it.
        "rid" => Some(("read", object)),
        "stop" | "cancel" | "pause" | "resume" | "read" | "show" | "retry" | "continue"
        | "review" => Some((action, object)),
        _ => None,
    }
}


impl Harness {
    pub(super) fn remember_job_workflow(&mut self, id: u64) {
        if self.job_workflows.contains_key(&id) {
            return;
        }
        if let Some(engine) = ledger_workflow(id) {
            self.job_workflows.insert(id, engine);
        }
    }

    pub(super) fn sync_job_workflows(&mut self) {
        let ids: Vec<u64> = self.data().jobs.iter().map(|job| job.id).collect();
        for id in ids {
            self.remember_job_workflow(id);
            let _ = self.job_workflows.get(&id).map(|engine| engine.status_report());
        }
    }
}


fn evidence_snapshot(
    id: u64,
    evidence_supports_expected: bool,
    after: bool,
) -> Option<crate::orchestration::Snapshot> {
    use crate::orchestration::{
        AppContext, AppId, ControlId, ControlState, LabelId, ProcessId, Snapshot, SnapshotId,
        Surface, WindowId,
    };
    let number = std::num::NonZeroU64::new(id.max(1))?;
    let one = std::num::NonZeroU64::new(1)?;
    let observed = after && evidence_supports_expected;
    Some(Snapshot {
        id: SnapshotId(number),
        captured_ms: if after { 1 } else { 0 },
        surface: Surface::App(AppContext {
            app: AppId(one),
            process: ProcessId(one),
            window: WindowId(one),
        }),
        active: None,
        revision: if after && evidence_supports_expected { 1 } else { 0 },
        slot_ready: observed.then_some(crate::orchestration::SlotId(one)),
        controls: vec![ControlState {
            control: ControlId(one),
            label: LabelId(one),
            role: crate::orchestration::Role::Other,
            enabled: true,
            focused: observed,
            checked: None,
            value_matches: None,
        }],
    })
}

fn evidence_reports_failure(evidence: &[String]) -> bool {
    evidence.iter().any(|line| {
        let text = line.to_ascii_lowercase();
        text.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| {
            matches!(word, "failed" | "failure" | "error" | "errors" | "denied" | "timeout")
        }) || text.contains("couldn't")
            || text.contains("could not")
            || text.contains("unable to")
    })
}

fn goal_terms(goal: &str) -> Vec<String> {
    const SKIP: &[&str] = &[
        "a", "an", "the", "to", "of", "and", "or", "for", "in", "on", "at", "by", "with",
        "from", "my", "me", "please", "review", "check", "show", "read", "open", "list",
        "find", "do", "make", "run", "start", "task",
    ];
    goal.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() > 1 && !SKIP.contains(word))
        .map(str::to_owned)
        .collect()
}

fn expand_contracted_negations(text: &str) -> String {
    let mut text = text.replace(['\u{2019}', '\u{2018}', '\u{02bc}'], "'");
    for contraction in [
        "didn't", "wasn't", "weren't", "isn't", "hasn't", "haven't", "hadn't",
        "doesn't", "don't", "won't", "can't", "aren't", "shouldn't", "wouldn't",
        "mustn't", "couldn't", "needn't", "mightn't", "shan't", "ain't",
        "oughtn't", "daren't", "mayn't",
    ] {
        text = text.replace(contraction, " not ");
    }
    text.replace("cannot", " not ")
}

fn evidence_shows_expected_result(goal: &str, result: &str, evidence: &[String]) -> bool {
    if evidence.is_empty() || evidence_reports_failure(evidence) {
        return false;
    }
    let recorded = expand_contracted_negations(&evidence.join(" ").to_ascii_lowercase());
    let mut terms = goal_terms(goal);
    if terms.is_empty() {
        terms = goal_terms(result);
    }
    if terms.is_empty() {
        return false;
    }
    let words: Vec<&str> = recorded
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    terms.iter().any(|term| {
        words.iter().enumerate().any(|(index, word)| {
            if *word != term.as_str() && !word.contains(term) {
                return false;
            }
            let start = index.saturating_sub(4);
            let end = (index + 5).min(words.len());
            !words[start..end]
                .iter()
                .any(|near| matches!(*near, "not" | "never" | "no" | "unchanged"))
        })
    })
}

fn job_evidence_verified(id: u64, goal: &str, result: &str, evidence: &[String]) -> bool {
    let supports = evidence_shows_expected_result(goal, result, evidence);
    let Some(before) = evidence_snapshot(id, supports, false) else {
        return false;
    };
    let Some(after) = evidence_snapshot(id, supports, true) else {
        return false;
    };
    let diff = crate::orchestration::diff_snapshots(&before, &after);
    let focused = diff.changed_controls.iter().any(|delta| delta.focused_changed);
    diff.has_observable_change() && focused && diff.slot_ready_changed.is_some()
}

fn ledger_workflow(id: u64) -> Option<crate::orchestration::WorkflowEngine> {
    use crate::orchestration::{
        Action, AppContext, AppId, Delivery, ExecutionBounds, Expectation, OwnerId, Precondition,
        ProcessId, RecoveryPolicy, Scope, Target, UtteranceId, WindowId, WorkflowEngine,
        WorkflowId, WorkflowIntent, WorkflowPlan, WorkflowStep,
    };
    let number = std::num::NonZeroU64::new(id)?;
    let one = std::num::NonZeroU64::new(1)?;
    let app = AppContext {
        app: AppId(one),
        process: ProcessId(one),
        window: WindowId(one),
    };
    let plan = WorkflowPlan {
        intent: WorkflowIntent {
            scope: Scope {
                owner: OwnerId(one),
                workflow: WorkflowId(number),
                generation: 1,
            },
            utterance: UtteranceId(number),
        },
        bounds: ExecutionBounds::default(),
        steps: vec![WorkflowStep {
            action: Action::Observe(Target::App(app)),
            delivery: Delivery::Background,
            require: Precondition::InScope,
            expect: Expectation::Changed,
            recovery: RecoveryPolicy::Reobserve,
        }],
    };
    WorkflowEngine::start(plan, 0).ok()
}

impl Harness {
    fn launch_agent(&mut self, goal: &str, local: bool) -> Result<Reply> {
        if local {
            self.new_job(goal, Role::Agent, None, String::new())
        } else {
            self.voice_job(goal, Role::Agent)
        }
    }

    fn launch_pair(&mut self, goals: [String; 2], local: bool) -> Result<Reply> {
        self.start_pair(&goals, |h, i| h.launch_agent(&goals[i], local))
    }
    pub(super) fn start_pair(
        &mut self,
        goals: &[String; 2],
        launch: impl Fn(&mut Self, usize) -> Result<Reply>,
    ) -> Result<Reply> {
        if self
            .running
            .len()
            .saturating_sub(usize::from(self.talking()))
            > 2
        {
            return Err("I need room for two agents. Say show running agents.".into());
        }
        let p = self.profile();
        let first = p.next_id;
        if first.checked_add(2).is_none() || !p.can_add_jobs(2) {
            return Err("I don't have space for two tasks. No agents started.".into());
        }
        if goals.iter().any(|g| {
            g.trim().is_empty() || g.len() > 4096 || sensitive(g) || self.providers.contains_key(g)
        }) {
            return Err("Give each agent a short goal without credentials.".into());
        }
        launch(self, 0)?;
        if let Err(e) = launch(self, 1) {
            self.task_board = None;
            return Err(
                format!("Task {first} started. I couldn't start the second agent. {e}").into(),
            );
        }
        let mut cloud = false;
        for j in self
            .data()
            .jobs
            .iter_mut()
            .filter(|j| j.id == first || j.id == first + 1)
        {
            j.batch = Some(first);
            cloud |= j.provider.is_some();
        }
        self.store.save()?;
        let mut r = self.open_tasks(true, false, Some(first))?;
        let label = if cloud {
            " with cloud access"
        } else {
            " locally"
        };
        r.spoken = format!("Started tasks {first} and {}{label}.", first + 1);
        r.text = format!("{}\n{}", r.spoken, r.text);
        Ok(r)
    }

    // Resolve the audible task before dismissing its review. Once a review
    // closes, filtering for running jobs could select an unrelated worker.
    pub(super) fn stop_reviewed_task(&mut self, line: &str) -> Result<Option<Reply>> {
        let Some(owner) = self.pending.as_ref().and_then(|p| p.owner) else {
            return Ok(None);
        };
        let Some((verb @ ("pause" | "stop" | "cancel"), object)) = command(commands::polite(line))
        else {
            return Ok(None);
        };
        let Some(selection) = target(object)? else {
            return Ok(None);
        };
        let id = match selection {
            Target::Latest { .. } => owner.0,
            other => self.resolve_task(other, verb)?.id,
        };
        if id != owner.0 {
            return Ok(None);
        }
        let job = self.select(Some(id), false)?;
        if job.run != owner.1 || job.role != Role::Agent || job.status != Status::Review {
            self.dismiss_review()?;
            return Err("The task changed. Say show tasks.".into());
        }
        let (status, reason) = if verb == "pause" {
            (
                Status::Paused,
                "Paused before approval. Resume for a fresh review.",
            )
        } else {
            (
                Status::Cancelled,
                "Cancelled before approval. Nothing was run.",
            )
        };
        self.close_review(status, reason)?;
        self.picked(id);
        Ok(Some(Reply::new(Card::Task, format!("Task {id}. {reason}"))))
    }

    fn resolve_task(&self, t: Target<'_>, action: &str) -> Result<&Job> {
        let (id, agent) = match t {
            Target::Number { id, agent } => (id, agent),
            Target::Goal { phrase, agent } => {
                // Search only user-visible goals. A matching result, transcript
                // or substring of a different word cannot redirect a command.
                let mut matches = self
                    .profile()
                    .jobs
                    .iter()
                    .filter(|j| j.role != Role::Talk && (!agent || j.role == Role::Agent))
                    .filter(|j| {
                        let goal = normal(&j.goal);
                        goal.match_indices(phrase).any(|(at, _)| {
                            (at == 0 || goal[..at].ends_with(' '))
                                && (at + phrase.len() == goal.len()
                                    || goal[at + phrase.len()..].starts_with(' '))
                        })
                    });
                let item = matches
                    .next()
                    .ok_or("No matching task goal. Say the task number.")?;
                if matches.next().is_some() {
                    return Err("Which task? More than one goal matches. Say its number.".into());
                }
                (item.id, agent)
            }
            Target::Position { pos, agent } => (self.locate_row(pos, agent)?, agent),
            Target::Latest { agent } => {
                let changing = matches!(action, "stop" | "cancel" | "pause" | "steer");
                let resuming = matches!(action, "resume" | "retry" | "continue");
                let mut it = self
                    .profile()
                    .jobs
                    .iter()
                    .rev()
                    .filter(|j| j.role != Role::Talk && (!agent || j.role == Role::Agent))
                    .filter(|j| !changing || j.status == Status::Running)
                    .filter(|j| {
                        !resuming
                            || (j.role == Role::Agent
                                && matches!(
                                    j.status,
                                    Status::Paused | Status::Cancelled | Status::Failed
                                ))
                    });
                let first = it.next().ok_or(if resuming {
                    "No interrupted task to retry."
                } else if changing {
                    "Nothing is running."
                } else {
                    "There are no matching tasks yet."
                })?;
                if resuming && it.next().is_some() {
                    if Self::needs_clear_goal(first) {
                        return Err("Which task? Say its number or give me a clear goal.".into());
                    }
                    return Err("Which task? Say resume task and its number.".into());
                }
                if changing && it.next().is_some() {
                    return Err("Which task? Say list tasks, then use its number.".into());
                }
                (first.id, agent)
            }
        };
        let job = self.select(Some(id), false)?;
        if job.role == Role::Talk || agent && job.role != Role::Agent {
            return Err("That number doesn't identify a matching task. Say show agents.".into());
        }
        Ok(job)
    }

    pub(super) fn task_action(&mut self, id: u64, action: &str) -> Result<Reply> {
        let job = self.select(Some(id), false)?;
        match action {
            "usage" => Ok(self.task_usage(job)),
            "stop" | "pause" | "cancel" => {
                let pause = action == "pause";
                let terminal = job.role == Role::Terminal;
                if !(pause && job.status == Status::Paused) {
                    self.cancel(id, pause)?;
                }
                let state = if pause && !terminal {
                    "Paused."
                } else {
                    "Stop requested."
                };
                Ok(Reply::new(Card::Task, format!("Task {id}. {state}")))
            }
            "read" | "show" | "review" => {
                if job.role == Role::Terminal && job.status == Status::Running && action != "review"
                {
                    return if action == "read" {
                        self.running_output(job, true)
                    } else {
                        self.watched(job)
                    };
                }
                let data = if job.status == Status::Paused
                    && Self::needs_clear_goal(job)
                    && action != "review"
                {
                    "Please say what you want me to do.".into()
                } else if action == "review" {
                    if job.evidence.is_empty() {
                        "No evidence recorded yet.".to_owned()
                    } else {
                        job.evidence.join(". ")
                    }
                } else {
                    job.result.clone()
                };
                Ok(Reply::new(
                    Card::Task,
                    format!("{} {data}", Self::describe_job(job)),
                ))
            }
            _ => {
                if board::active(&job.status) {
                    return Err("The task is still active. Say show tasks.".into());
                }
                if job.status == Status::Finished {
                    return Err(format!(
                        "Task {id} finished. Its approval ended. Start a new task to run it again."
                    )
                    .into());
                }
                if job.status == Status::Unconfirmed {
                    return Err(
                        "The previous outcome is uncertain. Check it before starting a new task."
                            .into(),
                    );
                }
                if Self::needs_clear_goal(job) {
                    return Ok(Reply::new(
                        Card::Task,
                        format!(
                            "I didn't restart task {id}. I need a clear goal. What would you like me to do?"
                        ),
                    ));
                }
                if let Some(skill) = job.skill.clone() {
                    return self.review_saved_skill(skill, &job.goal.clone());
                }
                let mut next = job.clone();
                next.parent = None;
                self.start(next, None, String::new())
            }
        }
    }

    pub(super) fn tasks(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let polite = commands::polite(line);
        let agents = ["agents", "subagents", "sub agents"];
        if let Some(list) = suffix(polite, &["show ", "list ", "show me "]) {
            let list = suffix(list, &["my ", "the ", "all "]).unwrap_or(list);
            let rest = suffix(list, &["running ", "active "]);
            let what = rest.unwrap_or(list);
            // Parakeet occasionally trims the final /ks/ cluster on "show tasks"
            // to "show tas" or "show tass". Keep this read-only list match narrow.
            let is_tasks = matches!(what, "tasks" | "tas" | "tass");
            if is_tasks || agents.contains(&what) {
                return self
                    .open_tasks(!is_tasks, rest.is_some(), None)
                    .map(Some);
            }
        }
        if matches!(
            polite,
            "start a new task"
                | "start a task"
                | "start task"
                | "new task"
                | "create a task"
                | "create a new task"
                | "start an agent"
                | "start a new agent"
                | "start a local agent"
                | "start a subagent"
                | "start a sub agent"
                | "new agent"
        ) {
            return Ok(Some(Reply::new(
                Card::Task,
                "What would you like the task to do?",
            )));
        }
        match polite {
            "what are you working on" | "task status" | "what are you doing" | "status"
            | "what tasks are running" | "what are my active tasks" => {
                return self.open_tasks(false, true, None).map(Some);
            }
            "what are my tasks" | "what are the tasks" | "what tasks do i have" => {
                return self.open_tasks(false, false, None).map(Some);
            }
            "more tasks" | "show more tasks" | "more agents" | "show more agents"
            | "next tasks" | "next agents" => return self.page_tasks(Some(true)).map(Some),
            "previous tasks" | "previous agents" => return self.page_tasks(Some(false)).map(Some),
            "compare their results"
            | "compare the two results"
            | "read both results"
            | "read both agents" => return self.compare_agents().map(Some),
            _ => {}
        }
        if let Some(request) = goals::launch(line, raw)? {
            return match request {
                Launch::One { goal, local } => {
                    self.task_board = None;
                    let line = normal(&goal);
                    // A direct request for a private skill stays on-device, even
                    // when the default agent would otherwise be hosted.
                    if (line.starts_with("run my ") || line.starts_with("use my "))
                        && line.ends_with(" skill")
                        || line.starts_with("use saved skill ")
                        || line.starts_with("run saved skill ")
                    {
                        return self.saved_skill_command(&line, &goal);
                    }
                    if let Some(r) = self.discover_skills(&goal, local) {
                        return Ok(Some(r));
                    }
                    let r = self.launch_agent(&goal, local)?;
                    Ok(Some(r))
                }
                Launch::Pair { goals, local } => self.launch_pair(goals, local).map(Some),
            };
        }
        if let Some(r) = self.result_command(polite)? {
            return Ok(Some(r));
        }
        let steering = if let Some(goal) =
            suffix(line, &["do this instead ", "do that instead ", "instead "])
        {
            Some((Target::Latest { agent: true }, goal))
        } else if let Some(s) = suffix(line, &["tell ", "steer ", "redirect ", "ask "])
            && let Some((who, goal)) = s.split_once(" to ")
            && let Some(t) = target(who)?
        {
            Some((t, goal))
        } else {
            None
        };
        if let Some((selection, goal)) = steering {
            let job = self.resolve_task(selection, "steer")?;
            let id = job.id;
            let goal = recall::spoken_tail(raw, goal);
            let result = if line.starts_with("ask ")
                && matches!(job.status, Status::Finished | Status::Failed)
            {
                self.explain_results(&[id], &goal)?
            } else {
                self.steer(id, &goal)?
            };
            self.picked(id);
            return Ok(Some(result));
        }
        if let Some((action, object)) = command(polite)
            && let Some(t) = target(object)?
        {
            if let Target::Number { id, agent: false } = t
                && !self.profile().jobs.iter().any(|j| j.id == id)
                && self.paperclip_has_task(id)
            {
                return Ok(None);
            }
            let id = self.resolve_task(t, action)?.id;
            let result = self.task_action(id, action)?;
            self.picked(id);
            return Ok(Some(result));
        }
        Ok(None)
    }
    fn steer(&mut self, id: u64, goal: &str) -> Result<Reply> {
        let mut job = self.select(Some(id), true)?.clone();
        if job.role == Role::Terminal {
            return Err("Stop this process before asking for a different command".into());
        }
        if !job.result_inputs.is_empty() {
            return Err("Choose the original task for a new question.".into());
        }
        if job.memory_source.is_some() {
            return Err("Stop the task and choose the memory again to change its goal.".into());
        }
        if job.skill.is_some() {
            return Err("Stop this task, then say use saved skill and give the new goal.".into());
        }
        if job.status == Status::Paused {
            job.parent = None;
        } else {
            self.halt(job.id, true, true)?;
        }
        job.goal = goal.into();
        job.goal_driven = false;
        job.local_read = None;
        job.answers.clear();
        let parent = job.parent;
        let result = self.start(job, None, String::new());
        if let Err(e) = &result
            && let Some(owner) = parent
        {
            self.settle(owner, false, e.to_string())?;
        }
        result
    }
}

#[cfg(test)]
mod tests;
