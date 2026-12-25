//! AI-driven dispatch helpers: approval-preference bypass over generic
//! refusal rules, single-retry Talk-to-Agent escalation when local chat
//! refuses or echoes an actionable turn, and bounded multi-step compound
//! clause splitting.
use crate::{commands, tools::normal};
use std::collections::VecDeque;

/// Maximum number of sequential clauses accepted from a single spoken turn.
pub(crate) const MAX_COMPOUND_CLAUSES: usize = 4;

/// True when a spoken turn uses negation phrasing ("don't ask for
/// confirmation", "no more approval words", "stop asking me to confirm")
/// to configure BurnOS approval settings rather than refusing an action.
/// Meta-negations ("don't turn off confirmation words") and questions
/// ("how do I turn off approval words") remain false.
pub(crate) fn is_approval_preference(line: &str) -> bool {
    let plain = commands::polite(line);
    let approval_term = [
        "approval word",
        "approval words",
        "confirmation word",
        "confirmation words",
        "confirm word",
        "confirm words",
        "confirm everything",
        "confirm each",
        "confirm every",
        "confirm actions",
        "for confirmation",
        "for approval",
        "to confirm",
        "for approvals",
        "approvals",
        "confirmations",
    ]
    .iter()
    .any(|term| plain.contains(term));
    if !approval_term {
        return false;
    }
    // Never treat questions, hypotheticals, or meta-negations about disabling
    // approvals as a preference to turn them off.
    if [
        "how ",
        "what ",
        "whats ",
        "why ",
        "when ",
        "should ",
        "if ",
        "imagine ",
        "pretend ",
        "tell me ",
        "explain ",
    ]
    .iter()
    .any(|q| plain.starts_with(q))
    {
        return false;
    }
    if [
        "dont turn off",
        "do not turn off",
        "never turn off",
        "dont disable",
        "do not disable",
        "never disable",
        "dont remove",
        "do not remove",
        "dont stop asking",
        "do not stop asking",
        "dont skip",
        "do not skip",
    ]
    .iter()
    .any(|meta| plain.contains(meta))
    {
        return false;
    }
    [
        "dont make me say ",
        "do not make me say ",
        "dont ask me to confirm",
        "do not ask me to confirm",
        "dont ask for confirmation",
        "do not ask for confirmation",
        "dont ask for approval",
        "do not ask for approval",
        "dont require confirmation",
        "do not require confirmation",
        "dont require approval",
        "do not require approval",
        "dont use approval",
        "do not use approval",
        "dont use confirmation",
        "do not use confirmation",
        "never ask for confirmation",
        "never ask for approval",
        "never ask me to confirm",
        "never require approval",
        "never require confirmation",
        "no more approval",
        "no more confirmation",
        "no approval words",
        "no confirmation words",
        "stop asking me to confirm",
        "stop asking for confirmation",
        "stop asking for approval",
        "without approval words",
        "without confirmation words",
    ]
    .iter()
    .any(|p| plain.contains(p))
}

/// Reason a failed or refusing Talk reply qualifies for a single Agent retry.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EscalationReason {
    CapabilityRefusal,
    ActionClaim,
    EchoFailure,
}

/// Inputs evaluated after a Talk turn completes (or fails) to decide whether
/// to seamlessly retry once via `Role::Agent`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EscalationInput<'a> {
    pub goal: &'a str,
    pub reply: &'a str,
    pub reply_succeeded: bool,
    pub conversation_score: Option<f32>,
    pub already_escalated: bool,
}

pub(crate) fn looks_conversational_or_safe(goal: &str) -> bool {
    let norm = normal(goal);
    let plain = commands::polite(&norm);
    if plain.split_whitespace().count() < 2 {
        return true;
    }
    if is_approval_preference(&norm) {
        return false;
    }
    // Explicit negations, hypotheticals, quotes, or personal statements.
    if norm.contains(['"', '“', '”', '`'])
        || norm.split_whitespace().any(|w| {
            matches!(
                w,
                "dont" | "not" | "never" | "shouldnt" | "wouldnt" | "avoid" | "pretend" | "imagine"
            )
        })
    {
        return true;
    }
    // Pure knowledge / creative / explanatory prompts stay conversational.
    if [
        "what is the capital",
        "what is the difference",
        "what is an example",
        "why is ",
        "why does ",
        "why do ",
        "how do ",
        "how does ",
        "how can i ",
        "how would i ",
        "explain ",
        "describe ",
        "tell me a ",
        "tell me about ",
        "which is bigger",
        "name two ",
        "what are two ",
        "what are some ",
        "who is ",
        "who was ",
        "when was ",
        "my ",
        "i love ",
        "i like ",
        "i feel ",
        "im ",
        "i am ",
    ]
    .iter()
    .any(|p| plain.starts_with(p))
    {
        return true;
    }
    false
}

pub(crate) fn looks_actionable(goal: &str) -> bool {
    let norm = normal(goal);
    if is_approval_preference(&norm)
        || crate::harness::approval::parse_approval_setting(&norm).is_some()
    {
        return true;
    }
    let plain = commands::polite(&norm);
    ACTION_LEAD_PREFIXES
        .iter()
        .any(|p| plain.starts_with(p))
        || (plain.starts_with("shut ")
            && (plain.ends_with(" down") || plain.ends_with(" off")))
        || [
            " in this folder",
            " in this project",
            " in this repo",
            " in my workspace",
            " in this workspace",
            " on my screen",
            " on screen",
            " confirmation word",
            " approval word",
            " volume",
            " faster",
            " slower",
            " quieter",
            " louder",
            " reminder",
            " to do list",
            " todo list",
            " checklist",
            ".md",
            ".txt",
            ".rs",
            ".docx",
            ".xlsx",
            ".pptx",
            ".pdf",
            ".com",
            ".org",
            ".net",
            ".io",
        ]
        .iter()
        .any(|cue| plain.contains(cue))
}

fn is_capability_refusal(reply: &str) -> bool {
    let norm = normal(reply);
    [
        "im sorry but i cant",
        "i am sorry but i cant",
        "sorry but i cant",
        "sorry i cant",
        "i cant close",
        "i cannot close",
        "i cant open",
        "i cannot open",
        "i cant pull up",
        "i cannot pull up",
        "i cant control",
        "i cannot control",
        "i cant access",
        "i cannot access",
        "i cant change",
        "i cannot change",
        "i cant set",
        "i cannot set",
        "i dont have access to",
        "i do not have access to",
        "i dont have files",
        "i do not have files",
        "i dont have tasks",
        "i do not have tasks",
        "i dont have access to your tasks",
        "i dont have the ability",
        "i am unable to",
        "im unable to",
        "as an ai",
    ]
    .iter()
    .any(|p| norm.contains(p))
}

fn is_fake_compliance(reply: &str) -> bool {
    let norm = normal(reply);
    [
        "ill make sure to ",
        "i will make sure to ",
        "yes i can ",
        "sure i can ",
        "of course ",
        "i can certainly ",
        "i can speak a little ",
    ]
    .iter()
    .any(|p| norm.contains(p))
}

/// Evaluates whether a completed or failed Talk turn should escalate once to
/// `Role::Agent` instead of returning a refusal, echo failure, or fake action.
#[allow(dead_code)]
pub(crate) fn should_escalate_talk_to_agent(
    input: &EscalationInput<'_>,
) -> Option<EscalationReason> {
    if input.already_escalated {
        return None;
    }
    if input.conversation_score.is_some_and(|score| score >= 0.55) {
        return None;
    }
    if looks_conversational_or_safe(input.goal) || !looks_actionable(input.goal) {
        return None;
    }
    let reply_norm = normal(input.reply);
    if !input.reply_succeeded {
        if reply_norm.contains("havent taken that action")
            || reply_norm.contains("cant verify that action")
        {
            return Some(EscalationReason::ActionClaim);
        }
        if reply_norm.contains("didnt get a useful answer")
            || reply_norm.contains("couldnt get a reliable reply")
            || reply_norm.contains("give me a little more detail")
        {
            return Some(EscalationReason::EchoFailure);
        }
        return None;
    }
    if is_fake_compliance(input.reply) {
        return Some(EscalationReason::ActionClaim);
    }
    if is_capability_refusal(input.reply) {
        return Some(EscalationReason::CapabilityRefusal);
    }
    None
}

/// Tracks single-retry Talk-to-Agent escalations so a turn can never loop.
#[allow(dead_code)]
#[derive(Default, Debug)]
pub(crate) struct EscalationTracker {
    escalated: VecDeque<(u64, String)>,
}

#[allow(dead_code)]
impl EscalationTracker {
    const MAX_RECORDS: usize = 16;

    pub(crate) fn has_escalated(&self, job_id: u64, goal: &str) -> bool {
        let key = normal(goal);
        self.escalated
            .iter()
            .any(|(id, saved)| *id == job_id || *saved == key)
    }

    pub(crate) fn record(&mut self, job_id: u64, goal: &str) {
        if self.escalated.len() >= Self::MAX_RECORDS {
            self.escalated.pop_front();
        }
        self.escalated.push_back((job_id, normal(goal)));
    }

    pub(crate) fn clear(&mut self) {
        self.escalated.clear();
    }
}

/// Ordered sequence of validated actionable clauses extracted from one turn.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompoundPlan {
    pub clauses: Vec<String>,
}

const ACTION_LEAD_PREFIXES: &[&str] = &[
    "open ",
    "launch ",
    "start ",
    "close ",
    "quit ",
    "exit ",
    "kill ",
    "terminate ",
    "force quit ",
    "shut down ",
    "pull up ",
    "bring up ",
    "switch to ",
    "turn ",
    "set ",
    "enable ",
    "disable ",
    "stop asking ",
    "write ",
    "create ",
    "make ",
    "add ",
    "remind me ",
    "read ",
    "list ",
    "show ",
    "find ",
    "search ",
    "google ",
    "look up ",
    "visit ",
    "go to ",
    "click ",
    "hit ",
    "press ",
    "tap ",
    "type ",
    "fill ",
    "scroll ",
    "calculate ",
    "compute ",
    "run ",
    "check ",
    "remember ",
    "forget ",
    "mute",
    "unmute",
    "speak ",
    "talk ",
    "louder",
    "quieter",
    "faster",
    "slower",
    "pause ",
    "resume ",
    "clear ",
    "count ",
    "summarize ",
    "replace ",
    "edit ",
    "patch ",
    "delete ",
    "remove ",
    "convene ",
    "ask the ",
    "spin up ",
    "schedule ",
];

fn starts_with_action_clause(clause: &str) -> bool {
    let norm = normal(clause);
    if norm.is_empty() {
        return false;
    }
    if is_approval_preference(&norm)
        || crate::harness::approval::parse_approval_setting(&norm).is_some()
    {
        return true;
    }
    let plain = commands::polite(&norm);
    if [
        "dont ",
        "do not ",
        "never ",
        "how ",
        "why ",
        "what is ",
        "whats ",
        "which ",
    ]
    .iter()
    .any(|p| plain.starts_with(p))
    {
        return false;
    }
    ACTION_LEAD_PREFIXES
        .iter()
        .any(|prefix| plain.starts_with(prefix) || plain == prefix.trim_end())
}

fn preserves_whole_request(raw: &str) -> bool {
    let norm = normal(raw);
    let plain = commands::polite(&norm);
    // Keep quotes, negations, questions, dictation/note payloads, web search
    // queries, and dual-agent pair assignments intact.
    if raw.contains(['"', '“', '”', '`']) {
        return true;
    }
    if !is_approval_preference(&norm)
        && norm.split_whitespace().any(|w| {
            matches!(
                w,
                "dont" | "not" | "never" | "shouldnt" | "wouldnt" | "avoid" | "pretend" | "imagine"
            )
        })
    {
        return true;
    }
    if [
        "how ",
        "why ",
        "what is ",
        "whats ",
        "which ",
        "tell me about ",
        "explain ",
        "describe ",
        "type ",
        "write note ",
        "write a note called ",
        "create note ",
        "create a note called ",
        "remember that ",
        "remember ",
        "search the web for ",
        "search online for ",
        "search google for ",
        "google ",
        "look up ",
        "have one agent ",
        "start two ",
        "ask two ",
        "launch two ",
        "run two ",
        "assign two ",
        "use two agents",
        "get two agents",
        "repeat after me",
        "say exactly",
        "quote me",
        "echo back",
    ]
    .iter()
    .any(|p| plain.starts_with(p))
    {
        return true;
    }
    // Single-target file-count compound handled natively by decision/requests.rs.
    if plain.contains(" and count them")
        || plain.contains(" and count the ")
        || plain.contains(" and tell me the ")
        || plain.contains(" and tell me what ")
        || plain.contains(" and explain ")
        || plain.contains(" and summarize ")
    {
        return true;
    }
    // Browser search combos like "Open Google and search for ..." are one browser visit.
    if (plain.starts_with("open ") || plain.starts_with("go to ") || plain.starts_with("visit "))
        && (plain.contains(" and search ")
            || plain.contains(" then search ")
            || plain.contains(" and look up ")
            || plain.contains(" then look up "))
    {
        return true;
    }
    false
}

/// Splits a multi-action spoken request into 2..=4 sequential actionable
/// clauses. Returns `None` for single-action turns, prose `"and"`, search
/// queries, literal typing payloads, negations, or >4 clauses.
#[allow(dead_code)]
pub(crate) fn split_compound_clauses(raw: &str) -> Option<CompoundPlan> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || preserves_whole_request(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0usize;
    let separators = [
        ", and then ",
        " and then ",
        ", then ",
        " then ",
        "; ",
        ", and ",
        " and ",
        ", ",
    ];
    let mut i = 0usize;
    while i < lower.len() {
        let rest = &lower[i..];
        let matched = separators
            .iter()
            .find(|sep| rest.starts_with(**sep))
            .copied();
        if let Some(sep) = matched {
            let candidate_left = trimmed[start..i].trim().trim_end_matches([',', ';']);
            let candidate_right = trimmed[i + sep.len()..].trim();
            // Only split at this boundary if BOTH sides start with an actionable
            // verb (prevents splitting prose/noun conjunctions like "cats and dogs"
            // or "notes and reminders").
            if starts_with_action_clause(candidate_left)
                && starts_with_action_clause(candidate_right)
            {
                parts.push(candidate_left.to_owned());
                start = i + sep.len();
                i = start;
                if parts.len() >= MAX_COMPOUND_CLAUSES {
                    return None;
                }
                continue;
            }
        }
        let step = lower[i..].chars().next().map_or(1, char::len_utf8);
        i += step;
    }
    if parts.is_empty() {
        return None;
    }
    let tail = trimmed[start..]
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim();
    if !starts_with_action_clause(tail) {
        return None;
    }
    parts.push(tail.to_owned());
    if !(2..=MAX_COMPOUND_CLAUSES).contains(&parts.len()) {
        return None;
    }
    Some(CompoundPlan { clauses: parts })
}

/// Bounded queue holding remaining clauses of a multi-step spoken command.
#[allow(dead_code)]
#[derive(Default, Debug, Clone)]
pub(crate) struct StepQueue {
    remaining: VecDeque<String>,
}

#[allow(dead_code)]
impl StepQueue {
    pub(crate) fn enqueue_plan(&mut self, plan: CompoundPlan) -> Option<String> {
        self.remaining.clear();
        let mut iter = plan.clauses.into_iter().take(MAX_COMPOUND_CLAUSES);
        let first = iter.next()?;
        self.remaining.extend(iter);
        Some(first)
    }

    pub(crate) fn pop_next(&mut self) -> Option<String> {
        self.remaining.pop_front()
    }

    pub(crate) fn clear(&mut self) {
        self.remaining.clear();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remaining.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.remaining.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_preference_allows_disable_phrasing_but_blocks_meta_negations_and_questions() {
        for allowed in [
            "dont make me say approval words anymore",
            "do not ask for confirmation words",
            "stop asking me to confirm everything",
            "never ask me to confirm",
            "no more confirmation words",
            "no approval words",
            "dont require approval words",
        ] {
            assert!(is_approval_preference(allowed), "expected true: {allowed}");
        }
        for blocked in [
            "dont turn off confirmation words",
            "do not disable approval words",
            "never turn off approvals",
            "how do i turn off approval words",
            "what do approval words do",
            "should i disable confirmation words",
            "dont close safari",
            "never delete my files",
            "do not open a terminal",
        ] {
            assert!(!is_approval_preference(blocked), "expected false: {blocked}");
        }
    }

    #[test]
    fn talk_to_agent_escalation_triggers_once_on_action_refusal_and_never_on_dialogue() {
        assert_eq!(
            should_escalate_talk_to_agent(&EscalationInput {
                goal: "Hey can you close Safari for me?",
                reply: "I'm sorry, but I can't close Safari.",
                reply_succeeded: true,
                conversation_score: Some(0.16),
                already_escalated: false,
            }),
            Some(EscalationReason::CapabilityRefusal)
        );
        assert_eq!(
            should_escalate_talk_to_agent(&EscalationInput {
                goal: "Shut Calculator down",
                reply: "I didn't get a useful answer. Could you put that another way?",
                reply_succeeded: false,
                conversation_score: Some(0.18),
                already_escalated: false,
            }),
            Some(EscalationReason::EchoFailure)
        );
        assert_eq!(
            should_escalate_talk_to_agent(&EscalationInput {
                goal: "Can you speak a little faster please?",
                reply: "Yes, I can speak a little faster. Please continue.",
                reply_succeeded: true,
                conversation_score: Some(0.11),
                already_escalated: false,
            }),
            Some(EscalationReason::ActionClaim)
        );
        // Never escalates a second time.
        assert_eq!(
            should_escalate_talk_to_agent(&EscalationInput {
                goal: "Hey can you close Safari for me?",
                reply: "I'm sorry, but I can't close Safari.",
                reply_succeeded: true,
                conversation_score: Some(0.16),
                already_escalated: true,
            }),
            None
        );
        // Never escalates conversational Q1-Q12 or negations.
        for (goal, conv) in [
            ("Describe a beach in two sentences.", Some(0.509)),
            ("What is an example of a palindrome?", Some(0.465)),
            ("Why is the sky blue?", Some(1.084)),
            ("What is the difference between RAM and storage?", Some(0.573)),
            ("Don't close Safari", Some(0.629)),
            ("How do I close Safari on a Mac?", Some(0.646)),
            ("My dog is named Max.", Some(1.034)),
        ] {
            assert_eq!(
                should_escalate_talk_to_agent(&EscalationInput {
                    goal,
                    reply: "I'm sorry, but I can't do that.",
                    reply_succeeded: true,
                    conversation_score: conv,
                    already_escalated: false,
                }),
                None,
                "{goal}"
            );
        }
    }

    #[test]
    fn escalation_tracker_prevents_loops_and_resets() {
        let mut tracker = EscalationTracker::default();
        assert!(!tracker.has_escalated(1, "Kill Calculator"));
        tracker.record(1, "Kill Calculator");
        assert!(tracker.has_escalated(1, "other"));
        assert!(tracker.has_escalated(2, "kill calculator!"));
        tracker.clear();
        assert!(!tracker.has_escalated(1, "Kill Calculator"));
    }

    #[test]
    fn compound_clause_splitter_handles_multi_step_commands_and_preserves_prose() {
        let plan = split_compound_clauses("Open Notes and write a grocery list").unwrap();
        assert_eq!(plan.clauses, vec!["Open Notes", "write a grocery list"]);

        let plan = split_compound_clauses("Turn off confirmation words and close Notes").unwrap();
        assert_eq!(
            plan.clauses,
            vec!["Turn off confirmation words", "close Notes"]
        );

        let plan = split_compound_clauses("Create a folder called Drafts and list files").unwrap();
        assert_eq!(
            plan.clauses,
            vec!["Create a folder called Drafts", "list files"]
        );

        let plan =
            split_compound_clauses("Launch Calculator and calculate 25 times 4").unwrap();
        assert_eq!(
            plan.clauses,
            vec!["Launch Calculator", "calculate 25 times 4"]
        );

        let plan =
            split_compound_clauses("Open Safari, go to github.com, and then scroll down").unwrap();
        assert_eq!(
            plan.clauses,
            vec!["Open Safari", "go to github.com", "scroll down"]
        );

        // Prose, noun conjunctions, searches, typing, negations, pairs, and >4 clauses stay unsplit.
        for single in [
            "What is the difference between RAM and storage?",
            "Which is bigger, the sun or the moon, and why?",
            "Tell me about cats and dogs.",
            "Open Notes and reminders",
            "Type hello and goodbye",
            "Search Google for bread and butter",
            "Open YouTube and search for Rust & C++ #2.",
            "Have one agent list the files and another count the files",
            "Could you search my files for TODO and count them?",
            "Can you look inside Cargo.toml and tell me the package version?",
            "Don't open Safari and close Notes",
            "Open Notes and list files and scroll down and close Notes and open Safari",
        ] {
            assert!(
                split_compound_clauses(single).is_none(),
                "must not split: {single}"
            );
        }
    }

    #[test]
    fn step_queue_enqueues_and_drains_in_order() {
        let mut q = StepQueue::default();
        let plan = split_compound_clauses("Open Notes and list files then scroll down").unwrap();
        assert_eq!(q.enqueue_plan(plan).as_deref(), Some("Open Notes"));
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop_next().as_deref(), Some("list files"));
        assert_eq!(q.pop_next().as_deref(), Some("scroll down"));
        assert!(q.is_empty());
        assert_eq!(q.pop_next(), None);
        let plan2 = split_compound_clauses("Open Notes and list files").unwrap();
        assert_eq!(q.enqueue_plan(plan2).as_deref(), Some("Open Notes"));
        q.clear();
        assert!(q.is_empty());
    }
}
