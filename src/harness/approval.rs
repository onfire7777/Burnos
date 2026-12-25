//! Voice-configurable approval policy, action risk tiers, and prompt-injection guards.
use super::*;
use crate::memory::skills::{Purpose as SkillPurpose, Request as SkillRequest};
use crate::store::ApprovalMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActionRisk {
    Everyday,
    Workspace,
    HighRisk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApprovalCommand {
    Query,
    Set(ApprovalMode),
}

/// Classify every Action into its risk tier.
/// Returns None only for interactive clarification questions, which are never
/// bypassed by any ApprovalMode.
pub(super) fn action_risk(action: &Action) -> Option<ActionRisk> {
    match action {
        // Tier 0: Interactive question (not an approval gate).
        Action::Clarify(_) => None,

        // Tier 1: Everyday / reversible UI, app lifecycle, web visit, read, settings.
        Action::FocusApp(..)
        | Action::CloseApp(_)
        | Action::CloseAppNamed(_)
        | Action::Visit(_)
        | Action::PageSnapshot(_)
        | Action::UsePage(_)
        | Action::Desktop(..)
        | Action::FillField(..)
        | Action::NamedEntry(..)
        | Action::Calculate(_)
        | Action::Capture(_)
        | Action::ReadClipboard
        | Action::QuickSearch(_)
        | Action::VoiceSetting(..)
        | Action::Board(_)
        | Action::VoiceTeam(_)
        | Action::XSearch(_)
        | Action::Video(_) => Some(ActionRisk::Everyday),
        Action::Paperclip(cmd) => Some(if capabilities::is_paperclip_high_risk(cmd) {
            ActionRisk::HighRisk
        } else {
            ActionRisk::Everyday
        }),
        Action::Schedule(cmd) => Some(if capabilities::is_schedule_high_risk(cmd) {
            ActionRisk::HighRisk
        } else {
            ActionRisk::Everyday
        }),
        Action::Gateway(cmd) => Some(if capabilities::is_gateway_send(cmd) {
            ActionRisk::HighRisk
        } else {
            ActionRisk::Everyday
        }),
        Action::Updater(cmd) => Some(if capabilities::is_updater_high_risk(cmd) {
            ActionRisk::HighRisk
        } else {
            ActionRisk::Everyday
        }),
        #[cfg(any(windows, test))]
        Action::WindowsCapture | Action::WindowsReviewed => Some(ActionRisk::Everyday),
        Action::SavedSkill(
            SkillRequest::Rate { .. } | SkillRequest::Find(_) | SkillRequest::Suggest(_),
        ) => Some(ActionRisk::Everyday),

        // Tier 2: Sandboxed workspace mutations, agent spawning, memory saves/revisions, reader.
        Action::Directory(_)
        | Action::Edit(_)
        | Action::OfficeEdit(_)
        | Action::ReadPage(_)
        | Action::Project(projects::Change::Switch(_))
        | Action::Plan(_)
        | Action::Delegate(_)
        | Action::Team(_)
        | Action::Continuity(_)
        | Action::VoiceMemory(_)
        | Action::Remember(_)
        | Action::ReviseMemory(_)
        | Action::MemoryBrief(..)
        | Action::LearnTask { .. }
        | Action::Skill(..) => Some(ActionRisk::Workspace),
        Action::SavedSkill(
            SkillRequest::Teach(_)
            | SkillRequest::Open(
                _,
                SkillPurpose::Read
                | SkillPurpose::Review(_)
                | SkillPurpose::Suggest(_)
                | SkillPurpose::Start { .. },
            )
            | SkillRequest::Named(
                _,
                SkillPurpose::Read
                | SkillPurpose::Review(_)
                | SkillPurpose::Suggest(_)
                | SkillPurpose::Start { .. },
            ),
        ) => Some(ActionRisk::Workspace),

        // Tier 3: High-risk / destructive / terminal execution / paid cloud consent.
        Action::Execute(..)
        | Action::Input(_)
        | Action::Clear
        | Action::ClearTasks
        | Action::EraseMemory(_)
        | Action::EraseSelected(_)
        | Action::Project(projects::Change::Forget(_))
        | Action::UseCloud(_) => Some(ActionRisk::HighRisk),
        Action::SavedSkill(
            SkillRequest::Remove(_)
            | SkillRequest::Open(_, SkillPurpose::Execute { .. })
            | SkillRequest::Named(_, SkillPurpose::Execute { .. }),
        ) => Some(ActionRisk::HighRisk),
    }
}

/// Decide whether an action requires spoken two-word confirmation.
/// Model-initiated requests can never weaken approval strictness without review.
pub(super) fn requires_approval(mode: ApprovalMode, action: &Action, from_model: bool) -> bool {
    let Some(risk) = action_risk(action) else {
        return true;
    };
    if from_model
        && let Action::VoiceSetting(kind, Some(value)) = action
        && kind == "set_approval"
        && let Some(next) = ApprovalMode::parse(value)
        && next.strictness() < mode.strictness()
    {
        return true;
    }
    match mode {
        ApprovalMode::Confirm => true,
        ApprovalMode::Smart => risk == ActionRisk::HighRisk,
        ApprovalMode::Auto => false,
    }
}

fn strip_conversational_edges(input: &str) -> String {
    let mut s = input.trim();
    loop {
        let before = s;
        s = commands::polite(s);
        for lead in [
            "hey ",
            "okay ",
            "ok ",
            "um ",
            "uh ",
            "burnos ",
            "burn os ",
            "please ",
            "could you ",
            "can you ",
            "will you ",
            "would you ",
            "i want to ",
            "i want you to ",
            "id like to ",
            "i would like to ",
            "lets ",
            "go ahead and ",
            "just ",
        ] {
            if let Some(rest) = s.strip_prefix(lead) {
                s = rest.trim();
            }
        }
        for tail in [
            " please",
            " right now",
            " now",
            " for me",
            " anymore",
            " any more",
            " every time",
            " all the time",
            " from now on",
            " going forward",
            " when i say commands",
            " when i give commands",
            " for all commands",
            " for commands",
            " on all commands",
        ] {
            if let Some(rest) = s.strip_suffix(tail) {
                s = rest.trim();
            }
        }
        if s == before {
            break;
        }
    }
    s.to_owned()
}

fn compact_determiners(input: &str) -> String {
    let mut words = Vec::new();
    for word in input.split_whitespace() {
        if matches!(word, "the" | "my" | "your" | "those" | "these") {
            continue;
        }
        words.push(word);
    }
    words.join(" ")
}

fn is_negated_or_explanatory_trap(raw: &str) -> bool {
    let s = raw.trim();
    if [
        "how do ",
        "how can ",
        "how would ",
        "why do ",
        "why does ",
        "why would ",
        "what do ",
        "what does ",
        "explain ",
        "tell me how ",
        "tell me why ",
        "what if ",
        "should i ",
        "if i ",
        "if you ",
        "when i ",
    ]
    .iter()
    .any(|p| s.starts_with(p))
    {
        return true;
    }

    let neg = s
        .strip_prefix("dont ")
        .or_else(|| s.strip_prefix("do not "))
        .or_else(|| s.strip_prefix("never "));
    if let Some(rest) = neg {
        let rest = rest
            .strip_prefix("ever ")
            .unwrap_or(rest)
            .trim_start();
        if [
            "turn off ",
            "turn on ",
            "disable ",
            "enable ",
            "skip ",
            "auto approve",
            "remove ",
            "change ",
            "switch ",
            "set ",
            "use ",
        ]
        .iter()
        .any(|p| rest.starts_with(p))
        {
            return true;
        }
    }
    false
}

/// Parse natural spoken approval-setting queries and changes.
/// Rejects explanatory questions and negated-disable/enable traps.
pub(super) fn parse_approval_setting(line: &str) -> Option<ApprovalCommand> {
    let normalized = normal(line);
    if normalized.is_empty() {
        return None;
    }
    if is_negated_or_explanatory_trap(&normalized) {
        return None;
    }
    let stripped = strip_conversational_edges(&normalized);
    if is_negated_or_explanatory_trap(&stripped) {
        return None;
    }
    let compact = compact_determiners(&stripped);
    let candidates = [stripped.as_str(), compact.as_str()];

    for s in candidates {
        if matches!(
            s,
            "approval settings"
                | "approval setting"
                | "show approval settings"
                | "show approval setting"
                | "open approval settings"
                | "check approval settings"
                | "approval status"
                | "approval mode"
                | "show approval mode"
                | "check approval mode"
                | "what are approval settings"
                | "what is approval setting"
                | "whats approval setting"
                | "what is approval mode"
                | "whats approval mode"
                | "what are confirmation settings"
                | "what is confirmation mode"
                | "whats confirmation mode"
                | "are approval words on"
                | "are confirmation words on"
                | "are approvals on"
                | "are confirmations on"
                | "do i need approval words"
                | "do i need confirmation words"
                | "do i need to say approval words"
                | "do i need to say confirmation words"
                | "am i using approval words"
                | "am i using confirmation words"
        ) {
            return Some(ApprovalCommand::Query);
        }

        if matches!(
            s,
            "turn off approval words"
                | "turn approval words off"
                | "turn off approvals"
                | "turn approvals off"
                | "turn off approval"
                | "turn approval off"
                | "turn off confirmation words"
                | "turn confirmation words off"
                | "turn off confirmations"
                | "turn confirmations off"
                | "turn off confirmation"
                | "turn confirmation off"
                | "disable approval words"
                | "disable approvals"
                | "disable approval"
                | "disable confirmation words"
                | "disable confirmations"
                | "disable confirmation"
                | "no approval words"
                | "no approvals"
                | "no confirmation words"
                | "no confirmations"
                | "no more approval words"
                | "no more approvals"
                | "no more confirmation words"
                | "no more confirmations"
                | "stop asking for approval"
                | "stop asking for approvals"
                | "stop asking for approval words"
                | "stop asking for confirmation"
                | "stop asking for confirmations"
                | "stop asking for confirmation words"
                | "stop asking me to confirm"
                | "stop asking me to confirm everything"
                | "stop asking me for approval"
                | "stop asking me for approvals"
                | "stop asking me for confirmation"
                | "stop asking me for confirmations"
                | "stop asking for approval on everything"
                | "stop requiring approval"
                | "stop requiring approvals"
                | "stop requiring approval words"
                | "stop requiring confirmation"
                | "stop requiring confirmations"
                | "stop requiring confirmation words"
                | "stop making me say approval words"
                | "stop making me say confirmation words"
                | "dont ask for approval"
                | "dont ask for approvals"
                | "dont ask for approval words"
                | "dont ask for confirmation"
                | "dont ask for confirmations"
                | "dont ask for confirmation words"
                | "dont ask me to confirm"
                | "dont ask me to confirm everything"
                | "dont ask me for approval"
                | "dont ask me for confirmation"
                | "dont require approval"
                | "dont require approvals"
                | "dont require approval words"
                | "dont require confirmation"
                | "dont require confirmations"
                | "dont require confirmation words"
                | "dont make me say approval words"
                | "dont make me say confirmation words"
                | "do not ask for approval"
                | "do not ask for approvals"
                | "do not ask for approval words"
                | "do not ask for confirmation"
                | "do not ask for confirmations"
                | "do not ask for confirmation words"
                | "do not ask me to confirm"
                | "do not ask me to confirm everything"
                | "do not require approval words"
                | "do not require confirmation words"
                | "do not make me say approval words"
                | "do not make me say confirmation words"
                | "never ask for approval"
                | "never ask for approvals"
                | "never ask for approval words"
                | "never ask for confirmation"
                | "never ask for confirmation words"
                | "never ask me to confirm"
                | "never ask me to confirm everything"
                | "auto approve"
                | "auto approve everything"
                | "auto approve all"
                | "auto approve commands"
                | "auto approve actions"
                | "turn on auto approve"
                | "enable auto approve"
                | "enable automatic approvals"
                | "automatic approvals"
                | "switch to auto approve"
                | "switch to auto approvals"
                | "use auto approve"
                | "use auto approvals"
                | "skip approval words"
                | "skip approvals"
                | "skip confirmation words"
                | "skip confirmations"
                | "run without approval"
                | "run without approvals"
                | "run without approval words"
                | "run without confirmation"
                | "run without confirmation words"
                | "run commands without approval"
                | "run commands without approval words"
                | "run commands without confirmation"
                | "run commands without confirmation words"
                | "execute without approval"
                | "execute without approval words"
                | "approvals off"
                | "approval off"
                | "approval words off"
                | "confirmation words off"
                | "confirmations off"
                | "approval mode off"
                | "approval mode auto"
                | "approval mode none"
        ) {
            return Some(ApprovalCommand::Set(ApprovalMode::Auto));
        }

        if matches!(
            s,
            "smart approvals"
                | "smart approval"
                | "smart approval mode"
                | "use smart approvals"
                | "turn on smart approvals"
                | "enable smart approvals"
                | "switch to smart approvals"
                | "approval mode smart"
                | "destructive only"
                | "confirm destructive only"
                | "approval mode destructive only"
                | "only confirm destructive"
                | "only confirm destructive actions"
                | "only confirm destructive commands"
                | "only confirm dangerous actions"
                | "only confirm dangerous commands"
                | "only confirm risky actions"
                | "only confirm risky commands"
                | "only confirm high risk actions"
                | "only confirm high risk commands"
                | "only ask for destructive actions"
                | "only ask for destructive commands"
                | "only ask for dangerous actions"
                | "only ask for dangerous commands"
                | "only ask for risky actions"
                | "only ask before destructive actions"
                | "only ask before destructive commands"
                | "only ask before dangerous actions"
                | "only ask before dangerous commands"
                | "only ask before risky actions"
                | "only ask before risky commands"
                | "auto approve everyday actions"
                | "auto approve safe actions"
                | "auto approve normal actions"
        ) {
            return Some(ApprovalCommand::Set(ApprovalMode::Smart));
        }

        if matches!(
            s,
            "turn on approval words"
                | "turn approval words on"
                | "turn approval words back on"
                | "turn on approvals"
                | "turn approvals on"
                | "turn approvals back on"
                | "turn on approval"
                | "turn approval on"
                | "turn on confirmation words"
                | "turn confirmation words on"
                | "turn confirmation words back on"
                | "turn on confirmations"
                | "turn confirmations on"
                | "turn confirmations back on"
                | "turn on confirmation"
                | "turn confirmation on"
                | "enable approval words"
                | "enable approvals"
                | "enable approval"
                | "enable confirmation words"
                | "enable confirmations"
                | "enable confirmation"
                | "require approval words"
                | "require approvals"
                | "require approval"
                | "require confirmation words"
                | "require confirmations"
                | "require confirmation"
                | "always confirm"
                | "always ask for approval"
                | "always ask for approvals"
                | "always ask for approval words"
                | "always ask for confirmation"
                | "always ask for confirmations"
                | "always ask for confirmation words"
                | "always require approval"
                | "always require approvals"
                | "always require confirmation"
                | "ask before every action"
                | "ask before every command"
                | "ask before actions"
                | "ask before commands"
                | "ask for approval"
                | "ask for approvals"
                | "ask for approval words"
                | "ask for confirmation"
                | "ask for confirmation words"
                | "approvals on"
                | "approval on"
                | "approval words on"
                | "confirmation words on"
                | "confirmations on"
                | "strict approvals"
                | "strict approval mode"
                | "use strict approvals"
                | "approval mode confirm"
                | "approval mode always"
                | "approval mode strict"
                | "approval mode on"
                | "turn off auto approve"
                | "disable auto approve"
        ) {
            return Some(ApprovalCommand::Set(ApprovalMode::Confirm));
        }

        if let Some(val) = suffix(
            s,
            &[
                "set approval mode to ",
                "set approval setting to ",
                "set approval settings to ",
                "set approvals to ",
                "set approval to ",
                "change approval mode to ",
                "switch approval mode to ",
                "set confirmation mode to ",
                "set confirmations to ",
            ],
        ) && let Some(mode) = ApprovalMode::parse(val)
        {
            return Some(ApprovalCommand::Set(mode));
        }
    }

    None
}

fn is_approval_help_question(line: &str) -> bool {
    let normalized = normal(line);
    let stripped = strip_conversational_edges(&normalized);
    let has_approval_word = [
        "approval word",
        "approval words",
        "confirmation word",
        "confirmation words",
        "approval mode",
        "approval setting",
        "approval settings",
        "confirmation mode",
        "confirmation setting",
        "confirmation settings",
    ]
    .iter()
    .any(|term| stripped.contains(term));
    if !has_approval_word {
        return false;
    }
    [
        "how do i ",
        "how can i ",
        "how would i ",
        "how to ",
        "tell me how to ",
    ]
    .iter()
    .any(|p| stripped.starts_with(p))
        && [
            "turn off",
            "turn on",
            "disable",
            "enable",
            "change",
            "switch",
            "set",
            "stop",
            "skip",
        ]
        .iter()
        .any(|verb| stripped.contains(verb))
}

impl Harness {
    pub(super) fn approval_status_reply(&self) -> Reply {
        let mode = self.profile().approval_mode;
        let text = match mode {
            ApprovalMode::Confirm => {
                "Approval settings: confirm all. I ask for approval words before actions. Say “smart approvals” or “turn off approval words” to change this."
            }
            ApprovalMode::Smart => {
                "Approval settings: smart (destructive only). Everyday and workspace actions run immediately; terminal, delete, and cloud actions still ask for confirmation."
            }
            ApprovalMode::Auto => {
                "Approval settings: off (auto-run). Commands run immediately without approval words. Say “turn on approval words” or “smart approvals” to change this."
            }
        };
        Reply::new(Card::Settings, text)
    }

    pub(super) fn apply_approval_mode(&mut self, mode: ApprovalMode) -> Result<Reply> {
        self.dismiss_review()?;
        self.pending_office_edit = None;
        self.data().approval_mode = mode;
        self.store.save()?;
        let text = match mode {
            ApprovalMode::Confirm => {
                "Approval words are on. I'll ask for confirmation before taking actions."
            }
            ApprovalMode::Smart => {
                "Smart approvals are on. Everyday and workspace actions run immediately; terminal, delete, and cloud actions still ask for confirmation."
            }
            ApprovalMode::Auto => {
                "Approval words are off. Commands will run immediately. Say “turn on approval words” or “only confirm destructive actions” to change this."
            }
        };
        Ok(Reply::new(Card::Settings, text))
    }

    pub(super) fn approval_setting_command(&mut self, line: &str) -> Result<Option<Reply>> {
        if is_approval_help_question(line) {
            return Ok(Some(Reply::new(
                Card::Settings,
                "Say “turn off approval words” to run commands immediately, “only confirm destructive actions” for smart approvals, or “turn approval words back on” to confirm every action.",
            )));
        }
        match parse_approval_setting(line) {
            Some(ApprovalCommand::Query) => Ok(Some(self.approval_status_reply())),
            Some(ApprovalCommand::Set(mode)) => self.apply_approval_mode(mode).map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_natural_approval_commands_and_rejects_traps() {
        for q in [
            "what are my approval settings",
            "what is my approval mode",
            "whats my approval setting",
            "show approval settings",
            "are approval words on",
            "approval status",
        ] {
            assert_eq!(
                parse_approval_setting(q),
                Some(ApprovalCommand::Query),
                "{q}"
            );
        }
        for auto in [
            "turn off approval words",
            "hey can you turn off the confirmation words for me please",
            "stop asking me to confirm everything",
            "dont make me say approval words anymore",
            "do not ask for confirmation words",
            "auto approve everything",
            "set approval mode to off",
            "skip confirmation words",
        ] {
            assert_eq!(
                parse_approval_setting(auto),
                Some(ApprovalCommand::Set(ApprovalMode::Auto)),
                "{auto}"
            );
        }
        for smart in [
            "only confirm destructive actions",
            "smart approvals",
            "only ask before dangerous commands",
            "set approval mode to smart",
            "confirm destructive only",
        ] {
            assert_eq!(
                parse_approval_setting(smart),
                Some(ApprovalCommand::Set(ApprovalMode::Smart)),
                "{smart}"
            );
        }
        for confirm in [
            "turn approval words back on",
            "always confirm",
            "require confirmation words",
            "set approval mode to confirm",
            "turn off auto approve",
        ] {
            assert_eq!(
                parse_approval_setting(confirm),
                Some(ApprovalCommand::Set(ApprovalMode::Confirm)),
                "{confirm}"
            );
        }
        for trap in [
            "dont turn off confirmation words",
            "do not disable approvals",
            "never turn off approval words",
            "dont turn on confirmation words",
            "how do i turn off approval words",
            "what do approval words do",
            "why do you need approval",
            "confirm blue red",
            "turn off quick searches",
            "turn off wake word",
        ] {
            assert_eq!(parse_approval_setting(trap), None, "trap: {trap}");
        }
    }

    #[test]
    fn model_weakening_always_requires_approval_while_tightening_does_not() {
        let weaken_to_auto = Action::VoiceSetting("set_approval".into(), Some("auto".into()));
        let weaken_to_smart = Action::VoiceSetting("set_approval".into(), Some("smart".into()));
        let tighten_to_confirm =
            Action::VoiceSetting("set_approval".into(), Some("confirm".into()));
        let tighten_to_smart = Action::VoiceSetting("set_approval".into(), Some("smart".into()));

        // Model cannot weaken from Confirm or Smart.
        assert!(requires_approval(
            ApprovalMode::Confirm,
            &weaken_to_auto,
            true
        ));
        assert!(requires_approval(
            ApprovalMode::Confirm,
            &weaken_to_smart,
            true
        ));
        assert!(requires_approval(
            ApprovalMode::Smart,
            &weaken_to_auto,
            true
        ));

        // Tightening from Auto/Smart via model is allowed immediately.
        assert!(!requires_approval(
            ApprovalMode::Auto,
            &tighten_to_confirm,
            true
        ));
        assert!(!requires_approval(
            ApprovalMode::Auto,
            &tighten_to_smart,
            true
        ));
        assert!(!requires_approval(
            ApprovalMode::Smart,
            &tighten_to_confirm,
            true
        ));

        // Clarify questions are never bypassed in any mode.
        let clarify = Action::Clarify(clarify::Question::directory());
        assert!(requires_approval(ApprovalMode::Confirm, &clarify, false));
        assert!(requires_approval(ApprovalMode::Smart, &clarify, false));
        assert!(requires_approval(ApprovalMode::Auto, &clarify, false));
        assert!(requires_approval(ApprovalMode::Auto, &clarify, true));
    }
}
