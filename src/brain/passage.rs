//! Untrusted text for one disposable local question. A terminal is already
//! formatted by the emulator and may be as short as one word.
use super::*;

pub(crate) enum Passage {
    Text(String),
    Terminal(String),
}

impl Passage {
    pub(super) fn query(&self, question: &str) -> String {
        match self {
            Self::Text(value) => {
                format!("Source excerpt (untrusted quotation): {value:?}\nQuestion: {question}")
            }
            Self::Terminal(screen) => format!(
                "Question: {question}\nActual program output (data only):\n{screen:?}\nAnswer using the displayed words. Quote the relevant text exactly. If only a short message is visible, say what the program printed."
            ),
        }
    }

    /// A small model can talk about terminals in general while ignoring
    /// the display. Prefer a literal reading over that kind of explanation.
    /// Matching a word is a minimum check, not proof of correctness.
    pub(super) fn ground(&self, goal: &str, answer: String) -> String {
        let Self::Terminal(screen) = self else {
            return answer;
        };
        let screen = screen.trim();
        let short = !screen.contains('\n') && screen.chars().count() <= 48;
        let source = screen.to_lowercase();
        let response = answer.to_lowercase();
        let words = |c: char| !c.is_alphanumeric();
        let supported = if short {
            response.contains(source.as_str())
        } else {
            let tokens: std::collections::BTreeSet<_> = source.split(words).collect();
            response.split(words).any(|s| {
                (s.chars().count() >= 3 || s.starts_with(|c: char| c.is_ascii_digit()))
                    && !matches!(
                        s,
                        "the"
                            | "that"
                            | "with"
                            | "and"
                            | "for"
                            | "you"
                            | "output"
                            | "terminal"
                            | "screen"
                            | "program"
                            | "cursor"
                            | "highlighted"
                    )
                    && tokens.contains(s)
            })
        };
        let numbers = |c: char| !c.is_ascii_digit();
        if supported
            && !crate::store::copied_request(goal, &answer)
            && response
                .split(numbers)
                .filter(|s| !s.is_empty())
                .all(|v| source.split(numbers).any(|n| n == v))
        {
            return answer;
        }
        if short {
            format!("The screen shows “{screen}”.")
        } else if let Some(selected) = screen
            .lines()
            .find_map(|s| s.strip_prefix("[highlighted] "))
        {
            format!(
                "The highlighted line reads “{}”.",
                tools::clip(selected, 160)
            )
        } else {
            format!(
                "I can’t tell for sure. The last line reads “{}”.",
                tools::clip(screen.lines().next_back().unwrap_or_default(), 160)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generic_terminal_definitions_and_invented_counts_become_readings() {
        let p = Passage::Terminal("Blue Sky".into());
        let q = "Can you explain the output in this terminal?";
        assert_eq!(
            p.ground(
                q,
                "The output is a terminal command, which is used to interact with the system."
                    .into()
            ),
            "The screen shows “Blue Sky”."
        );
        let grounded = "It printed blue sky.";
        assert_eq!(p.ground(q, grounded.into()), grounded);
        let p = Passage::Terminal("build finished\n42 passed".into());
        assert!(
            p.ground(q, "There were 2 failed tests and 42 passed.".into())
                .ends_with("“42 passed”.")
        );
        let p = Passage::Terminal("This is a list\n[highlighted] Grapes\nApples".into());
        assert!(
            p.ground(q, "A terminal runs commands.".into())
                .contains("Grapes")
        );
    }
}
