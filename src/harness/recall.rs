//! Keep all memory I/O on a separate worker. The main loop only queues work
//! and processes a completion for the current turn. Approval lives here.
use super::personal::{Question, declarative};
use super::*;
use crate::memory::{self, Operation as Op, Reply as Answer};
use std::collections::VecDeque;

pub(super) struct PendingRead {
    result: memory::Ticket,
    turn: u64,
    owner: Option<(u64, u64)>,
    cancel: Cancel,
    background: bool,
    erasing: bool,
    question: Option<Question>,
}

#[derive(Default)]
pub(super) struct Recall {
    client: Option<memory::Client>,
    pending: VecDeque<PendingRead>,
    pub sources: Vec<String>,
    pub turn: u64,
    failed: bool,
}
impl Recall {
    pub fn busy(&self) -> bool {
        !self.pending.is_empty()
    }
    pub(super) fn erasing(&self) -> bool {
        self.pending.iter().any(|p| p.erasing)
    }
    pub fn connected(&self) -> bool {
        self.client.is_some()
    }
    pub fn interrupt(&mut self) {
        self.turn += 1;
        for p in &self.pending {
            if !p.background {
                p.cancel.store(true, Ordering::Release);
            }
        }
        self.sources.clear();
    }
}

impl Harness {
    pub fn attach_memory(&mut self, runtime: PathBuf) {
        self.memory.client = Some(memory::Client::connect(
            runtime,
            self.store.dir.join("mnemosyne/memory"),
            self.profile().memory_on,
        ));
    }

    fn request_memory(
        &mut self,
        action: Op,
        question: Option<Question>,
        owner: Option<(u64, u64)>,
    ) -> Result<Reply> {
        if !self.profile().memory_on && !matches!(action, Op::Status) {
            return Err("Memory is paused. Say turn on memory first.".into());
        }
        let background = matches!(action, Op::Observe { .. });
        let erasing = matches!(action, Op::Erase(_));
        let progress = match &action {
            Op::Remember(_) | Op::Reviewed(_) => "Saving memory…",
            Op::Preview(_) => "Checking what would be forgotten…",
            Op::Erase(_) => "Forgetting…",
            _ => "Checking memory…",
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let result = self
            .memory
            .client
            .as_ref()
            .ok_or("Mnemosyne is unavailable")?
            .submit(action, Some(cancel.clone()))?;
        self.memory.pending.push_back(PendingRead {
            result,
            turn: self.memory.turn,
            cancel,
            background,
            erasing,
            question,
            owner,
        });
        Ok(Reply::silent(Card::Memory, progress))
    }

    pub(super) fn save_approved(
        &mut self,
        text: String,
        owner: Option<(u64, u64)>,
    ) -> Result<Reply> {
        self.request_memory(Op::Reviewed(text), None, owner)
    }
    pub(super) fn erase_approved(&mut self, preview: memory::Erasure) -> Result<Reply> {
        self.stop_chat()?;
        self.session.clear();
        self.request_memory(Op::Erase(preview), None, None)
    }
    pub(super) fn observe(&mut self, turn: &Dialogue, id: u64, run: u64) {
        if !self.profile().memory_on
            || !self.profile().record_turns
            || !self.memory.connected()
            || sensitive(&normal(&turn.request))
            || sensitive(&normal(&turn.answer))
        {
            return;
        }
        let session = format!("voice-{}", self.profile().conversation);
        let op = Op::Observe {
            session: session.clone(),
            id: format!("burnos-{session}-{id}-{run}"),
            request: turn.request.clone(),
            answer: turn.answer.clone(),
        };
        if self.request_memory(op, None, None).is_err() {
            self.memory.failed = true;
        }
    }

    pub(super) fn lookup(&self, job: &Job, cancel: &Cancel) -> Option<memory::Ticket> {
        if job.role != Role::Talk || !self.profile().memory_on || sensitive(&normal(&job.goal)) {
            return None;
        }
        let client = self.memory.client.as_ref()?;
        let mut query = job.goal.clone();
        if self.profile().record_turns
            && query.split_whitespace().count() < 5
            && let Some(last) = self.profile().recent_chat().last()
            && last.allow_lookup
            && !sensitive(&normal(&last.request))
        {
            query = format!("{} {}", clip(&last.request, 160), query);
        }
        client
            .submit(
                Op::Conversation {
                    query,
                    session: format!("voice-{}", self.profile().conversation),
                },
                Some(cancel.clone()),
            )
            .ok()
    }

    pub(super) fn poll_memory(&mut self) -> Result<Option<Reply>> {
        while let Some(first) = self.memory.pending.front() {
            let result = match first.result.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::TryRecvError::Disconnected) => Err("Memory worker stopped".into()),
            };
            let request = self.memory.pending.pop_front().unwrap();
            if request.background {
                self.memory.failed |= result.is_err();
                continue;
            }
            let active = request.turn == self.memory.turn
                && !self.muted
                && self.awake
                && !self.dictating
                && !self.input_off
                && !self.has_pending()
                && !request.cancel.load(Ordering::Acquire);
            if let Some(owner) = request.owner {
                self.settle(
                    owner,
                    matches!(result, Ok(Answer::Saved(_))),
                    if result.is_ok() {
                        "Mnemosyne saved the approved proposal.".into()
                    } else {
                        "Memory save unconfirmed.".into()
                    },
                )?;
            }
            // Once confirmed, an erasure may finish even if the user started
            // another turn. Remove affected cached text in that case too.
            if let Ok(Answer::Erased { query, sources, .. }) = &result {
                self.scrub_conversation(query, sources)?;
            }
            if !active {
                continue;
            }
            let answer = result.map_err(
                |_| "Memory could not confirm that request. Check memory status and review again.",
            )?;
            let mut reply = match answer {
                Answer::Ready { tools } => {
                    let status = if !self.profile().memory_on {
                        "paused"
                    } else if self.profile().record_turns {
                        "on for conversations and saved facts"
                    } else {
                        "on for explicit memories only"
                    };
                    let warning = if self.memory.failed {
                        " A previous turn may not have been saved."
                    } else {
                        ""
                    };
                    let mut r =
                        Reply::new(Card::Memory, format!("Mnemosyne is {status}.{warning}"));
                    if warning.is_empty() {
                        r.view = View::Facts {
                            rows: vec![
                                ("Service", "Mnemosyne".into()),
                                ("Recording", status.into()),
                                ("Version", memory::VERSION.into()),
                                ("Available tools", tools.to_string()),
                            ],
                            hint: "Say “Show my preferences” or “Pause memory”",
                        }
                    }
                    r.text.push_str(&format!(
                        "\nLocal  ·  {}  ·  {tools} tools",
                        memory::VERSION
                    ));
                    r
                }
                Answer::Review(preview) => {
                    if preview.count == 0 {
                        Reply::new(Card::Memory, "No matching memories.")
                    } else {
                        let mut examples = preview.examples.clone();
                        examples.dedup();
                        let noun = if preview.count == 1 {
                            "record"
                        } else {
                            "records"
                        };
                        let summary = format!(
                            "Forget {} matching {noun} about “{}” and remove matching chat turns? {}",
                            preview.count,
                            preview.query,
                            examples.join(" · ")
                        );
                        self.review(Action::EraseMemory(preview), summary)
                    }
                }
                Answer::Erased { count, .. } => Reply::new(
                    Card::Memory,
                    format!(
                        "Removed {count} matching {}. I checked that no matches remain.",
                        if count == 1 { "record" } else { "records" }
                    ),
                ),
                Answer::Preference { cid, active } => {
                    self.memory.sources = vec![format!("Your preference. Source {}", &cid[..12])];
                    Reply::new(
                        Card::Memory,
                        if active {
                            "Saved your preference."
                        } else {
                            "Saved your words, but couldn't confirm the profile update."
                        },
                    )
                }
                Answer::Saved(cid) => {
                    self.memory.sources =
                        vec![format!("Saved on this device. Source {}", &cid[..12])];
                    Reply::new(Card::Memory, "Remembered on this device.")
                }
                Answer::Hits(mut hits) => {
                    hits.retain(|h| h.kind != memory::Origin::User || declarative(&h.text));
                    let body = if let Some(question) = request.question {
                        self.personal_answer(&question, &hits)
                    } else if hits.is_empty() {
                        self.memory.sources.clear();
                        "I couldn't find a matching memory.".into()
                    } else {
                        self.memory.sources = hits.iter().map(|h| h.source()).collect();
                        hits.into_iter()
                            .map(|h| {
                                if h.kind == memory::Origin::Proposal {
                                    format!("Approved suggestion. {}", h.text)
                                } else {
                                    h.text
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    Reply::new(Card::Memory, body)
                }
                Answer::Observed { .. } => continue,
            };
            if reply.card != Card::Approval && reply.spoken.len() > 300 {
                reply.spoken = clip(&reply.text, 300);
            }
            return Ok(Some(reply));
        }
        Ok(None)
    }

    fn scrub_conversation(&mut self, query: &str, sources: &[String]) -> Result<()> {
        // Respect Mnemosyne's phrase-or-content-word erasure preview. Drop
        // answers based on an erased source even if they paraphrased it.
        let q = normal(query);
        let stop = "a an the and or of to in on at for from with by about is are was were be been my our your me i we you it its this that these those where when what which who how please forget erase";
        let words = q
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty() && !stop.split_whitespace().any(|w| w == *s))
            .collect::<Vec<_>>();
        self.session.clear();
        let p = self.data();
        let linked: Vec<String> = p
            .jobs
            .iter()
            .filter(|j| {
                j.role == Role::Talk
                    && j.evidence
                        .iter()
                        .any(|line| sources.iter().any(|id| line.ends_with(id)))
            })
            .map(|j| j.goal.clone())
            .collect();
        let matches = |s: &str| {
            if linked.iter().any(|goal| goal == s) {
                return true;
            }
            let s = normal(s);
            s.contains(&q)
                || !words.is_empty()
                    && words
                        .iter()
                        .all(|w| s.split(|c: char| !c.is_alphanumeric()).any(|v| v == *w))
        };
        p.history
            .retain(|h| !matches(&h.request) && !matches(&h.answer));
        p.new_conversation()?;
        p.jobs
            .retain(|j| j.role != Role::Talk || (!matches(&j.goal) && !matches(&j.result)));
        p.facts.retain(|f| !matches(&f.text));
        self.memory.sources.clear();
        self.readback = None;
        self.store.save()
    }

    fn personal_answer(&mut self, question: &Question, hits: &[memory::Hit]) -> String {
        let hit = hits
            .iter()
            .filter(|h| question.matches(&h.text))
            .max_by_key(|h| &h.created_at);
        let local = self.profile().active_chat();
        let current = local
            .iter()
            .rev()
            .find(|d| question.matches(&d.request))
            .map(|d| d.request.clone());
        let legacy = self
            .profile()
            .memory_on
            .then(|| {
                self.profile()
                    .facts
                    .iter()
                    .rev()
                    .find(|f| f.source == "explicit user request" && question.matches(&f.text))
                    .map(|f| f.text.clone())
            })
            .flatten();
        self.memory.sources.clear();
        if let Some(h) = hit
            && (current.is_none()
                || self.profile().record_turns
                || current.as_deref() == Some(&h.text))
        {
            self.memory.sources.push(h.source());
            question.answer(Some(&h.text))
        } else if let Some(text) = current {
            self.memory
                .sources
                .push("You said this in our current conversation.".into());
            question.answer(Some(&text))
        } else if let Some(text) = legacy {
            self.memory
                .sources
                .push("You saved this in the local BurnOS 2 profile.".into());
            question.answer(Some(&text))
        } else {
            question.answer(None)
        }
    }

    pub(super) fn ask_personal(&mut self, question: Question) -> Result<Reply> {
        self.stop_chat()?;
        if self.memory.connected() && self.profile().memory_on {
            return self.request_memory(Op::Recall(question.topic.clone()), Some(question), None);
        }
        Ok(Reply::new(
            Card::Memory,
            self.personal_answer(&question, &[]),
        ))
    }

    pub(super) fn memory_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let card = |s: &str| Some(Reply::new(Card::Memory, s));
        if matches!(
            line,
            "memory status"
                | "check memory"
                | "memory settings"
                | "is memory on"
                | "is memory working"
                | "is mnemosyne connected"
        ) {
            if !self.profile().memory_on {
                return Ok(card(
                    "Long-term memory is paused. Say turn on memory to resume.",
                ));
            }
            if !self.memory.connected() {
                return Ok(card(
                    "Mnemosyne is not packaged here. Only this local profile is available.",
                ));
            }
            return self.request_memory(Op::Status, None, None).map(Some);
        }
        if matches!(
            line,
            "turn off memory" | "pause memory" | "stop using memory" | "disable memory"
        ) {
            self.stop_chat()?;
            self.memory.interrupt();
            self.session.clear();
            self.data().memory_on = false;
            self.data().new_conversation()?;
            self.store.save()?;
            return Ok(card(
                "Long-term memory is paused. Local chat history stays on this device.",
            ));
        }
        if matches!(
            line,
            "turn on memory" | "resume memory" | "enable memory" | "use mnemosyne"
        ) {
            self.data().memory_on = true;
            self.store.save()?;
            return self.memory_command("memory status", "");
        }
        if matches!(
            line,
            "only remember what i ask"
                | "only save explicit memories"
                | "stop remembering conversations"
                | "remember conversations"
                | "save conversations"
        ) {
            let on = matches!(line, "remember conversations" | "save conversations");
            self.data().record_turns = on;
            self.store.save()?;
            return Ok(card(if on {
                "When memory is on, completed chats will go to Mnemosyne."
            } else {
                "I'll only save memories when you ask."
            }));
        }
        if matches!(
            line,
            "show sources"
                | "memory sources"
                | "where did you learn that"
                | "where did you get that"
                | "how do you know that"
        ) {
            if self.memory.sources.is_empty() {
                return Ok(card("I don't have a memory source for that."));
            }
            return Ok(card(&self.memory.sources.join("\n")));
        }
        let op = if let Some(fact) = suffix(
            line,
            &["remember that ", "remember ", "save a memory that "],
        ) {
            // Match commands case-insensitively, but save names and wording as spoken.
            let count = fact.split_whitespace().count();
            let original = raw
                .split_whitespace()
                .rev()
                .take(count)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" ");
            let text = if normal(&original) == fact {
                original
            } else {
                fact.to_owned()
            };
            Op::Remember(text)
        } else if let Some(topic) = suffix(line, &["forget about ", "forget "]) {
            Op::Preview(topic.into())
        } else if matches!(
            line,
            "show my preferences"
                | "list preferences"
                | "what are my preferences"
                | "memory preferences"
        ) {
            Op::Preferences
        } else if matches!(
            line,
            "show approved suggestions" | "show saved suggestions" | "list saved suggestions"
        ) {
            Op::Proposals
        } else if matches!(
            line,
            "what do you remember"
                | "show memory"
                | "list memories"
                | "show memories"
                | "what do you know about me"
        ) {
            Op::Recent
        } else if let Some(topic) = suffix(
            line,
            &[
                "recall ",
                "what do you remember about ",
                "what did i tell you about ",
                "what do you know about my ",
            ],
        ) {
            Op::Recall(topic.into())
        } else {
            return Ok(None);
        };
        if !self.profile().memory_on {
            return Ok(card(
                "Long-term memory is paused. Say turn on memory to resume.",
            ));
        }
        if !self.memory.connected() {
            return Ok(None);
        }
        self.stop_chat()?;
        self.request_memory(op, None, None).map(Some)
    }
}
