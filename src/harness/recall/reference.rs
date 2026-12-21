//! A short name follow-up must have exactly one speaker-owned subject.
//! Resolve it from this conversation, never the assistant's prose.
use super::*;

fn follow_up(line: &str) -> bool {
    matches!(
        line.strip_suffix(" again").unwrap_or(line),
        "what is it called"
            | "whats it called"
            | "what was it called"
            | "what is its name"
            | "whats its name"
            | "what was its name"
            | "what did i call it"
            | "what did i name it"
            | "what do i call it"
            | "what is it named"
            | "whats it named"
    )
}

fn subject(statement: &str) -> Option<String> {
    if statement.len() > 180 || statement.ends_with('…') || !declarative(statement) {
        return None;
    }
    let text = normal(statement);
    let text = text
        .strip_prefix("actually ")
        .or_else(|| text.strip_prefix("remember that "))
        .unwrap_or(&text);
    let own = text.strip_prefix("my ")?;
    let (item, name) = [" is named ", " is called ", "s name is ", " name is "]
        .iter()
        .find_map(|sep| own.split_once(sep))?;
    if !(1..=5).contains(&item.split_whitespace().count())
        || !(1..=5).contains(&name.split_whitespace().count())
        || !item
            .chars()
            .chain(name.chars())
            .all(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-'))
        || text.split_whitespace().any(|word| {
            matches!(
                word,
                "and" | "or" | "maybe" | "not" | "never" | "if" | "but" | "instead" | "might"
            )
        })
    {
        return None;
    }
    Some(item.into())
}

impl Harness {
    /// Resolve scoped retrospective questions only from visible user turns.
    /// An assistant's first-person wording is never evidence about the user.
    pub(in crate::harness) fn topic_follow_up(&mut self, line: &str) -> Option<Reply> {
        let line = commands::polite(line);
        let line = line
            .strip_suffix(" lately")
            .or_else(|| line.strip_suffix(" recently"))
            .unwrap_or(line);
        let predicates: &[&str] = match line {
            "what have i been thinking about"
            | "what was i thinking about"
            | "what did i say i was thinking about"
            | "what did i tell you i was thinking about" => &[
                "ive been thinking about ",
                "i have been thinking about ",
                "i was thinking about ",
                "im thinking about ",
                "i am thinking about ",
            ],
            "what have i been reading about" | "what was i reading about" => &[
                "ive been reading about ",
                "i have been reading about ",
                "i was reading about ",
                "im reading about ",
            ],
            "what have i been working on" | "what was i working on" => &[
                "ive been working on ",
                "i have been working on ",
                "i was working on ",
                "im working on ",
            ],
            _ => return None,
        };
        let answer = self.profile().recent_chat().iter().rev().find_map(|turn| {
            if !declarative(&turn.request)
                || turn.request.len() > 340
                || turn.request.ends_with('…')
            {
                return None;
            }
            let request = normal(&turn.request);
            let request = request.strip_prefix("actually ").unwrap_or(&request);
            let prefix = predicates
                .iter()
                .find(|prefix| request.starts_with(**prefix))?;
            let tail = request.strip_prefix(prefix)?;
            let tail = tail
                .strip_suffix(" lately")
                .or_else(|| tail.strip_suffix(" recently"))
                .unwrap_or(tail);
            if tail.is_empty()
                || tail.contains(['.', '!', '?', ':', '"'])
                || tail.split_whitespace().any(|w| {
                    matches!(
                        w,
                        "i" | "we"
                            | "my"
                            | "im"
                            | "ive"
                            | "you"
                            | "your"
                            | "not"
                            | "instead"
                            | "but"
                    )
                })
            {
                return None;
            }
            Some(format!("You mentioned {tail}."))
        });
        if let Some(answer) = answer {
            self.memory.sources = vec!["You said this in our current conversation.".into()];
            Some(Reply::new(Card::Memory, answer))
        } else {
            None
        }
    }

    pub(in crate::harness) fn name_follow_up(&mut self, line: &str) -> Result<Option<Reply>> {
        if !follow_up(line) {
            return Ok(None);
        }
        let p = self.profile();
        let Some(last) = p.active_chat().last().filter(|d| d.reusable()) else {
            return Ok(None);
        };
        // Respect compaction, privacy, the chosen window, and a change of
        // subject. In particular, never reinsert a filtered turn as context.
        let turns = p.recent_chat();
        if turns.last().is_none_or(|d| d.request != last.request) {
            return Ok(None);
        }
        let mut matches = std::collections::BTreeMap::new();
        for turn in turns.iter().rev().take(4) {
            if let Some(topic) = subject(&turn.request)
                && memory::contains_topic(&topic, &last.request)
            {
                matches.entry(topic).or_insert(turn);
            }
        }
        // An active, cited memory can supply the topic. Fetch fresh evidence
        // through the same scoped MCP operation used for explicit questions.
        let mut topics = matches
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        if p.memory_on
            && self.memory.connected()
            && let Some((_, hits)) = self
                .memory
                .selected
                .as_ref()
                .filter(|(at, _)| at.elapsed() <= Duration::from_secs(90))
        {
            for h in hits {
                if h.kind == memory::Origin::User
                    && last.source_ids.contains(&h.id)
                    && let Some(topic) = subject(&h.text)
                    && memory::contains_topic(&topic, &last.request)
                {
                    topics.insert(topic);
                }
            }
        }
        if topics.len() > 1 {
            return Ok(Some(Reply::new(Card::Memory, "Which one do you mean?")));
        }
        let Some(topic) = topics.first() else {
            return Ok(None);
        };
        let Some(q) = Question::parse(&format!("what is my {topic} called")) else {
            return Ok(None);
        };
        if let Some(d) = matches.get(topic)
            && (!d.allow_lookup || !p.record_turns || !p.memory_on || !self.memory.connected())
        {
            let answer = q.answer(Some(&d.request));
            self.memory.sources = vec!["You said this in our current conversation.".into()];
            return Ok(Some(Reply::new(Card::Memory, answer)));
        }
        self.ask_personal(q).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    fn add(h: &mut Harness, request: &str, answer: &str) {
        h.data().remember_turn(Dialogue {
            request: request.into(),
            answer: answer.into(),
            ..Default::default()
        });
    }

    #[test]
    fn topic_recall_answers_the_speaker_instead_of_impersonating_them() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(&dir, dir.join("none"), None, Desktop::new(Detached, true))?;
        h.data().memory_on = false;
        add(
            &mut h,
            "I've been thinking about telescopes lately.",
            "What would you like to see?",
        );
        add(&mut h, "Give me a second.", "All right.");
        add(
            &mut h,
            "Are you following?",
            "I've been thinking about sailing.",
        );
        let r = h.hear("What have I been thinking about?");
        assert!(
            r.spoken.contains("telescopes")
                && r.spoken.starts_with("You")
                && !r.spoken.contains("I've"),
            "{r:?}"
        );
        assert!(
            h.hear("Show sources.")
                .text
                .contains("current conversation")
        );
        assert!(h.profile().jobs.is_empty());
        h.hear("New conversation.");
        let r = h.hear("What was I thinking about?");
        assert!(!r.text.contains("telescopes") && !r.text.contains("sailing"));
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn local_short_questions_need_a_single_recent_user_owned_name() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("no-model"),
            None,
            Desktop::new(Detached, true),
        )?;
        h.data().memory_on = false;
        add(&mut h, "My telescope is named Comet.", "That sounds nice.");
        add(&mut h, "Suggest a case for the telescope.", "A padded one.");
        let name = h.hear("What is it called?");
        assert_eq!(name.card, Card::Memory);
        assert!(name.spoken.contains("Comet"));
        assert!(h.hear("Show sources").text.contains("current conversation"));
        assert!(!h.has_pending() && h.profile().jobs.is_empty());
        add(&mut h, "My camera is called River.", "A fine name.");
        add(
            &mut h,
            "Compare the camera and the telescope.",
            "They have lenses.",
        );
        let unclear = h.hear("What's its name?");
        assert!(unclear.spoken.contains("Which one"));
        add(
            &mut h,
            "What's the tallest mountain?",
            "My tent is named Summit.",
        );
        assert!(h.name_follow_up("whats its name")?.is_none());
        add(&mut h, "My camera is called Glacier.", "Nice.");
        h.data().history.last_mut().unwrap().superseded = true;
        assert!(h.name_follow_up("what is it called")?.is_none());
        add(
            &mut h,
            "My camera is named Secret.",
            "redis://demo:sample@local.invalid",
        );
        assert!(h.name_follow_up("whats it called")?.is_none());
        h.hear("New conversation");
        add(&mut h, "Tell me about the telescope.", "It collects light.");
        assert!(h.name_follow_up("what was it called")?.is_none());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn ignore_questions_hypotheses_and_compound_claims() {
        assert_eq!(subject("My dog's name is Maple.").as_deref(), Some("dog"));
        for s in [
            "My bike is red.",
            "My bike is called Robin?",
            "My bike is called Robin and open Contacts.",
            "My bike is named Robin…",
            "I heard my bike is called Robin.",
        ] {
            assert!(subject(s).is_none(), "{s}");
        }
    }
}
