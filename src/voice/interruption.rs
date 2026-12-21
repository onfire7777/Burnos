//! Speech mixed with the speaker has a smaller vocabulary than a clean
//! turn. Never pass it back to the normal command or dictation parser.
use crate::{commands, tools::normal};

#[derive(Debug, PartialEq, Eq)]
pub enum Interruption {
    Stop,
    Quiet,
    Mute,
    LocalQuestion(String),
}

impl Interruption {
    pub(super) fn parse(spoken: &str, isolated: bool) -> Option<Self> {
        let text = normal(spoken);
        let text = commands::name_prefix(&text, "hey burnos")
            .or_else(|| commands::name_prefix(&text, "hey burn os"))
            .unwrap_or(&text);
        match text {
            "stop" | "stop everything" | "emergency stop" | "force stop" => Some(Self::Stop),
            "stop talking" | "stop speaking" | "be quiet" | "hold on" | "wait" => Some(Self::Quiet),
            "mute" => Some(Self::Mute),
            _ if isolated && question(text) => Some(Self::LocalQuestion(spoken.trim().to_string())),
            _ => None,
        }
    }
}

// The point of this check is to skip fragments, commands and requests
// requiring personal context. It confers no authority, even on a match.
fn question(text: &str) -> bool {
    if text.len() > 320
        || text.contains(['\n', '\r', '{', '}', '<', '>'])
        || text.split_whitespace().any(|w| {
            matches!(
                w,
                "confirm"
                    | "approve"
                    | "my"
                    | "our"
                    | "we"
                    | "remember"
                    | "forget"
                    | "memory"
                    | "password"
                    | "passcode"
                    | "terminal"
                    | "agent"
                    | "key"
                    | "account"
                    | "click"
                    | "send"
                    | "delete"
                    | "use"
                    | "run"
                    | "open"
                    | "save"
                    | "screen"
                    | "file"
            )
        })
    {
        return false;
    }
    let text = ["actually ", "wait ", "hold on ", "sorry "]
        .iter()
        .find_map(|p| text.strip_prefix(p))
        .unwrap_or(text);
    [
        "what is ",
        "whats ",
        "what are ",
        "what was ",
        "what causes ",
        "where is ",
        "wheres ",
        "where are ",
        "who is ",
        "whos ",
        "who was ",
        "when did ",
        "when was ",
        "how many ",
        "how much ",
        "how long ",
        "how far ",
        "how do ",
        "how does ",
        "why is ",
        "why do ",
        "why does ",
        "why are ",
        "tell me about ",
        "explain ",
    ]
    .iter()
    .any(|p| {
        text.strip_prefix(p)
            .is_some_and(|s| s.chars().any(char::is_alphanumeric))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_an_isolated_question_reaches_the_local_answer_path() {
        for s in [
            "What’s two plus two?",
            "Hey Burn OS, how far is the moon?",
            "Wait, why is ice slippery?",
        ] {
            assert_eq!(Interruption::parse(s, false), None);
            assert!(matches!(
                Interruption::parse(s, true),
                Some(Interruption::LocalQuestion(_))
            ));
        }
        for s in [
            "Confirm blue red",
            "yes",
            "Write a note",
            "What is my last name?",
            "what is the password",
            "what is the time and click OK",
            "what is",
            "Why do we use this file?",
            "run cargo test",
            "forget that",
        ] {
            assert_eq!(Interruption::parse(s, true), None);
        }
        assert_eq!(
            Interruption::parse("Stop talking.", false),
            Some(Interruption::Quiet)
        );
        assert_eq!(
            Interruption::parse("Emergency stop!", false),
            Some(Interruption::Stop)
        );
        assert_eq!(Interruption::parse("mute", false), Some(Interruption::Mute));
    }
}
