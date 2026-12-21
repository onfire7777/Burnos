//! Time phrases refer to the speaker's actual retained turns. No model
//! answer, inferred fact or topical match can supply a missing timestamp.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum When {
    Recent,
    Previous,
    BeforeLaunch,
    ThisLaunch,
}
use When::*;

pub(super) struct RecallTime<'a> {
    when: When,
    topic: Option<&'a str>,
}

pub(super) fn time_suffix(line: &str) -> Option<(&str, When)> {
    for (time, endings) in [
        (
            Previous,
            &[
                " last time",
                " in our last conversation",
                " in our previous conversation",
                " in the last conversation",
                " in our last chat",
                " in the last chat",
                " in our previous chat",
            ][..],
        ),
        (
            BeforeLaunch,
            &[
                " before i restarted burnos",
                " before i restarted burn os",
                " before restarting",
                " before this launch",
                " before i reopened burnos",
                " before you restarted",
            ],
        ),
        (
            ThisLaunch,
            &[
                " since you started",
                " since i opened burnos",
                " since i opened burn os",
                " since i reopened burnos",
                " since i restarted",
                " during this launch",
            ],
        ),
        (Recent, &[" in this chat", " in this conversation"]),
    ] {
        if let Some(prefix) = endings.iter().find_map(|s| line.strip_suffix(s)) {
            return Some((prefix, time));
        }
    }
    None
}

fn object(line: &str) -> Option<(&str, bool)> {
    let s = line
        .strip_prefix("what ")
        .or_else(|| line.strip_prefix("which "))?;
    let (subject, action) = s.split_once(" did i ")?;
    let act = action.strip_prefix("just ").unwrap_or(action);
    if matches!(
        act,
        "give you" | "tell you" | "share with you" | "mention" | "say" | "send you" | "call it"
    ) && !subject.is_empty()
        && !matches!(subject, "thing" | "things")
        && subject.split_whitespace().count() <= 7
    {
        return Some((subject, act != action));
    }
    None
}

pub(super) fn ask(line: &str) -> Option<RecallTime<'_>> {
    let scoped = time_suffix(line);
    let (prefix, when) = scoped.unwrap_or((line, Recent));
    if let Some((topic, just)) = object(prefix) {
        return Some(RecallTime {
            when: if just && scoped.is_none() {
                ThisLaunch
            } else {
                when
            },
            topic: Some(topic),
        });
    }
    scoped?;
    let topic = if matches!(
        prefix,
        "what did i say"
            | "what i said"
            | "what did i tell you"
            | "what i told you"
            | "what was the last thing i told you"
            | "the last thing i told you"
            | "what did i mention"
    ) {
        None
    } else {
        Some(super::past::subject(prefix)?)
    };
    Some(RecallTime { when, topic })
}

pub(super) fn in_period(p: &Profile, period: When) -> impl Fn(&Dialogue) -> bool + use<> {
    let current = p.conversation;
    let prior = p
        .history
        .iter()
        .rev()
        .find(|d| {
            d.session != 0
                && super::past::usable(d)
                && (d.session != p.conversation || !d.this_launch)
        })
        .map(|t| t.session);
    move |d: &Dialogue| match period {
        Previous => {
            prior.is_some_and(|prev| prev == d.session && (prev != current || !d.this_launch))
        }
        BeforeLaunch => !d.this_launch,
        ThisLaunch => d.this_launch && d.session == current,
        Recent => d.session == current,
    }
}
impl Harness {
    pub(super) fn timed_quote(&mut self, ask: RecallTime<'_>) -> Result<Option<Reply>> {
        self.memory.sources.clear();
        let p = self.profile();
        let in_scope = in_period(p, ask.when);
        let found = p.history.iter().rev().find(|d| {
            in_scope(d)
                && super::past::usable(d)
                && declarative(&d.request)
                && ask
                    .topic
                    .is_none_or(|topic| memory::contains_topic(topic, &d.request))
        });
        if let Some(turn) = found {
            let period = if turn.this_launch {
                "During this launch"
            } else {
                "Before this launch"
            };
            let text = format!("{period}, you said “{}”", turn.request);
            let source = format!(
                "Your words in local conversation {}. {period}.",
                turn.session
            );
            self.memory.sources.push(source);
            return Ok(Some(Reply::new(Card::Conversation, text)));
        }
        // A legacy ledger without chat boundaries can still provide an
        // attributed latest statement. Never label it as a particular chat.
        if let Some(topic) = ask.topic {
            if ask.when == Recent && p.memory_on && self.memory.connected() {
                return self
                    .request_memory(Op::Recall(topic.to_owned()), None, None)
                    .map(Some);
            }
        } else if ask.when == Previous
            && !p.history.iter().any(&in_scope)
            && p.memory_on
            && self.memory.connected()
        {
            return self
                .request_memory(Op::Recent, Some(Inquiry::Latest { previous: true }), None)
                .map(Some);
        }
        Ok(Some(Reply::new(
            Card::Conversation,
            "I don't know. I couldn't verify that in your words from that time.",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    #[test]
    fn previous_label_is_sourced_and_a_barcode_is_never_inferred() -> Result<()> {
        let dir = crate::store::fixture();
        let open = || {
            Harness::open(
                &dir,
                dir.join("missing"),
                None,
                Desktop::new(Detached, true),
            )
        };
        let add = |h: &mut Harness, text: &str| {
            h.data().remember_turn(Dialogue {
                request: text.into(),
                answer: "The barcode is amber 1234".into(),
                ..Default::default()
            });
        };
        let mut h = open()?;
        add(&mut h, "My temporary label was amber 7319.");
        let answer = h.hear("What temporary label did I just give you?");
        assert!(
            answer.text.contains("During this launch") && answer.text.contains("amber 7319"),
            "{answer:?}"
        );
        assert!(h.hear("Show sources").text.contains("conversation 1"));
        h.store.save()?;
        drop(h);
        let mut h = open()?;
        add(&mut h, "My temporary label was purple 3904.");
        for (line, expected, forbidden) in [
            (
                "What temporary label did I give you in our last conversation?",
                "amber 7319",
                "purple",
            ),
            (
                "What did I say about the temporary label last time?",
                "amber 7319",
                "purple",
            ),
            (
                "Which label did I give you before restarting?",
                "amber 7319",
                "purple",
            ),
            (
                "What temporary label did I just give you?",
                "purple 3904",
                "amber",
            ),
            (
                "What did I tell you since you started?",
                "purple 3904",
                "amber",
            ),
            (
                "What barcode did I give you in our last conversation?",
                "don't know",
                "amber",
            ),
        ] {
            let r = h.hear(line);
            assert!(
                r.card == Card::Conversation
                    && r.text.contains(expected)
                    && !r.text.contains(forbidden),
                "{line} {r:?}"
            );
        }
        assert!(h.hear("Show sources").text.contains("don't have"));
        assert!(h.profile().jobs.is_empty() && !h.busy() && !h.has_pending());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
