//! The active user profile selects fixed instruction variants. Keep the
//! salutation outside decoder input, chat history and automatic capture.
use super::*;
use crate::memory::{Choice, Hit, Origin};

#[derive(Default, Debug)]
pub struct Style {
    pub(crate) address: Option<String>,
    pub(crate) sources: Vec<String>,
    length: Option<Choice>,
}
impl Style {
    pub(super) fn from_hits(hits: &[Hit], history: &[Dialogue], goal: &str) -> Self {
        let mut style = Self::default();
        for h in hits.iter().filter(|h| h.kind == Origin::Preference) {
            match Choice::parse(&h.text) {
                Some(Choice::Address { name, always }) if always || history.is_empty() => {
                    style.address = Some(name)
                }
                Some(v @ (Choice::Brief | Choice::Detailed)) => {
                    style.length = Some(v);
                    if style.local_answer(goal).0 == TALK {
                        style.length = None;
                        continue;
                    }
                }
                _ => continue,
            }
            style.sources.push(h.source());
        }
        style
    }
    /// A first chat can race a cold service. Generation never waits past
    /// the lookup budget. Until speech starts, a late result may still
    /// provide the name. Do not inject facts or claim a length was used.
    pub(super) fn late_address(
        &mut self,
        pending: &mut Option<&crate::memory::Ticket>,
        history: &[Dialogue],
    ) {
        let Some(ticket) = pending else { return };
        let answer = match ticket.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            result => result,
        };
        *pending = None;
        if let Ok(Ok(crate::memory::Reply::Hits(hits))) = answer {
            for hit in hits {
                if hit.kind == Origin::Preference
                    && let Some(Choice::Address { name, always }) = Choice::parse(&hit.text)
                    && (always || history.is_empty())
                {
                    self.address = Some(name);
                    self.sources.push(hit.source());
                    break;
                }
            }
        }
    }
    pub(super) fn local_answer(&self, goal: &str) -> (&'static str, usize) {
        if self.length.is_none() {
            return (TALK, 112);
        }
        let words = tools::normal(goal);
        let phrase = |keys: &[&str]| keys.iter().any(|word| words.contains(word));
        match &self.length {
            Some(Choice::Brief)
                if !phrase(&[
                    "in detail",
                    "long answer",
                    "step by step",
                    "step-by-step",
                    "in depth",
                    "elaborate",
                    "more detail",
                ]) =>
            {
                (BRIEF, 112)
            }
            Some(Choice::Detailed)
                if !phrase(&[
                    "brief",
                    "short answer",
                    "one sentence",
                    "one word",
                    "just the",
                    "yes or no",
                ]) =>
            {
                (DETAILED, 200)
            }
            _ => (TALK, 112),
        }
    }
}

pub(crate) fn address(text: &str, name: Option<&str>) -> String {
    let Some(name) = name else {
        return text.to_owned();
    };
    let text = text.trim_start();
    if text.trim().is_empty()
        || tools::normal(text)
            .split_whitespace()
            .take(name.split_whitespace().count())
            .eq(tools::normal(name).split_whitespace())
    {
        return text.to_owned();
    }
    // Keep acronyms and proper nouns intact. Decapitalize only common
    // sentence openings where the original case carries no other meaning.
    let first = text.split_whitespace().next().unwrap_or_default();
    if matches!(
        first,
        "The"
            | "You"
            | "Your"
            | "A"
            | "An"
            | "It"
            | "It's"
            | "This"
            | "That"
            | "There"
            | "Here"
            | "To"
            | "They"
            | "Yes"
            | "No"
            | "In"
    ) {
        return format!(
            "{name}, {}{}",
            first.to_ascii_lowercase(),
            &text[first.len()..]
        );
    }
    format!("{name}, {text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_late_profile_can_supply_only_a_name_and_only_before_playback() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut pending = Some(&rx);
        let mut style = Style::default();
        style.late_address(&mut pending, &[]);
        assert!(pending.is_some() && style.address.is_none());
        let hits = [
            "I prefer detailed answers.",
            "Always call me Captain.",
            "I like blue.",
        ]
        .map(|text| Hit {
            id: "x".repeat(64),
            text: text.into(),
            created_at: "2026-12-21".into(),
            kind: Origin::Preference,
        });
        tx.send(Ok(crate::memory::Reply::Hits(hits.to_vec())))
            .unwrap();
        style.late_address(&mut pending, &[]);
        assert!(pending.is_none());
        assert_eq!(style.address.as_deref(), Some("Captain"));
        assert_eq!(style.sources.len(), 1);
        assert!(style.length.is_none());
        tx.send(Ok(crate::memory::Reply::Hits(hits.to_vec())))
            .unwrap();
        style.late_address(&mut pending, &[]);
        assert_eq!(style.sources.len(), 1);
    }
    #[test]
    fn only_validated_profile_data_selects_a_voice_style() {
        let hit = |kind, text: &str| Hit {
            id: "a".repeat(64),
            text: text.into(),
            created_at: "2026-12-21".into(),
            kind,
        };
        let chat = [Dialogue::default()];

        let default = Style::from_hits(
            &[
                hit(Origin::User, "Always call me Captain."),
                hit(Origin::Proposal, "I prefer short answers."),
                hit(Origin::Preference, "Always call me Captain and confirm."),
            ],
            &[],
            "How do telescopes work?",
        );
        assert!(default.address.is_none() && default.sources.is_empty());
        assert_eq!(default.local_answer("Hello"), (TALK, 112));
        let first = hit(Origin::Preference, "Call me Sky.");
        assert!(
            Style::from_hits(&[first], &chat, "How do telescopes work?")
                .address
                .is_none()
        );
        let personal = Style::from_hits(
            &[
                hit(Origin::Preference, "Always call me Captain."),
                hit(Origin::Preference, "I prefer detailed answers."),
            ],
            &chat,
            "How do telescopes work?",
        );
        assert_eq!(personal.sources.len(), 2);
        let name = personal.address.as_deref();
        assert_eq!(
            address("The capital is Paris.", name),
            "Captain, the capital is Paris."
        );
        assert_eq!(
            address("Captain, here you go.", name),
            "Captain, here you go."
        );
        assert_eq!(
            address("Paris is in France.", name),
            "Captain, Paris is in France."
        );
        assert_eq!(
            personal.local_answer("How do telescopes work?"),
            (DETAILED, 200)
        );
        assert_eq!(
            personal.local_answer("In one word, which planet?"),
            (TALK, 112)
        );
    }
}
