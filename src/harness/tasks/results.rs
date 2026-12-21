//! A follow-up on completed work is a new local, text-only agent. Output
//! stays out of chat history, memory, cloud requests and tool selection.
use super::*;

impl Harness {
    pub(super) fn result_command(&mut self, line: &str) -> Result<Option<Reply>> {
        if matches!(
            line,
            "why did it fail"
                | "why did that fail"
                | "what went wrong"
                | "explain that result"
                | "what does that result mean"
        ) && !self.has_pending()
            && let Some((id, run)) = self.readback.as_ref().and_then(|p| p.result_attempt())
        {
            let Some(job) = self.profile().jobs.iter().find(|j| {
                j.id == id
                    && j.run == run
                    && j.role == Role::Agent
                    && matches!(j.status, Status::Finished | Status::Failed)
            }) else {
                return Ok(Some(Reply::new(
                    Card::Task,
                    "That task has changed. Which task should I explain?",
                )));
            };
            let question = if line.contains("fail") || line == "what went wrong" {
                if job.status == Status::Failed {
                    "Why did this task fail? Use the reason in its output."
                } else {
                    "Did the result report a failure? Explain only what the output says went wrong."
                }
            } else {
                "What does the task result mean?"
            };
            return self.explain_results(&[id], question).map(Some);
        }
        if matches!(
            line,
            "summarize both results"
                | "summarise both results"
                | "summarize their results"
                | "explain both results"
        ) {
            let ids = self.agent_pair()?.map(|j| j.id);
            return self
                .explain_results(&ids, "What do the two task results show?")
                .map(Some);
        }
        let target_phrase =
            if let Some(task) = suffix(line, &["explain ", "summarize ", "summarise "]) {
                task
            } else if let Some(task) = line
                .strip_prefix("why did ")
                .and_then(|s| s.strip_suffix(" fail"))
            {
                task
            } else {
                return Ok(None);
            };
        // Leave ordinary "explain it" follow-ups to conversation.
        if !target_phrase
            .split_whitespace()
            .any(|w| matches!(w, "task" | "agent" | "subagent"))
        {
            return Ok(None);
        }
        let Some(which) = target(target_phrase)? else {
            return Ok(None);
        };
        let job = self.resolve_task(which, "read")?;
        let question = if line.starts_with("why did ") {
            "Why did this task fail? Give the reason in its output."
        } else {
            "What does the task result mean?"
        };
        let id = job.id;
        let r = self.explain_results(&[id], question)?;
        self.picked(id);
        Ok(Some(r))
    }

    pub(crate) fn explain_results(&mut self, ids: &[u64], question: &str) -> Result<Reply> {
        if !(1..=2).contains(&ids.len()) || question.len() > 512 || sensitive(question) {
            return Err("Choose one or two tasks and ask a short question.".into());
        }
        let mut inputs = Vec::new();
        let mut sources = Vec::new();
        for &id in ids {
            let job = self.select(Some(id), false)?;
            if job.role == Role::Talk
                || !matches!(job.status, Status::Finished | Status::Failed)
                || job.result.trim().is_empty()
            {
                return Err(format!("Task {id} has no final result to explain yet.").into());
            }
            if job.memory_source.is_some() || job.skill.is_some() {
                return Err("Ask about the original memory or saved skill directly.".into());
            }
            if sensitive(&job.result)
                || self.providers.contains_key(&job.result)
                || sensitive(&job.goal)
                || self.providers.contains_key(&job.goal)
            {
                return Err("This task may contain credentials. Check it privately.".into());
            }
            let text = if job.role == Role::Terminal && job.status == Status::Failed {
                processes::diagnostic(job.result.trim())
            } else {
                job.result.trim().to_owned()
            };
            let state = if job.status == Status::Finished {
                "finished"
            } else {
                "failed"
            };
            // A file path in the original request describes the container.
            // It is not evidence about the object described by the result.
            // Give the reader just the output. Keep the source ID and
            // attempt available separately on the evidence card.
            sources.push((id, state, text));
            inputs.push((id, job.run));
        }
        let values: Vec<_> = sources.iter().map(|(_, _, text)| text.as_str()).collect();
        let short = brain::evidence::fit(&values, 1800, 1950);
        let lines = sources
            .iter()
            .zip(short)
            .map(|((id, state, _), text)| format!("Task {id} ({state}) returned {text:?}."))
            .collect::<Vec<_>>();
        let context = lines.join("\n");
        if context.len() > 2600 {
            return Err("That output is too long. Say read task and its number.".into());
        }
        let target = ids
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" and ");
        let id = self.profile().next_id;
        let mut r = self.create_job(
            question,
            Role::Agent,
            None,
            context,
            JobInput::Results(inputs),
        )?;
        r.text = format!("Task {id}. Reviewing {target} locally.");
        r.spoken = r.text.clone();
        Ok(r)
    }
}
