//! One approval covers one program and, when requested, an isolated local
//! interpretation of this exact attempt. The interpreter has no tool access.
use super::*;

impl FollowUp {
    pub(super) fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix("then ").unwrap_or(s);
        Some(match s {
            "explain the failures"
            | "explain failures"
            | "explain any failures"
            | "explain what failed"
            | "tell me what failed"
            | "tell me why it failed"
            | "tell me if anything fails"
            | "tell me what fails"
            | "explain any errors"
            | "explain the errors"
            | "tell me whats wrong"
            | "explain what went wrong" => Self::ExplainFailures,
            "summarize"
            | "summarise"
            | "summarize them"
            | "summarize it"
            | "summarize the output"
            | "summarise the output"
            | "summarize the result"
            | "summarize the results"
            | "summarise the results"
            | "give me a summary" => Self::Summarize,
            "explain"
            | "explain it"
            | "explain the result"
            | "explain the results"
            | "explain the output"
            | "tell me what it means"
            | "explain the changes" => Self::Explain,
            _ => return None,
        })
    }
    fn question(self) -> &'static str {
        match self {
            Self::ExplainFailures => {
                "What went wrong? Name the first specific error or failing test supported by the output."
            }
            Self::Summarize => {
                "Summarize the outcome and key details of this command in plain language."
            }
            Self::Explain => "What does the program output mean for this project?",
        }
    }
    fn review(self) -> &'static str {
        match self {
            Self::ExplainFailures => "Explain failures locally.",
            Self::Summarize => "Summarize the output locally.",
            Self::Explain => "Explain the output locally.",
        }
    }
}

impl Harness {
    pub(in crate::harness) fn terminal_action(
        &self,
        mut program: Program,
        id: u64,
        cwd: PathBuf,
        follow: Option<FollowUp>,
    ) -> Result<(Action, String)> {
        self.projects.check()?;
        program.bind_directory(&self.workspace, &cwd)?;
        let mut summary = program.review(id, program.directory.as_deref().unwrap_or(&cwd));
        if let Some(intent) = follow {
            summary.push(' ');
            summary.push_str(intent.review());
        }
        Ok((Action::Execute(program, id, cwd, follow), summary))
    }

    pub(in crate::harness) fn terminal_follow_up(&mut self, line: &str) -> Result<Option<Reply>> {
        let s = commands::polite(line);
        let current = match s {
            "explain the terminal output"
            | "explain the output"
            | "explain the last command"
            | "what does the output mean" => Some(FollowUp::Explain),
            "why did the build fail"
            | "why did the tests fail"
            | "why did the command fail"
            | "explain the test failures"
            | "what failed in the terminal" => Some(FollowUp::ExplainFailures),
            "summarize the terminal output"
            | "summarize the output"
            | "summarize the last command" => Some(FollowUp::Summarize),
            _ => None,
        };
        if let Some(intent) = current {
            let terminal = self.profile().current.ok_or("Choose a terminal first.")?;
            let job = self
                .profile()
                .jobs
                .iter()
                .rev()
                .find(|j| {
                    j.terminal == Some(terminal)
                        && j.role == Role::Terminal
                        && match s {
                            "why did the build fail" => {
                                j.goal.starts_with("cargo build")
                                    || j.goal.starts_with("cargo check")
                            }
                            "why did the tests fail" | "explain the test failures" => {
                                j.goal.starts_with("cargo test")
                            }
                            _ => true,
                        }
                })
                .ok_or("I have no matching command in this terminal.")?;
            if job.status == Status::Finished && intent == FollowUp::ExplainFailures {
                return Ok(Some(Reply::new(
                    Card::Terminal,
                    format!("Task {} exited successfully.", job.id),
                )));
            }
            return self.explain_results(&[job.id], intent.question()).map(Some);
        }
        let Some((first, after)) = s.split_once(" and ").or_else(|| s.split_once(" then ")) else {
            return Ok(None);
        };
        let Some(intent) = FollowUp::parse(after) else {
            return Ok(None);
        };
        let command = version_request(first)
            .unwrap_or_else(|| first.strip_prefix("run program ").unwrap_or(first));
        let Ok(program) = Program::parse(command) else {
            return Ok(None);
        };
        self.projects.check()?;
        let id = if let Some(id) = self.profile().current {
            id
        } else {
            self.open_terminal()?
        };
        let (action, summary) = self.terminal_action(program, id, self.cwd(), Some(intent))?;
        Ok(Some(self.review(action, summary)))
    }

    pub(in crate::harness) fn follow_terminal(
        &mut self,
        id: u64,
        success: bool,
        intent: FollowUp,
        mut status: Reply,
    ) -> Reply {
        let state = if success { "succeeded" } else { "failed" };
        if success && intent == FollowUp::ExplainFailures {
            status.spoken = format!("Task {id} exited successfully. No failure to explain.");
            return status;
        }
        match self.explain_results(&[id], intent.question()) {
            Ok(mut next) => {
                next.spoken = format!("Task {id} {state}. I'm checking its output.");
                next
            }
            Err(reason) => {
                status.spoken =
                    format!("Task {id} {state}. I couldn't start the explanation. {reason}");
                status.text = status.spoken.clone();
                status
            }
        }
    }
}

/// Rust failures can be buried halfway through hundreds of lines of output.
/// Prefer the actual diagnostic, its immediate context, then the final summary.
pub(in crate::harness) fn diagnostic(text: &str) -> String {
    let lines: Vec<_> = text.lines().collect();
    let Some(at) = lines.iter().position(|s| {
        let s = s.trim_start();
        s.starts_with("error[")
            || s.starts_with("error:")
            || s.starts_with("fatal:")
            || s.contains(" panicked at ")
            || s.starts_with("assertion failed:")
    }) else {
        return text.to_owned();
    };
    let start = at.saturating_sub(1);
    let end = (at + 9).min(lines.len());
    let detail = lines[start..end].join("\n");
    if end == lines.len() {
        return detail;
    }
    format!(
        "{detail}\n…\n{}",
        lines[end.max(lines.len().saturating_sub(4))..].join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    #[test]
    fn approved_run_has_a_separate_read_only_interpreter_and_is_not_replayed() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        h.model = brain::Dispatcher::dormant();
        let r = h.hear("Run the tests and explain what failed.");
        assert_eq!(r.card, Card::Approval);
        assert!(r.text.contains("Explain failures locally"));
        assert!(h.profile().jobs.is_empty());
        h.hear("cancel");
        let r = h.hear("Show Rust version and summarize the output.");
        assert_eq!(r.card, Card::Approval);
        let words = h.pending.as_ref().unwrap().words.clone();
        let r = h.hear(&words);
        assert_eq!(r.card, Card::Terminal, "{}", r.text);
        let start = Instant::now();
        while h.profile().jobs.len() < 2 {
            h.poll();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{:?}",
                h.profile().jobs
            );
            std::thread::yield_now();
        }
        let jobs = &h.profile().jobs;
        assert!(jobs[0].result.contains("rustc") && jobs[0].follow_up.is_none());
        assert_eq!(jobs[1].result_inputs, [(jobs[0].id, jobs[0].run)]);
        assert!(jobs[1].provider.is_none());
        h.hard_stop();
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
