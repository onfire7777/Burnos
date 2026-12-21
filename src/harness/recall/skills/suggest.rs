//! A short local lookup before a single worker starts. An explicit command,
//! another utterance or a disconnected memory service can always preempt it.
use super::*;

const BUDGET: Duration = Duration::from_millis(100);
const EXPIRED: &str = "Ask for a local agent again to refresh skill suggestions.";

#[derive(Default)]
pub(in crate::harness::recall) enum Discovery {
    #[default]
    Idle,
    Checking(Probe),
    Offered {
        goal: String,
        options: Vec<Skill>,
        at: Instant,
        turn: u64,
    },
}

pub(in crate::harness::recall) struct Probe {
    reply: memory::Ticket,
    cancel: Cancel,
    at: Instant,
    goal: String,
    turn: u64,
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Discovery {
    pub(in crate::harness::recall) fn busy(&self) -> bool {
        matches!(self, Self::Checking(_))
    }

    fn offer(&mut self, goal: String, options: Vec<Skill>, turn: u64) -> Reply {
        let mut rows = vec![("Task", clip(&goal, 60))];
        let mut spoken = String::from("Possible skills. ");
        for (i, s) in options.iter().enumerate() {
            rows.push((
                ["One", "Two", "Three"][i],
                format!("{} · v{}", s.name, s.revision),
            ));
            spoken.push_str(&format!("{}. {}. ", i + 1, s.name));
        }
        let hint = "Say “Review skill one” or “Skip skills”";
        let mut reply = Reply::new(Card::Skill, format!("{spoken}{hint}."));
        reply.view = View::Facts { rows, hint };
        *self = Self::Offered {
            goal,
            options,
            turn,
            at: Instant::now(),
        };
        reply
    }
}

impl Harness {
    pub(in crate::harness) fn discover_skills(&mut self, goal: &str, local: bool) -> Option<Reply> {
        if !self.profile().memory_on
            || !self.profile().suggest_skills
            || !local && self.providers.route(&Role::Agent).is_some()
            || !brain::needs_tools(&Role::Agent, goal)
            || goal.len() > 500
            || self.talking()
            || self.memory.discovery.busy()
        {
            return None;
        }
        let line = normal(goal);
        if providers::local_read(&line) || sensitive(&line) || self.providers.contains_key(goal) {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let at = Instant::now();
        let reply = self
            .memory
            .client
            .as_ref()?
            .submit(
                Op::Skills(Call::Suggest(goal.to_owned())),
                Some(cancel.clone()),
            )
            .ok()?;
        self.memory.discovery = Discovery::Checking(Probe {
            reply,
            cancel,
            at,
            goal: goal.into(),
            turn: self.memory.turn,
        });
        Some(Reply::silent(Card::Task, "Checking saved skills…"))
    }

    pub(in crate::harness::recall) fn poll_discovery(&mut self) -> Result<Option<Reply>> {
        let Discovery::Checking(check) = &self.memory.discovery else {
            return Ok(None);
        };
        if check.turn != self.memory.turn
            || !self.profile().memory_on
            || self.muted
            || self.input_off
            || self.dictating
            || !self.awake
            || self.has_pending()
        {
            self.memory.discovery = Discovery::Idle;
            return Ok(None);
        }
        let options = match check.reply.try_recv() {
            Err(mpsc::TryRecvError::Empty) if check.at.elapsed() < BUDGET => return Ok(None),
            Ok(Ok(Answer::Skills(Response::Found(skills)))) if check.at.elapsed() < BUDGET => {
                skills
            }
            _ => Vec::new(),
        };
        let goal = check.goal.clone();
        self.memory.discovery = Discovery::Idle;
        if options.is_empty() {
            return self
                .new_job(&goal, Role::Agent, None, String::new())
                .map(Some);
        }
        Ok(Some(self.memory.discovery.offer(
            goal,
            options,
            self.memory.turn,
        )))
    }

    pub(super) fn suggestion_command(&mut self, line: &str) -> Result<Option<Reply>> {
        if matches!(
            line,
            "turn on skill suggestions"
                | "turn off skill suggestions"
                | "enable skill suggestions"
                | "disable skill suggestions"
                | "skill suggestions"
                | "show skill suggestions"
        ) {
            let state = match line {
                "turn on skill suggestions" | "enable skill suggestions" => Some(true),
                "turn off skill suggestions" | "disable skill suggestions" => Some(false),
                _ => None,
            };
            if let Some(enabled) = state {
                self.data().suggest_skills = enabled;
                self.store.save()?;
            }
            self.memory.discovery = Discovery::Idle;
            let label = if !self.profile().suggest_skills {
                "off"
            } else if !self.profile().memory_on {
                "paused with memory"
            } else {
                "on for single local tasks"
            };
            return Ok(Some(Reply::new(
                Card::Skill,
                format!("Skill suggestions are {label}."),
            )));
        }
        let pick = suffix(
            line,
            &["review skill ", "review suggestion ", "use suggestion "],
        );
        let skip = matches!(line, "skip skills" | "skip skill" | "skip the skill");
        let offered = std::mem::take(&mut self.memory.discovery);
        if pick.is_none() && !skip {
            return Ok(None);
        }
        let Discovery::Offered {
            goal,
            options,
            at,
            turn,
        } = offered
        else {
            return Err(EXPIRED.into());
        };
        if turn.checked_add(1) != Some(self.memory.turn)
            || at.elapsed() >= Duration::from_secs(90)
            || !self.profile().memory_on
        {
            return Err(EXPIRED.into());
        }
        if let Some(n) = pick {
            let i = number(n)
                .and_then(|n| n.checked_sub(1))
                .ok_or("Say a skill number.")?;
            let skill = options
                .get(i as usize)
                .ok_or("That number was not offered.")?;
            return self
                .send_skill(Call::Open(skill.clone(), Purpose::Suggest(goal)))
                .map(Some);
        }
        self.new_job(&goal, Role::Agent, None, String::new())
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Desktop, Detached},
        store::fixture,
    };

    fn pending(h: &mut Harness, elapsed: Duration) -> (mpsc::Sender<Result<Answer>>, Cancel) {
        let (tx, reply) = mpsc::channel();
        let cancel = Cancel::default();
        h.memory.discovery = Discovery::Checking(Probe {
            reply,
            cancel: cancel.clone(),
            at: Instant::now() - elapsed,
            turn: h.memory.turn,
            goal: "check inventory".into(),
        });
        (tx, cancel)
    }

    #[test]
    fn delayed_or_failed_search_releases_only_the_original_local_request() -> Result<()> {
        let dir = fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        h.model = brain::Dispatcher::dormant();
        let (tx, cancel) = pending(&mut h, BUDGET);
        assert_eq!(h.poll_discovery()?.unwrap().card, Card::Task);
        assert!(cancel.load(Ordering::Acquire));
        assert!(
            tx.send(Ok(Answer::Skills(Response::Found(Vec::new()))))
                .is_err()
        );
        assert!(h.poll_discovery()?.is_none());
        let (tx, cancel) = pending(&mut h, Duration::ZERO);
        tx.send(Err("test fault".into())).unwrap();
        assert_eq!(h.poll_discovery()?.unwrap().card, Card::Task);
        assert!(cancel.load(Ordering::Acquire));
        let (tx, cancel) = pending(&mut h, Duration::ZERO);
        h.hear("cancel");
        assert!(cancel.load(Ordering::Acquire));
        drop(tx);
        let (_tx, cancel) = pending(&mut h, Duration::ZERO);
        h.hear("show settings");
        assert!(h.poll_discovery()?.is_none());
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(h.profile().jobs.len(), 2);
        assert!(h.profile().jobs.iter().all(|j| j.goal == "check inventory"
            && j.role == Role::Agent
            && j.skill.is_none()
            && j.provider.is_none()));
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
