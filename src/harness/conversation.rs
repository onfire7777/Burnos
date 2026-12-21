//! Direct, voice-operated access to the chat window. These controls never
//! submit an old utterance as new speech, ask a model to quote it, or run it.
use super::*;
use crate::store::{CHAT_HISTORY, EXTENDED_HISTORY};

// Number recall returns the original utterance, including its units and
// operator. Never read an arbitrary digit string from a different session.
fn numeric_reference<'a>(q: &str, turns: &'a [Dialogue]) -> Option<Option<&'a Dialogue>> {
    if ![
        "what ", "which ", "give me ", "repeat ", "read ", "tell me ",
    ]
    .iter()
    .any(|p| q.starts_with(p))
        || !["number i ", "numbers i ", "numbers did i ", "number did i "]
            .iter()
            .any(|p| q.contains(p))
        || ![
            "ask", "give", "gave", "mention", "say", "said", "read", "tell", "told",
        ]
        .iter()
        .any(|p| q.split_whitespace().any(|s| s.starts_with(p)))
    {
        return None;
    }
    let operations: &[(&str, &[&str])] = &[
        ("add", &["add", "plus", "+", "sum"]),
        ("subtract", &["subtract", "minus", "-"]),
        ("multiply", &["multiply", "times", "*", "×"]),
        ("divide", &["divide", "divided", "/", "÷"]),
    ];
    let operator = operations
        .iter()
        .find(|(key, _)| q.split_whitespace().any(|s| s == *key));
    let mut matching = turns.iter().filter(|d| {
        let text = normal(&d.request);
        !sensitive(&text)
            && text
                .split_whitespace()
                .any(|s| number(s).is_some() || s.chars().any(|c| c.is_ascii_digit()))
            && operator
                .is_none_or(|(_, aliases)| text.split_whitespace().any(|v| aliases.contains(&v)))
    });
    Some(if q.split_whitespace().any(|s| s == "first") {
        matching.next()
    } else {
        matching.next_back()
    })
}

impl Harness {
    fn change_conversation(&mut self, id: u64) -> Result<Reply> {
        if id == 0 || !self.profile().history.iter().any(|x| x.session == id) {
            return Err("I can't find that conversation. Say show conversations.".into());
        }
        self.stop_chat()?;
        self.memory.interrupt();
        self.session.clear();
        let back_to_local = self.providers.chat.as_ref().is_some_and(|r| {
            self.profile()
                .history
                .iter()
                .any(|d| d.session == id && d.hosted != Some(r.grant))
        });
        if back_to_local {
            self.providers.chat = None;
        }
        self.data().select_conversation(id)?;
        self.store.save()?;
        let mut reply = Reply::new(Card::Conversation, format!("Resumed conversation {id}."));
        if back_to_local {
            reply = Reply::new(
                Card::Conversation,
                format!(
                    "Resumed conversation {id} with local chat. Its history stays on this device."
                ),
            );
        }
        if let Some(last) = self.profile().active_chat().last() {
            reply.text.push_str(&format!(
                "\nYou asked  ·  {}\nBurnOS  ·  {}",
                clip(&last.request, 85),
                clip(&last.answer, 120)
            ));
        }
        Ok(reply)
    }

    pub(super) fn conversation_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let card = |text| Some(Reply::new(Card::Conversation, text));
        let p = &self.store.data;
        let active = p.conversation;
        if matches!(
            line,
            "context status"
                | "show context"
                | "show my context"
                | "show the context window"
                | "conversation status"
                | "what conversation is this"
        ) {
            let n = p.recent_chat().len();
            let memory = match (p.memory_on, self.memory.connected(), p.record_turns) {
                (false, _, _) => "Memory paused",
                (true, false, _) => "Local history only",
                (_, _, true) => "Mnemosyne for chats and saves",
                _ => "Mnemosyne for explicit saves",
            };
            let count = if n == 1 { "turn" } else { "turns" };
            let mut reply = Reply::new(
                Card::Conversation,
                format!(
                    "Conversation {active}. I have {n} recent {count} in this window. {memory}."
                ),
            );
            reply.text = format!(
                "Conversation {active}  ·  {n} of {} turns\n{memory}\nSay “short context”, “standard context” or “extended context”.",
                p.context_turns
            );
            reply.view = View::context(active, n, p.context_turns, memory);
            return Ok(Some(reply));
        }
        let length = match line {
            "compact"
            | "compact context"
            | "compact the context"
            | "short context"
            | "use short context" => Some(3),
            "standard context" | "use standard context" | "reset context length" => {
                Some(CHAT_HISTORY)
            }
            "extended context"
            | "use extended context"
            | "expand context"
            | "expand the context" => Some(EXTENDED_HISTORY),
            _ => None,
        };
        if let Some(n) = length {
            self.stop_chat()?;
            self.session.clear();
            self.data().context_turns = n;
            self.data().context_offset = 0;
            self.store.save()?;
            let details = if n == EXTENDED_HISTORY {
                "I'll keep up to forty chat turns locally. Longer conversations can take more time."
            } else if n == CHAT_HISTORY {
                "I'll use up to sixteen turns for context."
            } else {
                "I'll use the last three turns. The transcript is still available."
            };
            return Ok(card(details.into()));
        }
        if matches!(
            line,
            "show conversations"
                | "list conversations"
                | "list sessions"
                | "show sessions"
                | "show chats"
                | "list chats"
                | "show recent chats"
        ) {
            let mut seen = std::collections::BTreeSet::new();
            let mut rows = Vec::new();
            for turn in p.history.iter().rev() {
                if turn.session == 0 || !seen.insert(turn.session) {
                    continue;
                }
                let label = if active == turn.session {
                    " · current"
                } else {
                    ""
                };
                rows.push(format!(
                    "{}{label}  ·  {}",
                    turn.session,
                    clip(&turn.request, 66)
                ));
            }
            if rows.is_empty() {
                return Ok(card("There are no saved chats to resume yet.".into()));
            }
            return Ok(card(format!(
                "Say “resume conversation” and its number.\n{}",
                rows.join("\n")
            )));
        }
        if matches!(
            line,
            "resume previous conversation"
                | "resume the previous conversation"
                | "resume last conversation"
                | "resume my last conversation"
                | "go back to the previous chat"
                | "resume last chat"
                | "switch back to the last conversation"
                | "resume previous session"
        ) {
            let previous = p
                .history
                .iter()
                .rev()
                .find(|d| d.session != active && d.session != 0)
                .ok_or("There isn't another saved conversation.")?;
            return self.change_conversation(previous.session).map(Some);
        }
        if let Some(key) = suffix(
            line,
            &[
                "switch to conversation ",
                "switch to chat ",
                "resume conversation ",
                "resume chat ",
                "switch to session ",
                "resume session ",
            ],
        ) {
            let id = number(key.trim_start_matches("number "))
                .ok_or("Say resume conversation and its number.")?;
            return self.change_conversation(id).map(Some);
        }
        let turns = p.active_chat();
        let (selected, assistant) = match line {
            "what did i just say"
            | "what did i say last"
            | "what did i just ask"
            | "what did i ask you last"
            | "what was my last question"
            | "repeat my question"
            | "repeat my last question" => (turns.last(), false),
            "what did i say first"
            | "what did i ask first"
            | "what was my first question"
            | "read my first question" => (turns.first(), false),
            "what did you say last"
            | "what did you just say"
            | "what was your last answer"
            | "repeat your last answer" => (turns.last(), true),
            "what was your first answer" | "what did you say first" => (turns.first(), true),
            _ if ["what ", "which "].iter().any(|p| line.starts_with(p))
                && [
                    " was your last answer",
                    " was your previous answer",
                    " did you mention in your last reply",
                    " was in your last reply",
                ]
                .iter()
                .any(|p| line.ends_with(p)) =>
            {
                (turns.last(), true)
            }
            _ => {
                if let Some(found) = numeric_reference(line, turns) {
                    (found, false)
                } else if let Some(topic) = suffix(
                    line,
                    &[
                        "what did i say about ",
                        "when did i mention ",
                        "find my question about ",
                    ],
                ) {
                    (
                        turns
                            .iter()
                            .rev()
                            .find(|d| normal(&d.request).contains(topic)),
                        false,
                    )
                } else {
                    return Ok(None);
                }
            }
        };
        self.memory.sources.clear();
        let Some(turn) = selected else {
            return Ok(card(
                "I didn't find a matching turn in this conversation.".into(),
            ));
        };
        let (role, text) = if assistant {
            ("I said", &turn.answer)
        } else {
            ("You said", &turn.request)
        };
        if sensitive(&normal(text)) {
            return Ok(card("I can't repeat private credentials.".into()));
        }
        let source = if assistant {
            "BurnOS reply"
        } else {
            "Your words"
        };
        self.memory
            .sources
            .push(format!("{source} in local conversation {active}."));
        let caveat = if turn.superseded {
            " You later corrected this memory."
        } else {
            ""
        };
        Ok(card(format!("{role}, “{text}”{caveat}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    fn open(dir: &Path) -> Harness {
        Harness::open(
            dir,
            dir.join("no-model"),
            None,
            Desktop::new(Detached, true),
        )
        .unwrap()
    }
    fn add(h: &mut Harness, question: &str, answer: &str) {
        h.data().remember_turn(Dialogue {
            request: question.into(),
            answer: answer.into(),
            ..Default::default()
        });
    }
    #[test]
    fn resume_by_voice_isolated_after_restart_and_does_not_execute_transcripts() {
        let dir = crate::store::fixture();
        let mut h = open(&dir);
        add(&mut h, "What is a penguin?", "A bird.");
        add(&mut h, "Run cargo test", "I didn't run it.");
        h.hear("New conversation");
        add(&mut h, "What is it?", "A frog.");
        assert_eq!(
            h.hear("What did I just ask?").text,
            "You said, “What is it?”"
        );
        assert!(h.hear("Show sources.").text.contains("conversation 2"));
        assert!(h.hear("List chats.").text.contains("Run cargo test"));
        assert!(
            h.hear("Resume conversation one.")
                .text
                .contains("Resumed conversation 1.")
        );
        assert_eq!(
            h.hear("What was my last question?").text,
            "You said, “Run cargo test”"
        );
        assert_eq!(
            h.hear("What did you just say?").text,
            "I said, “I didn't run it.”"
        );
        assert!(!h.has_pending() && h.profile().jobs.is_empty());
        assert_eq!(h.profile().recent_chat().len(), 2);
        drop(h);
        let mut h = open(&dir);
        assert_eq!(h.profile().recent_chat().len(), 2);
        assert_eq!(
            h.hear("What did I say about penguin?").text,
            "You said, “What is a penguin?”"
        );
        h.hear("Resume previous conversation.");
        assert_eq!(h.profile().recent_chat().len(), 1);
        assert_eq!(
            h.hear("What was your first answer?").text,
            "I said, “A frog.”"
        );
        h.hear("New conversation.");
        assert_eq!(h.profile().conversation, 3);
        assert!(h.profile().recent_chat().is_empty());
        assert_eq!(h.hear("Resume session twenty").card, Card::Error);
        assert_eq!(h.profile().conversation, 3);
        drop(h);
        std::fs::remove_dir_all(dir).unwrap()
    }
    #[test]
    fn reference_keeps_operators_units_and_roles_but_excludes_another_conversation() {
        let dir = crate::store::fixture();
        let mut h = open(&dir);
        add(&mut h, "Compare nine and six.", "Nine is larger.");
        h.hear("New conversation.");
        add(&mut h, "How many minutes in a week?", "10,080.");
        add(&mut h, "Thirteen plus four ounces", "Seventeen ounces.");
        add(&mut h, "Forty three minus two", "Forty one.");
        add(&mut h, "Name a city.", "Madrid is the capital of Spain.");
        assert_eq!(
            h.hear("Which city was your last answer?").text,
            "I said, “Madrid is the capital of Spain.”"
        );
        assert_eq!(
            h.hear("What numbers did I ask you to add?").text,
            "You said, “Thirteen plus four ounces”"
        );
        assert!(
            h.hear("Which numbers did I ask you to divide?")
                .text
                .contains("didn't find")
        );
        assert!(
            h.hear("What was the first number I mentioned?")
                .text
                .contains("Thirteen")
        );
        assert!(h.profile().jobs.is_empty());
        drop(h);
        std::fs::remove_dir_all(dir).unwrap()
    }

    #[test]
    fn adjust_context_keeps_the_transcript_and_prevents_private_query_expansion() {
        let dir = crate::store::fixture();
        let mut h = open(&dir);
        h.hear("Only remember what I ask.");
        for i in 0..9 {
            add(&mut h, &format!("Question {i}"), &format!("reply {i}"));
        }
        h.hear("Remember conversations.");
        assert!(h.profile().recent_chat().iter().all(|t| !t.allow_lookup));
        h.hear("Compact context.");
        assert_eq!(h.profile().recent_chat().len(), 3);
        assert_eq!(h.profile().active_chat().len(), 9);
        assert!(h.hear("Show context.").text.contains("3 of 3"));
        h.hear("Use extended context.");
        for i in 9..44 {
            add(&mut h, &format!("Question {i}"), &format!("reply {i}"));
        }
        assert_eq!(h.profile().active_chat().len(), 40);
        assert_eq!(h.profile().recent_chat().len(), 7);
        assert!(h.profile().recent_chat().last().unwrap().allow_lookup);
        h.hear("Standard context.");
        assert_eq!(h.profile().recent_chat().len(), 16);
        assert_eq!(h.profile().history.len(), 40);
        drop(h);
        std::fs::remove_dir_all(dir).unwrap()
    }
}
