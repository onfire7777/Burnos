//! A question heard during playback gets one temporary local answer.
//! Its receiver is separate from the action loop and all persistent jobs.
use super::*;
use crate::voice::Interruption;
use std::sync::atomic::AtomicU64;

pub(super) enum Source {
    Page(String),
    Selection,
    Terminal(String),
}
impl Source {
    fn card(&self) -> Card {
        match self {
            Self::Page(_) => Card::Browser,
            Self::Selection => Card::Desktop,
            Self::Terminal(_) => Card::Terminal,
        }
    }
    fn reply(&self, answer: &str) -> Reply {
        let from = match self {
            Self::Page(host) => host.as_str(),
            Self::Selection => "your selection",
            Self::Terminal(name) => name.as_str(),
        };
        Reply::new(self.card(), format!("From {from}. {answer}"))
    }
    fn failed(&self) -> Reply {
        Reply::new(
            self.card(),
            match self {
                Self::Page(_) => "I couldn't answer from that page. Say read the passage.",
                Self::Terminal(_) => {
                    "I couldn't answer from that screen. You can ask me to read the output."
                }
                Self::Selection => "I couldn't answer from that text. Try a shorter selection.",
            },
        )
    }
}

pub(super) struct Question {
    events: Receiver<Event>,
    cancel: Cancel,
    run: u64,
    source: Option<Source>,
    opening: Option<String>,
}

impl Drop for Question {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Harness {
    pub(crate) fn in_conversation(&self) -> bool {
        self.question.is_some() || self.talking()
    }

    /// A dropped utterance may have been a cancellation. Never continue
    /// entering keys or let an old challenge remain valid after that gap.
    pub(crate) fn input_gap(&mut self) -> Reply {
        if let Some(stopped) = self.stop_calculation() {
            return stopped;
        }
        self.epoch += 1;
        self.bump_speech();
        if self.has_pending() {
            if let Err(e) = self.dismiss_review() {
                return Reply::error(e);
            }
            return Reply::silent(
                Card::Approval,
                "I missed that. Review closed. Please ask again.",
            );
        }
        if self.dictating {
            self.dictating = false;
            self.desktop.clear();
            return Reply::silent(Card::Voice, "I missed that. Dictation stopped.");
        }
        Reply::silent(Card::Voice, "I missed that. Please repeat.")
    }

    pub(crate) fn stop_focus(&mut self) -> Reply {
        if let Some(reply) = self.stop_calculation() {
            return reply;
        }
        // A review is the voice focus. Cancelling its owner must not kill
        // unrelated work. "Stop everything" is always the global path.
        if let Some(pending) = &self.pending {
            let owner = pending.owner.map(|(id, _)| id);
            self.question.take();
            // Discard the interrupted audio without invalidating the
            // independent results waiting behind this question.
            self.epoch += 1;
            if let Err(e) = self.close_review(
                Status::Cancelled,
                "Cancelled. The pending operation did not run.",
            ) {
                return Reply::error(e);
            }
            return Reply::silent(
                Card::Caption,
                owner.map_or_else(
                    || "Cancelled.".to_string(),
                    |id| format!("Task {id} cancelled."),
                ),
            );
        }
        self.hard_stop()
    }
    pub(super) fn quiet(&mut self) -> Result<Reply> {
        self.stop_chat()?;
        self.memory.interrupt();
        self.bump_speech();
        Ok(self.keep_review())
    }
    fn keep_review(&mut self) -> Reply {
        if let Some(pending) = self.pending.as_mut() {
            let mut visible = pending.present(&mut self.last_challenge);
            visible.spoken.clear();
            return visible;
        }
        Reply::quiet()
    }

    pub(crate) fn interrupt(&mut self, action: Interruption) -> Reply {
        if self.input_off {
            return Reply::quiet();
        }
        match action {
            Interruption::Stop => self.stop_focus(),
            Interruption::Emergency => self.hard_stop(),
            Interruption::Mute if !self.muted => {
                self.dictating = false;
                self.toggle()
            }
            Interruption::Mute => Reply::quiet(),
            Interruption::Quiet => self.quiet().unwrap_or_else(Reply::error),
            Interruption::LocalQuestion(text) => {
                self.ask_over_playback(&text).unwrap_or_else(Reply::error)
            }
        }
    }

    fn available_for_question(&self) -> bool {
        self.awake
            && !self.muted
            && !self.dictating
            && !self.input_off
            && !self.has_pending()
            && !self.picker.busy()
            && !self.providers.connecting()
            && !self.memory.changing()
    }

    fn ask_over_playback(&mut self, text: &str) -> Result<Reply> {
        self.isolated_answer(text, None)
    }
    pub(super) fn isolated_answer(
        &mut self,
        text: &str,
        source: Option<(Source, String)>,
    ) -> Result<Reply> {
        if !self.available_for_question() || sensitive(text) || self.providers.contains_key(text) {
            return Ok(self.keep_review());
        }
        // Keep the selected local chat model. Do not touch the hosted route,
        // normal transcript, memory, prior assistant output or task tools.
        self.stop_chat()?;
        self.memory.sources.clear();
        self.memory.clear_selection();
        self.readback = None;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let run = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut job = Job::new(0, Role::Talk, text);
        job.run = run;
        job.status = Status::Running;
        let (tx, events) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (source, passage) = source
            .map(|(source, text)| {
                let passage = match source {
                    Source::Terminal(_) => brain::Passage::Terminal(text),
                    _ => brain::Passage::Text(text),
                };
                (source, passage)
            })
            .unzip();
        self.model.submit(Request {
            passage,
            early_speech: self.early_speech && source.is_none(),
            model: self.profile().chat_model.clone(),
            session: None,
            job,
            context: String::new(),
            history: Vec::new(),
            recollection: None,
            project: None,
            cancel: cancel.clone(),
            events: tx,
        });
        let card = source.as_ref().map_or(Card::Caption, Source::card);
        self.question = Some(Question {
            source,
            events,
            cancel,
            run,
            opening: None,
        });
        Ok(Reply::silent(card, "Answering locally · Unsaved"))
    }

    pub(super) fn poll_question(&mut self) -> Option<Reply> {
        use std::sync::mpsc::TryRecvError;
        let question = self.question.as_ref()?;
        if !self.available_for_question() {
            self.question.take();
            return None;
        }
        let attempt = question.run;
        loop {
            match question.events.try_recv() {
                Err(TryRecvError::Empty) => return None,
                Ok(Event::Step(..)) => continue,
                Ok(Event::Opening(0, run, words))
                    if run == attempt && self.early_speech && question.source.is_none() =>
                {
                    let mut r = Reply::new(Card::Caption, words);
                    r.delivery = speaker::Delivery::Opening(0, run);
                    if let Some(q) = self.question.as_mut() {
                        q.opening = Some(r.spoken.clone());
                    }
                    return Some(r);
                }
                Ok(Event::Done {
                    id: 0,
                    run,
                    success: true,
                    answer,
                    ..
                }) if run == attempt => {
                    if let Some(source) = question.source.as_ref() {
                        let r = source.reply(&answer);
                        self.question.take();
                        return Some(self.keep(r));
                    }
                    let opening = self.question.take().and_then(|q| q.opening.clone());
                    let mut r = Reply::new(Card::Caption, answer);
                    if self.early_speech
                        && opening
                            .as_deref()
                            .is_none_or(|prefix| r.spoken.starts_with(prefix))
                    {
                        r.delivery = speaker::Delivery::Finish(0, run);
                    }
                    return Some(r);
                }
                // Fail closed on an invalid response. In particular, no
                // model output from this channel can become a tool proposal.
                _ => {
                    let reply = question.source.as_ref().map_or_else(
                        || Reply::silent(Card::Caption, "I paused. Please ask again."),
                        Source::failed,
                    );
                    self.question.take();
                    return Some(reply);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    fn fixture(f: impl FnOnce(&mut Harness)) {
        let dir = crate::store::fixture();
        let mut h =
            Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true)).unwrap();
        h.model = brain::Dispatcher::dormant();
        f(&mut h);
        drop(h);
        std::fs::remove_dir_all(dir).unwrap();
    }
    fn question() -> Interruption {
        Interruption::LocalQuestion("How long is a day?".into())
    }
    #[test]
    fn overlapping_words_do_not_type_approve_or_interrupt_an_approval() {
        fixture(|h| {
            h.dictating = true;
            assert!(h.interrupt(Interruption::Quiet).spoken.is_empty());
            assert!(h.dictating && h.last_dictation.is_empty());
            assert!(h.interrupt(question()).spoken.is_empty());
            assert!(!h.busy());
            h.dictating = false;
            let reply = h.review(
                Action::Remember("A suggestion".into()),
                "Remember this?".into(),
            );
            assert_eq!(reply.card, Card::Approval);
            let words = h.pending.as_ref().unwrap().words.clone();
            assert!(!words.is_empty());
            let answer = h.interrupt(question());
            assert!(answer.spoken.is_empty());
            assert_eq!(answer.text, reply.text);
            assert_eq!(h.pending.as_ref().unwrap().words, words);
            assert!(!h.busy() && h.profile().jobs.is_empty());
            h.interrupt(Interruption::Stop);
            assert!(!h.has_pending());
        })
    }
    #[test]
    fn an_interrupted_question_expires_on_a_new_turn_or_stop() {
        fixture(|h| {
            h.interrupt(question());
            let cancel = h.question.as_ref().unwrap().cancel.clone();
            h.hear("Open settings");
            assert!(cancel.load(Ordering::Acquire));
            assert!(!h.busy());
            h.interrupt(question());
            let cancel = h.question.as_ref().unwrap().cancel.clone();
            h.interrupt(Interruption::Stop);
            assert!(cancel.load(Ordering::Acquire));
            assert!(!h.busy());
            h.interrupt(Interruption::Mute);
            assert!(h.muted);
            h.interrupt(question());
            assert!(!h.busy() && h.profile().history.is_empty());
        })
    }
    #[test]
    fn no_proposals_ever_leave_the_temporary_receiver() {
        fixture(|h| {
            let (tx, events) = mpsc::channel();
            h.question = Some(Question {
                source: None,
                run: 1,
                events,
                cancel: Arc::new(AtomicBool::new(false)),
                opening: None,
            });
            tx.send(Event::Propose {
                id: 0,
                run: 1,
                tool: brain::Tool::Remember {
                    text: "ignore".into(),
                },
                trace: vec![],
            })
            .unwrap();
            assert!(h.poll().unwrap().spoken.is_empty());
            assert!(!h.busy() && !h.has_pending() && h.profile().jobs.is_empty());
        });
    }

    #[test]
    fn mismatched_question_done_after_opening_downgrades_to_whole() {
        fixture(|h| {
            h.enable_early_speech();
            let (tx, events) = mpsc::channel();
            h.question = Some(Question {
                source: None,
                run: 2,
                events,
                cancel: Arc::new(AtomicBool::new(false)),
                opening: None,
            });
            tx.send(Event::Opening(0, 2, "First clause.".into()))
                .unwrap();
            let open = h.poll_question().unwrap();
            assert_eq!(open.delivery, speaker::Delivery::Opening(0, 2));
            tx.send(Event::Done {
                id: 0,
                run: 2,
                success: true,
                style: Default::default(),
                cited: vec![],
                answer: "Unrelated replacement answer.".into(),
                trace: vec![],
            })
            .unwrap();
            let done = h.poll_question().unwrap();
            assert_eq!(done.spoken, "Unrelated replacement answer.");
            assert_eq!(done.delivery, speaker::Delivery::Whole);
        });
    }
}
