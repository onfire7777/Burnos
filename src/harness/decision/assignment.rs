//! Model-selected assignments. Both spans must come from the speaker's
//! turn. A worker can plan its own approach. It cannot approve a proposal.
use super::*;
use crate::store::LocalRead;

#[derive(Clone, Debug)]
pub(in crate::harness) struct Team {
    goals: [String; 2],
    decisions: [Prediction; 2],
    cwd: PathBuf,
    project: PathBuf,
}

impl LocalRead {
    pub(in crate::harness) fn run(
        &self,
        root: &Path,
        cwd: &Path,
        cancel: &Cancel,
    ) -> Result<String> {
        let answer = match self {
            Self::List => tools::list(root, cwd)?,
            Self::CountMatches(text) => tools::count_matches(root, cwd, text, cancel)?,
            Self::PackageVersion(manifest) => manifest.read_version(root, cwd)?,
            Self::Find(text) => tools::search(root, cwd, text, cancel)?,
            Self::Read(file) => tools::read(root, &cwd.join(tools::file_name(file)))?,
            Self::Count => {
                let mut count = 0;
                for entry in std::fs::read_dir(tools::resolve(root, cwd)?)? {
                    if cancel.load(Ordering::Acquire) {
                        return Err("Cancelled.".into());
                    }
                    let file = entry?;
                    if file.file_type()?.is_file()
                        && !file.file_name().to_string_lossy().starts_with('.')
                    {
                        count += 1;
                    }
                }
                format!("{count} visible file{}.", if count == 1 { "" } else { "s" })
            }
        };
        if sensitive(&answer) {
            return Err(
                "That result may contain a credential. I stopped before reading it aloud.".into(),
            );
        }
        Ok(answer)
    }
}

// Preserve literal file names and search arguments in previously saved
// tasks. This is also the offline fallback when the encoder isn't present.
pub(in crate::harness) fn literal_read(task: &str, raw: &str) -> Option<LocalRead> {
    match task {
        "list files" | "list the files" => Some(LocalRead::List),
        "count files" | "count the files" => Some(LocalRead::Count),
        _ => {
            if let Some(q) = task.strip_prefix("find ") {
                return Some(LocalRead::Find(q.into()));
            }
            let file = task.strip_prefix("read file ")?;
            Some(LocalRead::Read(
                recall::spoken_tail(raw, file)
                    .trim_end_matches(['.', '!', '?', ',', ':'])
                    .to_owned(),
            ))
        }
    }
}

fn read_goal(goal: &str, p: &Prediction) -> Option<LocalRead> {
    let line = normal(goal);
    if discussion(&line)
        || line.split_whitespace().any(|w| {
            matches!(
                w,
                "then" | "and" | "after" | "before" | "except" | "without"
            )
        })
    {
        return None;
    }
    if let Some(r) = literal_read(&line, goal) {
        return Some(r);
    }
    if p.conversational() || p.score < 0.30 || p.margin < 0.055 {
        return None;
    }
    Some(match p.intent {
        I::Files => LocalRead::List,
        I::Count => LocalRead::Count,
        I::Read => LocalRead::Read(p.target.clone()?),
        I::Find => LocalRead::Find(p.target.clone()?),
        _ => return None,
    })
}

impl Harness {
    pub(super) fn local_worker(&mut self, goal: &str, plan: LocalRead) -> Result<Reply> {
        self.create_job(goal, Role::Agent, None, String::new(), JobInput::Read(plan))
    }

    fn worker(&mut self, goal: &str, p: &Prediction, local: bool) -> Result<Reply> {
        if let Some(r) = read_goal(goal, p) {
            return self.local_worker(goal, r);
        }
        // Generative work (e.g. brainstorming) can be completed without
        // forcing a call. Operational work must first produce evidence.
        if p.conversational()
            || matches!(p.intent, I::Talk | I::Discuss) && p.score >= 0.32
            || discussion(&normal(goal))
        {
            return if local {
                self.new_job(goal, Role::Agent, None, String::new())
            } else {
                self.voice_job(goal, Role::Agent)
            };
        }
        if local {
            self.create_job(goal, Role::Agent, None, String::new(), JobInput::Goal(None))
        } else {
            self.pursue(goal)
        }
    }

    pub(in crate::harness) fn begin_team(&mut self, team: Team) -> Result<Reply> {
        if self.workspace != team.project || team.cwd != self.cwd() {
            return Err("The project changed. I haven't started either agent.".into());
        }
        self.start_pair(&team.goals, |h, i| {
            h.worker(&team.goals[i], &team.decisions[i], true)
        })
    }

    pub(super) fn assign(&mut self, p: &Prediction, raw: &str) -> Result<Reply> {
        let line = normal(raw);
        let local = line
            .split_whitespace()
            .any(|s| matches!(s, "local" | "locally" | "offline" | "privately"));
        if p.intent == I::Pair {
            let unclear = "What would you like each of the two agents to do?";
            let (Some(a), Some(b), [first, second]) = (&p.target, &p.value, p.workers.as_slice())
            else {
                return Ok(Reply::new(Card::Task, unclear));
            };
            if a.len() > 300
                || b.len() > 300
                || normal(a) == normal(b)
                || raw.split_once(a).is_none_or(|(_, rest)| !rest.contains(b))
                || p.margin < 0.1
                || p.score < 0.4
            {
                return Ok(Reply::new(Card::Task, unclear));
            }
            let review = format!("Start two local agents?\n1. {a}\n2. {b}");
            let team = Team {
                goals: [a.clone(), b.clone()],
                decisions: [first.clone(), second.clone()],
                project: self.workspace.clone(),
                cwd: self.cwd(),
            };
            return Ok(self.review(Action::Team(Box::new(team)), self.in_project(review)));
        }
        if let (Some(goal), Some(sub)) = (p.target.as_deref(), p.workers.first())
            && let Some((head, tail)) = line.split_once(&normal(goal))
            && matches!(tail.trim(), "" | "for me" | "in the background" | "please")
            && head
                .split_whitespace()
                .any(|w| matches!(w, "agent" | "subagent" | "worker" | "assistant" | "helper"))
            && !head.contains(" and ")
            && !head.contains(" then ")
            && p.margin >= 0.11
            && p.score >= 0.4
            && !goal.trim().is_empty()
        {
            return self.worker(goal, sub, local);
        }
        // If the span isn't trustworthy, preserve the full request,
        // including constraints. Never silently route a local job off-device.
        if local {
            self.create_job(raw, Role::Agent, None, String::new(), JobInput::Goal(None))
        } else {
            self.pursue(raw)
        }
    }
}
