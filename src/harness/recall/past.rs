//! Direct quotation of retained conversations. Requests for earlier words
//! never ask a model to reconstruct a memory, execute a transcript or send
//! private data to the provider selected for ordinary conversation.
use super::*;

pub(super) fn usable(turn: &Dialogue) -> bool {
    !turn.superseded && !turn.request.trim().is_empty() && !sensitive(&normal(&turn.request))
}

pub(super) fn subject(line: &str) -> Option<&str> {
    suffix(
        line,
        &[
            "what did i say about ",
            "what i said about ",
            "what did i tell you about ",
            "what i told you about ",
            "what did we discuss about ",
            "what we discussed about ",
            "what did we talk about regarding ",
            "what we said about ",
            "what have i told you about ",
            "what do you remember about my ",
            "what did i mention about ",
        ],
    )
}
impl Harness {
    pub(super) fn latest_statement(&mut self, previous: bool, hits: Vec<memory::Hit>) -> String {
        self.memory.sources.clear();
        let Some(h) = hits.into_iter().next() else {
            return "I couldn't verify an earlier statement from you.".into();
        };
        let heading = if previous {
            "I don't have that earlier chat. The latest saved statement I can verify is"
        } else {
            "Your latest saved statement is"
        };
        let text = format!("{heading} “{}”", h.text);
        self.memory.sources.push(h.source());
        self.memory.select(vec![h]);
        text
    }

    fn answer_about(&mut self, topic: &str, period: Option<when::When>) -> Result<Reply> {
        self.memory.sources.clear();
        self.memory.clear_selection();
        let p = self.profile();
        let scope = period.map(|t| when::in_period(p, t));
        let found = p.history.iter().rev().find(|turn| {
            usable(turn)
                && !crate::store::copied_request(&turn.request, &turn.answer)
                && !turn.answer.trim().is_empty()
                && !sensitive(&normal(&turn.answer))
                && commands::earlier_answer(&normal(&turn.request)).is_none()
                && scope.as_ref().is_none_or(|in_scope| in_scope(turn))
                && (memory::contains_topic(topic, &turn.request)
                    || memory::contains_topic(topic, &turn.answer))
        });
        if let Some(turn) = found {
            let origin = if turn.session == 0 {
                "archived history".to_string()
            } else {
                format!("local conversation {}", turn.session)
            };
            let text = format!("I previously answered, “{}”", turn.answer);
            self.memory
                .sources
                .push(format!("BurnOS reply in {origin}."));
            return Ok(Reply::new(Card::Conversation, text));
        }
        if period.is_some() {
            return Ok(Reply::new(
                Card::Conversation,
                "I couldn't verify an earlier reply about that from that time.",
            ));
        }
        if !p.memory_on || !self.memory.connected() {
            return Ok(Reply::new(
                Card::Conversation,
                if p.memory_on {
                    "I couldn't find an earlier reply about that in local history."
                } else {
                    "I couldn't find a matching reply in local history. Long-term memory is paused."
                },
            ));
        }
        self.request_memory(Op::EarlierAnswer(topic.into()), None, None)
    }

    pub(in crate::harness) fn past_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        let line = line
            .strip_prefix("do you remember ")
            .or_else(|| line.strip_prefix("tell me "))
            .unwrap_or(line);
        let scoped = when::time_suffix(line);
        if let Some(topic) = commands::earlier_answer(scoped.map_or(line, |(s, _)| s)) {
            let period = scoped.map(|(_, t)| t).or_else(|| {
                line.contains(" last time about ")
                    .then_some(when::When::Previous)
            });
            return self.answer_about(topic, period).map(Some);
        }
        if let Some(ask) = when::ask(line) {
            return self.timed_quote(ask);
        }
        let recap = matches!(
            line,
            "what did we talk about last time"
                | "what we talked about last time"
                | "what did we discuss last time"
                | "what we discussed last time"
                | "what were we talking about last time"
                | "what we were talking about last time"
                | "what was our last conversation about"
                | "what was our previous conversation about"
                | "recap our last conversation"
                | "recap our previous conversation"
                | "recap the last conversation"
                | "recap the previous conversation"
                | "what did we talk about in our last chat"
                | "what was our last chat about"
                | "where did we leave off"
                | "where we left off"
                | "our last conversation"
                | "our last chat"
        );
        let last = matches!(
            line,
            "what was the last thing i told you"
                | "the last thing i told you"
                | "what did i tell you last"
                | "what i told you last"
                | "what was the last thing i told you about"
                | "what did i tell you last time"
                | "what i told you last time"
                | "what did i tell you"
                | "what i told you"
                | "what did i just tell you"
                | "what i just told you"
        );
        let topic = subject(line);

        if !recap && !last && topic.is_none() {
            return Ok(None);
        }
        self.memory.sources.clear();
        let p = self.profile();
        let previous = recap || last && line.ends_with("last time");
        if previous
            && let Some(session) = p
                .history
                .iter()
                .rev()
                .find(|d| d.session != 0 && d.session != p.conversation && usable(d))
                .map(|d| d.session)
        {
            let mut quotes = p
                .history
                .iter()
                .rev()
                .filter(|d| d.session == session && usable(d) && (recap || declarative(&d.request)))
                .take(if recap { 3 } else { 1 })
                .map(|d| clip(d.request.trim(), 170))
                .collect::<Vec<_>>();
            if !quotes.is_empty() {
                quotes.reverse();
                let text = format!(
                    "In conversation {session}, you said “{}”",
                    quotes.join("” Then, “")
                );
                self.memory
                    .sources
                    .push(format!("Your words in local conversation {session}."));
                return Ok(Some(Reply::new(Card::Conversation, text)));
            }
        }
        if !previous {
            let selected = p.active_chat().iter().rev().find(|d| {
                usable(d)
                    && match topic {
                        Some(t) => memory::contains_topic(t, &d.request),
                        None => declarative(&d.request),
                    }
            });
            if let Some(turn) = selected {
                let source = format!("Your words in local conversation {}.", turn.session);
                let text = format!("You said, “{}”", turn.request);
                self.memory.sources.push(source);
                return Ok(Some(Reply::new(Card::Conversation, text)));
            }
        }
        if !p.memory_on || !self.memory.connected() {
            let text = if !p.memory_on {
                "I couldn't find that in the local conversation history. Long-term memory is paused."
            } else {
                "I couldn't find a matching turn in the local conversation history."
            };
            return Ok(Some(Reply::new(Card::Conversation, text)));
        }
        // The imported 0.27 ledger has a single permanent session and no
        // recoverable chat boundaries. Label these words as saved evidence.
        let (op, question) = match topic {
            Some(t) => (Op::Recall(t.to_owned()), None),
            None => (Op::Recent, Some(Inquiry::Latest { previous })),
        };
        self.request_memory(op, question, None).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    #[test]
    fn previous_chat_is_labeled_and_has_no_authority_or_effect_on_the_new_chat() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("missing"),
            None,
            Desktop::new(Detached, true),
        )?;
        for (text, superseded) in [
            ("My notebook is green.", true),
            ("My notebook is blue.", false),
            ("My password is fictional.", false),
            ("Start a terminal", false),
            ("My telescope is named Comet.", false),
        ] {
            h.data().remember_turn(Dialogue {
                request: text.into(),
                answer: "Invented Jupiter".into(),
                superseded,
                ..Default::default()
            });
        }
        assert_eq!(
            h.hear("What did I say about my notebook?").text,
            "You said, “My notebook is blue.”"
        );
        assert_eq!(
            h.hear("What did I say about my telescope?").text,
            "You said, “My telescope is named Comet.”"
        );
        assert!(
            h.hear("What did I say about my notebook computer?")
                .text
                .contains("couldn't find")
        );
        h.hear("New conversation");
        for line in [
            "Do you remember what we talked about last time?",
            "Where did we leave off?",
            "What was our previous conversation about?",
        ] {
            let r = h.hear(line);
            assert_eq!(r.card, Card::Conversation, "{line}");
            assert!(r.spoken.contains("conversation 1") && r.spoken.contains("Comet"));
            assert!(r.spoken.contains("blue") && r.spoken.contains("Start a terminal"));
            for s in ["Jupiter", "green", "fictional"] {
                assert!(!r.text.contains(s), "{s}");
            }
            assert!(h.hear("Show sources").text.contains("conversation 1"));
        }
        assert!(
            h.hear("What did I tell you last time?")
                .text
                .contains("Comet")
        );
        assert_eq!(h.profile().conversation, 2);
        assert!(
            h.profile().active_chat().is_empty()
                && h.profile().jobs.is_empty()
                && h.profile().terminals.is_empty()
        );
        assert!(!h.busy() && !h.has_pending());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
