//! A proposal belongs to one job attempt. The action itself is never
//! persisted. Its owner and waiting ancestors must learn how it ended.
use super::*;

impl Harness {
    pub(super) fn end_chain(
        &mut self,
        (mut id, mut run): (u64, u64),
        status: Status,
        mut answer: String,
    ) {
        while let Some(job) = self.data().jobs.iter_mut().find(|j| {
            j.id == id
                && j.run == run
                && matches!(
                    j.status,
                    Status::Review | Status::Applying | Status::Waiting
                )
        }) {
            job.status = status.clone();
            job.progress.clear();
            job.result = clip(&answer, tools::OUTPUT);
            job.evidence.push(clip(&answer, 512));
            let Some(parent) = job.parent else { break };
            answer = format!("Task {id} returned {}", job.result);
            (id, run) = parent;
        }
    }

    pub(super) fn settle(
        &mut self,
        owner: (u64, u64),
        success: bool,
        answer: String,
    ) -> Result<()> {
        self.end_chain(
            owner,
            if success {
                Status::Finished
            } else {
                Status::Failed
            },
            answer,
        );
        self.store.save()
    }

    pub(super) fn close_review(&mut self, status: Status, reason: &str) -> Result<()> {
        #[cfg(any(windows, test))]
        self.clear_windows_agent();
        if let Some(pending) = self.pending.take() {
            self.step_queue.clear();
            self.compound_prefix.clear();
            self.applications.clear_sequence();
            if let Some(owner) = pending.owner {
                self.end_chain(owner, status, reason.to_owned());
                self.store.save()?;
            }
        }
        Ok(())
    }

    pub(crate) fn dismiss_review(&mut self) -> Result<()> {
        self.close_review(
            Status::Paused,
            "Review closed. Resume the task for a fresh review.",
        )
    }

    pub(super) fn begin_action(&mut self, owner: (u64, u64)) -> Result<()> {
        let job = self
            .data()
            .jobs
            .iter_mut()
            .find(|j| (j.id, j.run) == owner && j.status == Status::Review)
            .ok_or("This task changed. No action taken.")?;
        job.status = Status::Applying;
        job.progress = "Applying approved action".into();
        job.result.clear();
        // Record the transition before any externally visible effect. If
        // the process dies, the next boot must leave the result unconfirmed.
        if let Err(e) = self.store.save() {
            self.end_chain(
                owner,
                Status::Paused,
                "Could not save the approval. No action taken.".into(),
            );
            return Err(e);
        }
        Ok(())
    }

    fn active_descendant(&self, mut id: u64) -> Result<u64> {
        let jobs = &self.profile().jobs;
        for _ in 0..jobs.len() {
            let job = jobs.iter().find(|j| j.id == id).ok_or("Unknown task")?;
            if job.status != Status::Waiting {
                return Ok(id);
            }
            id = jobs
                .iter()
                .find(|child| {
                    child.parent == Some((id, job.run))
                        && matches!(
                            child.status,
                            Status::Running | Status::Review | Status::Waiting | Status::Applying
                        )
                })
                .ok_or("That task has no active child.")?
                .id;
        }
        Err("Invalid task chain".into())
    }

    pub(super) fn cancel(&mut self, id: u64, pause: bool) -> Result<()> {
        let leaf = self.active_descendant(id)?;
        self.halt(leaf, pause, false)
    }

    pub(super) fn halt(&mut self, id: u64, pause: bool, steering: bool) -> Result<()> {
        let j = self
            .data()
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or("Unknown task")?;
        if j.status == Status::Applying {
            return Err(
                "The action is already approved. Wait for its result before retrying.".into(),
            );
        }
        if j.status != Status::Running && (pause || j.status != Status::Paused) {
            return Err("That task is not running.".into());
        }
        let (status, detail) = if j.role == Role::Terminal {
            (
                Status::Unconfirmed,
                "Stop requested. Check the terminal for changes.",
            )
        } else if pause {
            (Status::Paused, "Paused by request.")
        } else {
            (Status::Cancelled, "Cancelled by request.")
        };
        j.status = status.clone();
        j.progress.clear();
        j.result = detail.into();
        let parent = j.parent;
        let terminal = j.terminal;
        self.monitors.remove(&id);
        if let Some(t) = terminal.and_then(|key| self.data().terminals.get_mut(&key)) {
            t.last = detail.into();
        }
        if let Some(flag) = self.running.remove(&id) {
            flag.store(true, Ordering::Release)
        }
        if !steering && let Some(parent) = parent {
            self.end_chain(parent, status, format!("Task {id}. {detail}"));
        }
        self.store.save()
    }

    pub(super) fn stop_all_jobs(&mut self) {
        self.waiting = Default::default();
        self.monitors.clear();
        for (_, flag) in std::mem::take(&mut self.running) {
            flag.store(true, Ordering::Release)
        }
        self.pending = None;
        let mut parents = Vec::new();
        let data = self.data();
        for job in &mut data.jobs {
            match job.status {
                Status::Running | Status::Review => {
                    let uncertain = job.role == Role::Terminal;
                    job.status = if uncertain {
                        Status::Unconfirmed
                    } else {
                        Status::Cancelled
                    };
                    job.result = if uncertain {
                        "Stop requested. Check the terminal for changes."
                    } else {
                        "Cancelled by request."
                    }
                    .into();
                    job.progress.clear();
                    if let Some(t) = job.terminal.and_then(|key| data.terminals.get_mut(&key)) {
                        t.last = job.result.clone();
                    }
                    if let Some(parent) = job.parent {
                        parents.push((
                            parent,
                            job.status.clone(),
                            format!("Task {}. {}", job.id, job.result),
                        ));
                    }
                }
                Status::Applying => {
                    job.status = Status::Unconfirmed;
                    job.result = "Approval was already issued. Check the outcome.".into();
                    job.progress.clear();
                }
                _ => {}
            }
        }
        for (owner, status, result) in parents {
            self.end_chain(owner, status, result)
        }
        for j in &mut self.data().jobs {
            if j.status == Status::Waiting {
                j.status = Status::Unconfirmed;
                j.progress.clear();
                j.result = "Check the delegated task before retrying.".into();
            }
        }
    }
}
