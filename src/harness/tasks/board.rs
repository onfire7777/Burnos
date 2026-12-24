//! A voice selection is a short-lived list of exact attempts. Newly arrived
//! results never change which task "the second agent" refers to.
use super::*;

const SIZE: usize = 4;
const TTL: Duration = Duration::from_secs(90);
const REOPEN: &str = "That task list changed or expired. Say show agents.";
type Key = (u64, u64);

pub(crate) struct Board {
    order: Vec<Key>,
    offset: usize,
    selected: Option<u64>,
    title: &'static str,
    at: Instant,
    conversation: u64,
}

fn key(j: &Job) -> Key {
    (j.id, j.run)
}

fn current(jobs: &[Job], key: Key) -> Option<&Job> {
    jobs.iter()
        .find(|j| j.id == key.0 && j.run == key.1 && j.role != Role::Talk)
}

pub(super) fn active(status: &Status) -> bool {
    matches!(
        status,
        Status::Running | Status::Review | Status::Waiting | Status::Applying
    )
}

fn row(j: &Job, jobs: &[Job]) -> TaskRow {
    let parent = j.parent.and_then(|k| current(jobs, k)).map(|p| p.id);
    let role = match j.role {
        Role::Terminal => "Terminal",
        _ if parent.is_some() => "Subagent",
        _ if !j.result_inputs.is_empty() => "Local summary",
        _ if j.provider.is_some() => "Cloud agent",
        _ => "Agent",
    };
    TaskRow {
        id: j.id,
        role,
        parent,
        goal: clip(&j.goal, 100),
        state: Harness::job_state(j).to_owned(),
        status: j.status.clone(),
    }
}

fn spoken_goal(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max {
        return trimmed
            .trim_end_matches(['.', ',', '!', '?', '…'])
            .to_owned();
    }
    let cut = trimmed.floor_char_boundary(max);
    let prefix = &trimmed[..cut];
    // Prefer ending at a complete sentence boundary rather than trailing off
    // mid-clause (for example "Why did this task fail? Use the reason in its").
    if let Some((idx, ch)) = prefix
        .char_indices()
        .rev()
        .find(|&(i, ch)| {
            matches!(ch, '.' | '!' | '?')
                && i >= max / 4
                && trimmed[i + ch.len_utf8()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
    {
        return trimmed[..idx + ch.len_utf8()].trim().to_owned();
    }
    let at_boundary = trimmed[cut..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '.' | ',' | '!' | '?' | ';' | ':'));
    let chosen = if at_boundary {
        prefix
    } else if let Some((space, _)) = prefix
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        && space >= max / 3
    {
        &prefix[..space]
    } else {
        prefix
    };
    chosen
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '…')
        })
        .to_owned()
}

impl Board {
    fn new(p: &Profile, only_agents: bool, running: bool, pair: Option<u64>) -> Self {
        let jobs = &p.jobs;
        let mut items: Vec<_> = jobs
            .iter()
            .filter(|j| j.role != Role::Talk && (!only_agents || j.role == Role::Agent))
            .filter(|j| !running || active(&j.status))
            .filter(|j| pair.is_none() || j.batch == pair)
            .collect();
        // Keep siblings in the order they were spoken and children under
        // their exact parent. Recent, active groups come first.
        let group = |j: &Job| {
            let parent = j.parent.and_then(|k| current(jobs, k)).unwrap_or(j);
            (parent.batch.unwrap_or(parent.id), parent.id)
        };
        let live: std::collections::BTreeSet<_> = items
            .iter()
            .filter(|j| active(&j.status))
            .map(|j| group(j).0)
            .collect();
        items.sort_by_cached_key(|j| {
            let (group, root) = group(j);
            (!live.contains(&group), std::cmp::Reverse(group), root, j.id)
        });
        Self {
            order: items.into_iter().map(key).collect(),
            title: match (pair, only_agents, running) {
                (Some(_), _, _) => "Agents",
                (_, true, true) => "Active agents",
                (_, false, true) => "Active tasks",
                (_, true, false) => "Agents",
                _ => "Tasks",
            },
            offset: 0,
            selected: None,
            at: Instant::now(),
            conversation: p.conversation,
        }
    }

    fn page<'a>(&self, p: &'a Profile) -> Result<Vec<&'a Job>> {
        if self.at.elapsed() >= TTL || p.conversation != self.conversation {
            return Err(REOPEN.into());
        }
        self.order
            .iter()
            .skip(self.offset)
            .take(SIZE)
            .map(|k| current(&p.jobs, *k).ok_or_else(|| REOPEN.into()))
            .collect()
    }

    fn view(&self, p: &Profile) -> Result<TaskPage> {
        Ok(TaskPage {
            title: self.title,
            first: self.offset + 1,
            total: self.order.len(),
            rows: self.page(p)?.into_iter().map(|j| row(j, &p.jobs)).collect(),
        })
    }

    fn display(&self, p: &Profile) -> Result<Reply> {
        let page = self.view(p)?;
        let text = page
            .rows
            .iter()
            .map(|r| {
                let from = r
                    .parent
                    .map(|id| format!(" for task {id}"))
                    .unwrap_or_default();
                format!("Task {}{from}. {}. {}", r.id, r.state, clip(&r.goal, 65))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut r = Reply::new(Card::Task, text);
        r.spoken = page
            .rows
            .iter()
            .map(|row| {
                let goal = spoken_goal(&row.goal, 48);
                let end = if goal.ends_with(['.', '!', '?']) {
                    ""
                } else {
                    "."
                };
                format!("Task {}, {}. {goal}{end}", row.id, row.state)
            })
            .collect::<Vec<_>>()
            .join(" ");
        if self.offset + SIZE < self.order.len() {
            r.spoken.push_str(" Say more tasks.");
        }
        r.view = View::Tasks(page);
        Ok(r)
    }

    #[cfg(test)]
    pub(super) fn expire(&mut self) {
        self.at -= TTL
    }
}

impl Harness {
    pub(in crate::harness) fn open_tasks(
        &mut self,
        agents: bool,
        running: bool,
        pair: Option<u64>,
    ) -> Result<Reply> {
        self.sync_job_workflows();
        let board = Board::new(self.profile(), agents, running, pair);
        if board.order.is_empty() {
            self.task_board = None;
            return Ok(Reply::new(
                Card::Task,
                match (running, agents) {
                    (true, true) => "No agents are running.",
                    (true, false) => "Nothing is running.",
                    (false, true) => "There are no agent tasks yet.",
                    _ => "There are no tasks yet.",
                },
            ));
        }
        let mut r = board.display(self.profile())?;
        let notes: Vec<String> = board
            .page(self.profile())?
            .into_iter()
            .map(|job| {
                if job_evidence_verified(job.id, &job.goal, &job.result, &job.evidence) {
                    format!("Task {} evidence is verified.", job.id)
                } else {
                    format!("Task {} evidence is not verified.", job.id)
                }
            })
            .collect();
        if !notes.is_empty() {
            r.text.push('\n');
            r.text.push_str(&notes.join(" "));
        }
        self.task_board = Some(board);
        Ok(r)
    }

    pub(in crate::harness) fn page_tasks(&mut self, next: Option<bool>) -> Result<Reply> {
        let b = self.task_board.as_mut().ok_or("Say show tasks first.")?;
        let old = b.offset;
        if let Some(next) = next {
            if next {
                if old + SIZE >= b.order.len() {
                    return Err("That's the last task page.".into());
                }
                b.offset += SIZE;
            } else {
                if old == 0 {
                    return Err("That's the first task page.".into());
                }
                b.offset -= SIZE;
            }
        }
        match b.display(&self.store.data) {
            Ok(r) => {
                b.at = Instant::now();
                if old != b.offset {
                    b.selected = None;
                }
                Ok(r)
            }
            Err(e) => {
                b.offset = old;
                Err(e)
            }
        }
    }

    pub(crate) fn refresh_tasks(&self, reply: &mut Reply) -> bool {
        let Some(board) = &self.task_board else {
            return false;
        };
        let Ok(view) = board.view(self.profile()) else {
            return false;
        };
        reply.view = View::Tasks(view);
        true
    }

    pub(in crate::harness) fn task_for_lesson(&self, object: &str) -> Result<&Job> {
        if matches!(object, "that" | "it")
            && let Some(board) = &self.task_board
        {
            let page = board.page(self.profile())?;
            if let Some(id) = board.selected {
                return page
                    .into_iter()
                    .find(|j| j.id == id)
                    .ok_or_else(|| REOPEN.into());
            }
            if page.len() != 1 {
                return Err("Which one? Say save task and its number as a skill.".into());
            }
            return Ok(page[0]);
        }
        self.resolve_task(
            target(object)?.ok_or("Say save task one as a skill.")?,
            "save",
        )
    }

    pub(super) fn locate_row(&self, pos: &str, agent: bool) -> Result<u64> {
        let board = self
            .task_board
            .as_ref()
            .ok_or("Say show agents first, then use the position or task number.")?;
        let mut visible = board.page(self.profile())?;
        if agent {
            visible.retain(|j| j.role == Role::Agent);
        }
        let choice = match pos {
            "first" | "1st" => visible.first(),
            "second" | "2nd" => visible.get(1),
            "third" | "3rd" => visible.get(2),
            "fourth" | "4th" => visible.get(3),
            "other"
                if visible.len() == 2 && visible.iter().any(|j| Some(j.id) == board.selected) =>
            {
                visible.iter().find(|j| Some(j.id) != board.selected)
            }
            "other" => return Err("Which one? Say the task number.".into()),
            _ => None,
        };
        choice
            .map(|j| j.id)
            .ok_or_else(|| "That position isn't on this page. Say show tasks.".into())
    }

    pub(super) fn picked(&mut self, id: u64) {
        if let Some(b) = &mut self.task_board
            && let Some(k) = b
                .order
                .iter_mut()
                .skip(b.offset)
                .take(SIZE)
                .find(|k| k.0 == id)
            && let Some(job) = self.store.data.jobs.iter().find(|j| j.id == id)
            && b.at.elapsed() < TTL
        {
            *k = key(job);
            b.selected = Some(id);
            b.at = Instant::now();
        }
    }

    pub(super) fn agent_pair(&self) -> Result<[&Job; 2]> {
        let b = self.task_board.as_ref().ok_or("Say show agents first.")?;
        let agents: Vec<_> = b
            .page(self.profile())?
            .into_iter()
            .filter(|j| j.role == Role::Agent)
            .collect();
        let [first, second] = agents.as_slice() else {
            return Err(
                "I need exactly two agents on the current page. Say read task and its number."
                    .into(),
            );
        };
        Ok([first, second])
    }
    pub(super) fn compare_agents(&self) -> Result<Reply> {
        let [first, second] = self.agent_pair()?;
        let summary = |j: &Job| {
            let result = if active(&j.status) { "" } else { &j.result };
            format!("{}\n{}", Self::describe_job(j), result)
        };
        Ok(Reply::new(
            Card::Task,
            format!("{}\n\n{}", summary(first), summary(second)),
        ))
    }
}
