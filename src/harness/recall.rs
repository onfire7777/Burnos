//! Keep all memory I/O on a separate worker. The main loop only queues work
//! and processes a completion for the current turn. Approval lives here.
use super::personal::{Question, declarative};
use super::*;
use crate::memory::{self, Operation as Op, Reply as Answer};
use crate::store::Observation;
use std::collections::VecDeque;
pub(super) mod brief;
mod choices;
mod delivery;
mod past;
mod remove;
mod skills;
mod when;

enum Inquiry {
    VoicePreferences,
    Personal(Question),
    Topic(String),
    Brief(String),
    Latest { previous: bool },
}

pub(super) struct PendingRead {
    result: memory::Ticket,
    turn: u64,
    owner: Option<(u64, u64)>,
    cancel: Cancel,
    observation: Option<Observation>,
    changing: bool,
    saved_words: Option<String>,
    question: Option<Inquiry>,
}

#[derive(Default)]
pub(super) struct Recall {
    client: Option<memory::Client>,
    pending: VecDeque<PendingRead>,
    pub sources: Vec<String>,
    selected: Option<(Instant, Vec<memory::Hit>)>,
    pub turn: u64,
    delivery: delivery::Delivery,
    skills: skills::Selection,
    discovery: skills::Discovery,
}
impl Recall {
    pub fn busy(&self) -> bool {
        !self.pending.is_empty() || self.discovery.busy()
    }
    pub(super) fn changing(&self) -> bool {
        self.pending.iter().any(|p| p.changing)
    }
    pub(super) fn clear_selection(&mut self) {
        self.selected = None;
    }
    pub(super) fn select(&mut self, hits: Vec<memory::Hit>) {
        self.selected = Some((Instant::now(), hits));
    }
    pub fn connected(&self) -> bool {
        self.client.is_some()
    }
    pub fn interrupt(&mut self) {
        self.turn += 1;
        for p in &self.pending {
            if p.observation.is_none() {
                p.cancel.store(true, Ordering::Release);
            }
        }
        self.sources.clear();
        self.skills = Default::default();
        self.discovery = Default::default();
        self.clear_selection();
    }
}

impl Harness {
    pub fn attach_memory(&mut self, runtime: PathBuf) {
        self.memory.client = Some(memory::Client::connect(
            runtime,
            self.store.dir.join("mnemosyne/memory"),
            self.profile().memory_on,
        ));
        self.deliver_dialogue();
    }

    fn request_memory(
        &mut self,
        action: Op,
        question: Option<Inquiry>,
        owner: Option<(u64, u64)>,
    ) -> Result<Reply> {
        if !self.profile().memory_on && !matches!(action, Op::Status) {
            return Err("Memory is paused. Say turn on memory first.".into());
        }
        let observation = if let Op::Observe { .. } = action {
            self.memory.delivery.sending
        } else {
            None
        };
        let changing = matches!(
            action,
            Op::Erase(_)
                | Op::EraseOne(_)
                | Op::Revise(_)
                | Op::Skills(
                    memory::skills::Request::Remove(_) | memory::skills::Request::Teach(_)
                )
        );
        let saved_words = match &action {
            Op::Remember(words) => Some(words.clone()),
            _ => None,
        };
        let question = match (&action, question) {
            (Op::Recall(topic), None) => Some(Inquiry::Topic(topic.to_owned())),
            (Op::VoicePreferences, None) => Some(Inquiry::VoicePreferences),
            (_, question) => question,
        };
        let progress = match &action {
            Op::Remember(_) | Op::Reviewed(_) => "Saving memory…",
            Op::Verify(_) => "Checking the memory source…",
            Op::Preview(_) => "Checking what would be forgotten…",
            Op::Erase(_) | Op::EraseOne(_) => "Forgetting…",
            Op::Revise(_) => "Updating memory…",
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
            observation,
            changing,
            saved_words,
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
        self.stop_briefs(None)?;
        self.request_memory(Op::Erase(preview), None, None)
    }
    pub(super) fn revise_approved(&mut self, change: memory::Revision) -> Result<Reply> {
        self.stop_chat()?;
        self.session.clear();
        self.stop_briefs(Some(change.source()))?;
        self.request_memory(Op::Revise(change), None, None)
    }

    fn retire_context(&mut self, prior: &memory::Hit) -> Result<()> {
        self.session.clear();
        self.memory.sources.clear();
        self.memory.clear_selection();
        self.readback = None;
        let old = normal(&prior.text);
        let p = self.data();
        for turn in &mut p.history {
            let linked = turn.source_ids.contains(&prior.id)
                || (turn.source_ids.is_empty()
                    && p.jobs.iter().any(|j| {
                        j.role == Role::Talk
                            && j.goal == turn.request
                            && j.result == turn.answer
                            && j.evidence.iter().any(|e| e.ends_with(&prior.id[..12]))
                    }));
            if linked || normal(&turn.request) == old || normal(&turn.answer) == old {
                turn.superseded = true;
                turn.allow_lookup = false;
                turn.pending = None;
            }
        }
        self.store.save()
    }

    pub(super) fn lookup(&self, job: &Job, cancel: &Cancel) -> Option<memory::Ticket> {
        if job.role != Role::Talk || !self.profile().memory_on || sensitive(&normal(&job.goal)) {
            return None;
        }
        let client = self.memory.client.as_ref()?;
        let mut query = job.goal.clone();
        if self.profile().record_turns
            && matches!(
                normal(&query).split_whitespace().next(),
                Some(
                    "what"
                        | "how"
                        | "when"
                        | "where"
                        | "and"
                        | "why"
                        | "which"
                        | "does"
                        | "would"
                        | "is"
                        | "can"
                )
            )
            && (2..5).contains(&query.split_whitespace().count())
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
        if let Some(reply) = self.poll_discovery()? {
            return Ok(Some(reply));
        }
        if self.memory.delivery.due() {
            self.deliver_dialogue();
        }
        while let Some(first) = self.memory.pending.front() {
            let result = match first.result.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::TryRecvError::Disconnected) => Err("Memory worker stopped".into()),
            };
            let request = self.memory.pending.pop_front().unwrap();
            if let Some(marker) = request.observation {
                self.delivered(marker, matches!(result, Ok(Answer::Observed { .. })))?;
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
            if let Ok(Answer::Removed { prior, .. }) = &result {
                self.clear_linked(prior)?;
            }
            if let Ok(Answer::Revised { prior, .. }) = &result {
                self.retire_context(prior)?;
            }
            if !active {
                continue;
            }
            let answer = result.map_err(
                |_| "Memory could not confirm that request. Check memory status and review again.",
            )?;
            if let Answer::ChangeChoice(change) = answer {
                let summary = change.review();
                return Ok(Some(self.review(Action::ReviseMemory(change), summary)));
            }
            if let Some(text) = request.saved_words {
                let (id, kind) = match &answer {
                    Answer::CurrentChoice(previous) => {
                        let setting = memory::Choice::parse(&previous.text)
                            .ok_or("Preference unavailable.")?
                            .setting();
                        return self
                            .describe_choice(setting, Some(previous.clone()))
                            .map(Some);
                    }
                    Answer::Saved(cid) => (cid, memory::Origin::User),
                    Answer::Preference { cid, active } => (
                        cid,
                        if *active {
                            memory::Origin::Preference
                        } else {
                            memory::Origin::User
                        },
                    ),
                    _ => return Err("Expected a save receipt.".into()),
                };
                self.memory.select(vec![memory::Hit {
                    id: id.clone(),
                    text,
                    created_at: "just now".into(),
                    kind,
                }]);
            }
            let mut reply = match answer {
                Answer::EarlierAnswer(value) => {
                    self.memory.sources.clear();
                    self.memory.clear_selection();
                    if let Some(quote) = value {
                        self.memory.sources.push(quote.source());
                        Reply::new(
                            Card::Conversation,
                            format!("I previously answered, “{}”", quote.words()),
                        )
                    } else {
                        Reply::new(
                            Card::Conversation,
                            "I couldn't verify an earlier reply about that.",
                        )
                    }
                }
                Answer::VoicePreference(setting, hit) => self.describe_choice(setting, hit)?,
                Answer::CurrentChoice(_) | Answer::ChangeChoice(_) => {
                    return Err("Unexpected preference receipt.".into());
                }
                Answer::Ready { tools } => {
                    let status = if !self.profile().memory_on {
                        "paused"
                    } else if self.profile().record_turns {
                        "on for conversations and saved facts"
                    } else {
                        "on for explicit memories only"
                    };
                    let warning = self.delivery_status();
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
                        let matches = self.local_topic(&preview.query, &[]);
                        let p = self.profile();
                        let local = p
                            .history
                            .iter()
                            .any(|d| matches(&d.request) || matches(&d.answer))
                            || p.jobs.iter().any(|j| {
                                j.role == Role::Talk && (matches(&j.goal) || matches(&j.result))
                            })
                            || p.facts.iter().any(|f| matches(&f.text));
                        if local {
                            let summary = format!(
                                "I found local history only. Remove the matching chat entries and any waiting saves about “{}”?",
                                preview.query
                            );
                            self.review(Action::EraseMemory(preview), summary)
                        } else {
                            Reply::new(Card::Memory, "No matching memories.")
                        }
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
                Answer::Removed { verified, .. } => Reply::new(
                    Card::Memory,
                    if verified {
                        "Removed that source and linked chat turns. Other mentions stay."
                    } else {
                        "Removal was acknowledged, but I could not verify it. Say show memories."
                    },
                ),
                Answer::Erased { count: 0, .. } => Reply::new(
                    Card::Memory,
                    "Removed matching local chat entries. I checked that no matching records remain in Mnemosyne.",
                ),
                Answer::Erased { count, .. } => Reply::new(
                    Card::Memory,
                    format!(
                        "Removed {count} matching {}. I checked that no matches remain.",
                        if count == 1 { "record" } else { "records" }
                    ),
                ),
                Answer::Revised {
                    current, active, ..
                } => {
                    self.memory.sources = vec![current.source()];
                    self.memory.select(vec![current]);
                    Reply::new(
                        Card::Memory,
                        if active {
                            "Updated your memory. The previous wording is in history."
                        } else {
                            "Your words changed, but I couldn't verify the preference. Say show my preferences."
                        },
                    )
                }
                Answer::Preference { cid, active } => {
                    self.memory.sources = vec![format!("Your preference. Source {}", &cid[..12])];
                    let description = active
                        .then(|| {
                            self.memory
                                .selected
                                .as_ref()?
                                .1
                                .first()
                                .and_then(|h| memory::Choice::parse(&h.text))
                        })
                        .flatten();
                    Reply::new(
                        Card::Memory,
                        if let Some(choice) = description {
                            choice.describe()
                        } else if active {
                            "Saved your preference.".into()
                        } else {
                            "Saved your words, but couldn't confirm the profile update.".into()
                        },
                    )
                }
                Answer::Saved(cid) => {
                    self.memory.sources =
                        vec![format!("Saved on this device. Source {}", &cid[..12])];
                    Reply::new(Card::Memory, "Remembered on this device.")
                }
                Answer::Verified(source) => {
                    let Some(Inquiry::Brief(goal)) = request.question else {
                        return Err("That task changed. Choose the source again.".into());
                    };
                    self.start_brief(source, goal)?
                }
                Answer::Hits(hits)
                    if matches!(request.question, Some(Inquiry::VoicePreferences)) =>
                {
                    self.present_voice_preferences(hits)
                }
                Answer::Hits(mut hits) => {
                    hits.retain(|h| h.kind != memory::Origin::User || declarative(&h.text));
                    if let Some(Inquiry::Topic(topic)) = &request.question {
                        // Mnemosyne may also return context from the same
                        // session. Don't present a neighbour as a match.
                        hits.retain(|hit| memory::contains_topic(topic, &hit.text));
                    }
                    let body = if let Some(Inquiry::Personal(question)) = request.question {
                        self.personal_answer(&question, &hits)
                    } else if let Some(Inquiry::Latest { previous }) = request.question {
                        self.latest_statement(previous, hits)
                    } else if hits.is_empty() {
                        self.memory.sources.clear();
                        "I couldn't find a matching memory.".into()
                    } else {
                        self.memory.sources = hits.iter().map(|h| h.source()).collect();
                        let body = hits
                            .iter()
                            .enumerate()
                            .map(|(n, h)| {
                                let label = if h.kind == memory::Origin::Proposal {
                                    "Approved suggestion. "
                                } else {
                                    ""
                                };
                                format!("{}. {label}{}", n + 1, h.text)
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.memory.select(hits);
                        body
                    };
                    Reply::new(Card::Memory, body)
                }
                Answer::Skills(answer) => self.skill_reply(answer)?,
                Answer::Observed { .. } => continue,
            };
            if reply.card != Card::Approval && reply.spoken.len() > 300 {
                reply.spoken = clip(&reply.text, 300);
            }
            return Ok(Some(reply));
        }
        Ok(None)
    }

    fn local_topic(&self, query: &str, sources: &[String]) -> impl Fn(&str) -> bool + use<> {
        // Respect Mnemosyne's phrase-or-content-word erasure preview. Drop
        // answers based on an erased source even if they paraphrased it.
        let q = normal(query);
        let stop = "a an the and or of to in on at for from with by about is are was were be been my our your me i we you it its this that these those where when what which who how please forget erase";
        let words = q
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty() && !stop.split_whitespace().any(|w| w == *s))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let p = self.profile();
        let linked: Vec<String> = p
            .jobs
            .iter()
            .filter(|j| {
                j.role == Role::Talk
                    && j.evidence
                        .iter()
                        .any(|line| sources.iter().any(|id| line.ends_with(&id[..12])))
            })
            .map(|j| j.goal.clone())
            .collect();
        move |s: &str| {
            if linked.iter().any(|goal| goal == s) {
                return true;
            }
            let s = normal(s);
            s.contains(&q)
                || !words.is_empty()
                    && words
                        .iter()
                        .all(|w| s.split(|c: char| !c.is_alphanumeric()).any(|v| v == *w))
        }
    }
    fn scrub_conversation(&mut self, query: &str, sources: &[String]) -> Result<()> {
        let matches = self.local_topic(query, sources);
        self.session.clear();
        let p = self.data();
        p.history.retain(|h| {
            !matches(&h.request)
                && !matches(&h.answer)
                && !h.source_ids.iter().any(|id| sources.contains(id))
        });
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
            .find(|d| !d.superseded && question.matches(&d.request))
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
            self.memory.select(vec![h.clone()]);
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
            let query = if question.preference {
                Op::Personal(question.topic.clone())
            } else {
                Op::Recall(question.topic.clone())
            };
            return self.request_memory(query, Some(Inquiry::Personal(question)), None);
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
            self.stop_briefs(None)?;
            self.abandon_delivery();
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
            if !on {
                self.abandon_delivery();
            }
            self.data().record_turns = on;
            self.store.save()?;
            return Ok(card(if on {
                "When memory is on, completed chats will go to Mnemosyne."
            } else {
                "I'll only save memories when you ask."
            }));
        }
        if sources_command(line) {
            if self.memory.sources.is_empty() {
                return Ok(card("I don't have a memory source for that."));
            }
            return Ok(card(&self.memory.sources.join("\n")));
        }
        if let Some(reply) = self.forget_selection(line)? {
            return Ok(Some(reply));
        }
        if let Some(reply) = self.brief_command(line, raw)? {
            return Ok(Some(reply));
        }
        if let Some(reply) = self.correction(line, raw)? {
            return Ok(Some(reply));
        }
        let op = if let Some(fact) = suffix(
            line,
            &[
                "remember that ",
                "remember ",
                "save a memory that ",
                "please remember that ",
                "please remember ",
                "do not forget that ",
                "could you remember that ",
                "can you remember that ",
                "dont forget that ",
                "make a note that ",
                "keep in mind that ",
            ],
        ) {
            let mut text = spoken_tail(raw, fact);
            if line.starts_with("can you remember that ")
                || line.starts_with("could you remember that ")
            {
                text = text.trim_end_matches('?').to_owned();
            }
            if !declarative(&text) {
                return Ok(card("Say remember that, followed by a short statement."));
            }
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
                | "what do you remember about me"
        ) {
            Op::Recent
        } else if let Some(topic) = suffix(
            line,
            &[
                "recall ",
                "what do you remember about ",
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

pub(super) fn sources_command(line: &str) -> bool {
    matches!(
        line,
        "show sources"
            | "memory sources"
            | "where did you learn that"
            | "where did you get that"
            | "how do you know that"
    )
}

pub(super) fn spoken_tail(raw: &str, fact: &str) -> String {
    // Keep original names and punctuation, including after a wake phrase.
    // Compare just the suffix from the first word. Case folding can change
    // UTF-8 byte lengths. Keep offsets in the original string.
    let len = fact.split_whitespace().count();
    let start = raw
        .char_indices()
        .rev()
        .filter(|(i, c)| {
            !c.is_whitespace()
                && !matches!(*c, ',' | ';' | '—')
                && (*i == 0
                    || raw[..*i]
                        .ends_with(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '—')))
        })
        .nth(len.saturating_sub(1));
    if let Some((i, _)) = start
        && normal(&raw[i..]) == fact
    {
        raw[i..].trim().to_owned()
    } else {
        fact.to_owned()
    }
}

impl Harness {
    fn correction(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let Some(tail) = suffix(
            line,
            &["correct memory ", "correct preference ", "correct that to "],
        ) else {
            return Ok(None);
        };
        let (which, words) = if line.starts_with("correct that to ") {
            (None, tail)
        } else {
            let (n, words) = tail
                .split_once(" to ")
                .ok_or("Say correct memory one to, followed by the new wording.")?;
            (Some(n), words)
        };
        let prior = self.choose_hit(which, line.starts_with("correct preference "))?;
        let change = memory::Revision::new(prior, spoken_tail(raw, words))?;
        self.stop_chat()?;
        let summary = change.review();
        Ok(Some(self.review(Action::ReviseMemory(change), summary)))
    }
}
