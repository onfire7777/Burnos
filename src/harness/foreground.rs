//! Results land in history immediately. A background task cannot replace a
//! voice answer or ask for confirmation while the speaker is mid-sentence.
use super::*;
use std::collections::VecDeque;

const HOLD: Duration = Duration::from_secs(30);
// A clarification alone can last 60 s. No authority is retained by a result.
const RESULT_HOLD: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct Waiting {
    reviews: VecDeque<(Instant, u64, Event)>,
    finished: VecDeque<(Instant, u64, u64, u64)>,
}

impl Harness {
    pub(super) fn talking(&self) -> bool {
        !self.running.is_empty()
            && self
                .profile()
                .jobs
                .iter()
                .rev()
                .any(|j| j.role == Role::Talk && j.status == Status::Running)
    }

    pub(super) fn on_task_event(&mut self, event: Event, occupied: bool) -> Result<Option<Reply>> {
        let mut notice = None;
        match &event {
            Event::Propose { id, run, .. }
                if (occupied || self.has_pending()) && self.available_for_review() =>
            {
                if let Some(job) = self.data().jobs.iter_mut().find(|j| {
                    j.id == *id
                        && j.run == *run
                        && j.status == Status::Running
                        && j.role == Role::Agent
                }) {
                    job.progress = "Waiting to review".into();
                    self.waiting
                        .reviews
                        .push_back((Instant::now(), self.speech_epoch, event));
                }
                return Ok(None);
            }
            Event::Input { .. } if occupied => {
                self.apply_event(event)?;
                return Ok(None);
            }
            Event::Done { id, run, .. }
                if (occupied || self.has_pending())
                    && self.available_for_review()
                    && self.profile().jobs.iter().any(|j| {
                        (j.id, j.run) == (*id, *run)
                            && j.status == Status::Running
                            && j.role != Role::Talk
                    }) =>
            {
                notice = Some((*id, *run));
            }
            _ => {}
        }
        let response = self.apply_event(event)?;
        // apply_event suppresses immediate delivery during an approval.
        // Keep the completed attempt even when it returned no visible card.
        if let Some((id, run)) = notice
            && response
                .as_ref()
                .is_none_or(|r| matches!(r.card, Card::Task | Card::Terminal))
        {
            // Keep only identifiers, never a second copy of the output.
            let q = &mut self.waiting.finished;
            if q.len() >= 4 {
                q.pop_front();
            }
            q.push_back((Instant::now(), self.speech_epoch, id, run));
            return Ok(None);
        }
        Ok(response)
    }

    fn available_for_review(&self) -> bool {
        self.awake && !self.muted && !self.input_off && !self.dictating
    }

    pub(super) fn waiting_reply(&mut self, occupied: bool) -> Result<Option<Reply>> {
        let available = self.available_for_review();
        while let Some((at, epoch, Event::Propose { id, run, .. })) = self.waiting.reviews.front() {
            let active = self
                .profile()
                .jobs
                .iter()
                .any(|j| (j.id, j.run) == (*id, *run) && j.status == Status::Running);
            if !active {
                self.waiting.reviews.pop_front();
                continue;
            }
            if !available || *epoch != self.speech_epoch || at.elapsed() >= HOLD {
                let id = *id;
                self.waiting.reviews.pop_front();
                self.cancel(id, true)?;
                continue;
            }
            if occupied || self.has_pending() {
                return Ok(None);
            }
            if let Some((_, _, proposal)) = self.waiting.reviews.pop_front() {
                // Resolve current targets and create a fresh challenge only
                // when the review is actually presented to the speaker.
                return self.apply_event(proposal);
            }
        }
        if !available {
            self.waiting.finished.clear();
            return Ok(None);
        }
        if occupied || self.has_pending() {
            return Ok(None);
        }
        while let Some((at, epoch, id, run)) = self.waiting.finished.pop_front() {
            if epoch == self.speech_epoch
                && at.elapsed() < RESULT_HOLD
                && let Some(j) = self.profile().jobs.iter().find(|j| {
                    (j.id, j.run) == (id, run)
                        && matches!(j.status, Status::Finished | Status::Failed)
                })
            {
                return Ok(Some(Self::result_notice(j)));
            }
        }
        Ok(None)
    }

    pub(super) fn result_notice(job: &Job) -> Reply {
        let state = if job.status == Status::Finished {
            "finished"
        } else {
            "failed"
        };
        let card = if job.role == Role::Terminal {
            Card::Terminal
        } else {
            Card::Task
        };
        let mut r = Reply::new(card, format!("Task {} {}. {}", job.id, state, job.result));
        r.spoken = clip(&r.text, 185);
        if job.role == Role::Agent {
            let goal = clip(
                &job.goal.split_whitespace().collect::<Vec<_>>().join(" "),
                88,
            );
            r.text = format!("Task {} {state}. {goal}\n{}", job.id, job.result);
            r.view = View::Outcome {
                task: job.id,
                run: job.run,
                goal,
                success: job.status == Status::Finished,
                more: false,
            };
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    fn fixture(f: impl FnOnce(&mut Harness)) {
        let dir = crate::store::fixture();
        let mut h =
            Harness::open(&dir, dir.join("unused"), None, Desktop::new(Detached, true)).unwrap();
        h.model = brain::Dispatcher::dormant();
        h.enable_early_speech();
        f(&mut h);
        drop(h);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn review(id: u64) -> Event {
        Event::Propose {
            id,
            run: 1,
            tool: brain::Tool::Write {
                path: "draft.txt".into(),
                content: "Unapproved".into(),
            },
            trace: vec![],
        }
    }
    fn done(id: u64, answer: &str) -> Event {
        Event::Done {
            style: Default::default(),
            cited: Vec::new(),
            id,
            run: 1,
            success: true,
            answer: answer.into(),
            trace: vec![],
        }
    }

    #[test]
    fn voice_stays_available_with_four_background_tasks() {
        fixture(|h| {
            for n in 1..=4 {
                assert_eq!(
                    h.hear(&format!("Start an agent to investigate item {n}"))
                        .card,
                    Card::Task
                );
            }
            assert_eq!(
                h.hear("Start an agent to investigate another").card,
                Card::Error
            );
            // A local result must not use up a Talk slot, even at capacity.
            assert_eq!(h.hear("What is two plus two?").spoken, "That’s 4.");
            assert_eq!(h.running.len(), 4);
            for n in 1..=10 {
                assert_eq!(
                    h.hear(&format!("What is the square root of {n}?")).card,
                    Card::Caption
                );
                assert!(h.poll().is_none());
                assert_eq!(h.running.len(), 5);
            }
            let last = h.profile().jobs.last().unwrap().id;
            h.tx.send(done(last, "About three point one six.")).unwrap();
            assert_eq!(h.poll().unwrap().spoken, "About three point one six.");
            assert_eq!(h.running.len(), 4);
            h.hard_stop();
            assert!(!h.busy());
        })
    }
    #[test]
    fn review_cannot_swallow_an_answer_or_split_its_audio() {
        fixture(|h| {
            h.hear("Start an agent to draft a note");
            h.hear("Start an agent to inspect the project");
            h.hear("What is the capital of Japan?");
            assert!(h.talking());
            h.tx.send(review(1)).unwrap();
            h.tx.send(done(2, "Inspection complete.")).unwrap();
            h.tx.send(Event::Opening(3, 1, "The capital of Japan".into()))
                .unwrap();
            h.tx.send(done(3, "The capital of Japan is Tokyo."))
                .unwrap();
            assert_eq!(h.poll().unwrap().delivery, speaker::Delivery::Opening(3, 1));
            assert_eq!(h.profile().jobs[1].status, Status::Finished);
            assert!(!h.has_pending());
            assert_eq!(
                h.poll_voice(true).unwrap().delivery,
                speaker::Delivery::Finish(3, 1)
            );
            assert_eq!(h.profile().history.len(), 1);
            assert!(h.poll_voice(true).is_none() && !h.has_pending());
            let r = h.poll_voice(false).unwrap();
            assert_eq!(r.card, Card::Approval);
            assert!(r.spoken.contains("Task 1") && r.spoken.contains("draft.txt"));
            assert!(h.poll().is_none());
            h.hear("Cancel");
            assert!(!h.workspace.join("draft.txt").exists());
            assert!(h.poll().unwrap().text.contains("Inspection complete."));
            assert!(h.poll().is_none());
        })
    }

    #[test]
    fn pending_review_cannot_hide_a_completed_or_failed_task() {
        fixture(|h| {
            h.hear("Start an agent to draft a note");
            h.hear("Start an agent to inspect the project");
            h.hear("Start an agent to compare the versions");
            h.tx.send(review(1)).unwrap();
            assert_eq!(h.poll().unwrap().card, Card::Approval);
            h.tx.send(done(2, "Two files checked.")).unwrap();
            let mut failed = done(3, "No version file.");
            if let Event::Done { success, .. } = &mut failed {
                *success = false;
            }
            h.tx.send(failed).unwrap();
            assert!(h.poll().is_none() && h.has_pending());
            assert!(h.poll().is_none() && h.has_pending());
            h.hear("Cancel");
            let ok = h.poll().expect("report the successful task");
            assert!(
                ok.text.contains("Task 2 finished")
                    && ok.text.contains("inspect the project")
                    && ok.text.contains("Two files checked."),
                "{ok:?}"
            );
            let failed = h.poll().expect("report the failed task");
            assert!(
                failed.text.contains("Task 3 failed")
                    && failed.text.contains("compare the versions")
                    && failed.text.contains("No version file."),
                "{failed:?}"
            );
            assert!(h.poll().is_none());
        });
    }

    #[test]
    fn stopping_a_review_preserves_an_unrelated_waiting_result() {
        fixture(|h| {
            h.hear("Start an agent to draft a note");
            h.hear("Start an agent to inspect a project");
            h.tx.send(review(1)).unwrap();
            assert_eq!(h.poll().unwrap().card, Card::Approval);
            h.tx.send(done(2, "Two files.")).unwrap();
            assert!(h.poll().is_none());
            let r = h.interrupt(crate::voice::Interruption::Stop);
            assert_eq!(r.text, "Task 1 cancelled.");
            assert!(r.spoken.is_empty() && !h.has_pending());
            assert!(matches!(
                h.poll().unwrap().view,
                View::Outcome {
                    task: 2,
                    success: true,
                    ..
                }
            ));
            assert!(!h.workspace.join("draft.txt").exists());
        });
    }

    #[test]
    fn why_it_failed_follows_only_the_displayed_attempt() {
        fixture(|h| {
            h.hear("Start an agent to inspect a project");
            let mut event = done(1, "The tests failed because the file was missing.");
            if let Event::Done { success, .. } = &mut event {
                *success = false;
            }
            h.tx.send(event).unwrap();
            let r = h.poll().unwrap();
            assert!(
                matches!(
                    r.view,
                    View::Outcome {
                        task: 1,
                        run: 1,
                        success: false,
                        ..
                    }
                ),
                "{r:?}"
            );
            let follow = h.hear("Why did it fail?");
            assert_eq!(follow.card, Card::Task, "{follow:?}");
            let j = h.profile().jobs.last().unwrap();
            assert_eq!(j.result_inputs, [(1, 1)]);
            assert!(j.provider.is_none() && !j.goal_driven);
            h.hard_stop();
            h.hear("Show models");
            assert_ne!(h.hear("Why did it fail?").card, Card::Task);
        });
    }

    #[test]
    fn long_task_notice_speaks_the_result_without_parroting_the_goal() {
        fixture(|h| {
            h.hear(
                "Start an agent to inspect the project for unexpected dependencies and review it",
            );
            h.tx.send(done(
                1,
                &format!(
                    "No unexpected dependencies. {}",
                    "A version is pinned. ".repeat(50)
                ),
            ))
            .unwrap();
            let r = h.poll().unwrap();
            assert!(
                r.text.contains("inspect the project")
                    && r.text.contains("No unexpected dependencies."),
                "{r:?}"
            );
            assert!(
                !r.spoken.contains("inspect the project")
                    && r.spoken.contains("No unexpected dependencies."),
                "{r:?}"
            );
            assert!(h.hear("Read more").text.contains("A version is pinned"));
        });
    }

    #[test]
    fn stopped_muted_and_stale_reviews_cannot_return() {
        for i in 0..4 {
            fixture(|h| {
                h.hear("Start an agent to draft a note");
                h.tx.send(review(1)).unwrap();
                assert!(h.poll_voice(true).is_none());
                assert!(h.running.contains_key(&1));
                match i {
                    0 => {
                        h.hard_stop();
                    }
                    1 => {
                        h.toggle();
                        h.toggle();
                    }
                    2 => {
                        h.waiting.reviews.front_mut().unwrap().0 -= HOLD;
                    }
                    _ => {
                        h.hear("Stop task one");
                    }
                }
                assert!(h.poll().is_none());
                assert!(!h.busy() && !h.has_pending());
                assert!(!h.workspace.join("draft.txt").exists());
            })
        }
    }
}
