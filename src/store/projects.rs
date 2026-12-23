//! Keep task and terminal state separate per selected folder. Conversation
//! records belong to the speaker. IDs are never reset on a folder change.
use super::*;
use crate::platform::folders::Folder;

const LIMIT: usize = 8;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Projects {
    pub(crate) active: Option<Folder>,
    parked: Vec<Log>,
    #[serde(default)]
    pub(crate) plan: plan::Plan,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Log {
    project: Option<Folder>,
    jobs: Vec<Job>,
    terminals: BTreeMap<u64, Terminal>,
    current: Option<u64>,
    #[serde(default)]
    plan: plan::Plan,
}

impl Projects {
    pub(crate) fn recent(&self) -> Vec<Folder> {
        self.parked
            .iter()
            .filter_map(|d| d.project.clone())
            .collect()
    }
    pub(crate) fn forget(&mut self, folder: &Folder) -> Result<()> {
        let n = self
            .parked
            .iter()
            .position(|d| d.project.as_ref() == Some(folder))
            .ok_or("Refresh recent projects first.")?;
        self.parked.remove(n);
        Ok(())
    }
    pub(crate) fn clear_history(&mut self) {
        self.plan.items.clear();
        self.parked.clear()
    }
}

fn done(job: &Job) -> bool {
    matches!(
        job.status,
        Status::Cancelled | Status::Failed | Status::Finished
    )
}

impl Profile {
    pub(crate) fn select_project(&mut self, next: Option<Folder>) -> Result<()> {
        let current = &self.projects.active;
        if *current == next {
            return Ok(());
        }
        let logs = &mut self.projects.parked;
        let old = logs.iter().position(|log| log.project == next);
        if next.is_some()
            && old.is_none()
            && logs.iter().filter(|l| l.project.is_some()).count() + usize::from(current.is_some())
                >= LIMIT
        {
            return Err("Eight project folders are saved. Say recent projects, then forget project and its number.".into());
        }
        let restore = old.map(|n| logs.remove(n));
        let (talk, jobs) = std::mem::take(&mut self.jobs)
            .into_iter()
            .partition(|j| j.role == Role::Talk);
        let log = Log {
            project: std::mem::replace(&mut self.projects.active, next),
            jobs,
            terminals: std::mem::take(&mut self.terminals),
            current: self.current.take(),
            plan: std::mem::take(&mut self.projects.plan),
        };
        logs.insert(0, log);
        self.jobs = talk;
        if let Some(log) = restore {
            self.jobs.extend(log.jobs);
            self.jobs.sort_unstable_by_key(|j| j.id);
            self.terminals = log.terminals;
            self.current = log.current;
            self.projects.plan = log.plan;
        }
        Ok(())
    }
    fn logs(&self) -> impl Iterator<Item = &Vec<Job>> {
        std::iter::once(&self.jobs).chain(self.projects.parked.iter().map(|d| &d.jobs))
    }
    pub(crate) fn all_jobs_mut(&mut self) -> impl Iterator<Item = &mut Job> {
        self.jobs.iter_mut().chain(
            self.projects
                .parked
                .iter_mut()
                .flat_map(|log| log.jobs.iter_mut()),
        )
    }
    pub(crate) fn can_add_jobs(&self, count: usize) -> bool {
        self.logs()
            .flatten()
            .filter(|j| !done(j))
            .count()
            .saturating_add(count)
            <= 100
    }
    pub(crate) fn make_room(&mut self) -> Result<()> {
        // The original 100-job bound is shared by every project.
        while self.logs().map(Vec::len).sum::<usize>() >= 100 {
            let (row, slot, _) = self
                .logs()
                .enumerate()
                .filter_map(|(i, jobs)| {
                    let index = jobs.iter().position(done)?;
                    Some((i, index, jobs[index].id))
                })
                .min_by_key(|(_, _, id)| *id)
                .ok_or("Finish or clear old tasks first")?;
            if row == 0 {
                self.jobs.remove(slot);
            } else {
                self.projects.parked[row - 1].jobs.remove(slot);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::folders::OpenFolder;

    #[test]
    fn limits_are_global_and_private_work_can_always_resume() -> Result<()> {
        let dir = fixture();
        private_dir(&dir)?;
        let mut p = Profile::default();
        let mut folders = Vec::new();
        for i in 0..=LIMIT {
            let path = dir.join(format!("Demo-{i}"));
            private_dir(&path)?;
            folders.push(OpenFolder::open(&path)?.folder);
        }
        let mut task = Job::new(1, Role::Agent, "first");
        task.status = Status::Finished;
        p.jobs.push(task);
        let mut chat = Job::new(2, Role::Talk, "chat");
        chat.status = Status::Finished;
        p.jobs.push(chat);
        for f in &folders[..LIMIT] {
            p.select_project(Some(f.clone()))?;
            assert_eq!(p.jobs.len(), 1);
            assert_eq!(p.jobs[0].id, 2);
        }
        let snapshot = serde_json::to_vec(&p)?;
        assert!(p.select_project(Some(folders[LIMIT].clone())).is_err());
        assert_eq!(serde_json::to_vec(&p)?, snapshot);
        for n in 3..=100 {
            p.jobs.push(Job::new(n, Role::Agent, "paused"));
        }
        assert!(p.can_add_jobs(2));
        assert!(!p.can_add_jobs(3));
        p.make_room()?;
        assert_eq!(p.all_jobs_mut().count(), 99);
        assert!(p.all_jobs_mut().all(|j| j.id != 1));
        p.select_project(None)?;
        assert_eq!(p.jobs.len(), 1);
        assert_eq!(p.projects.recent().len(), LIMIT);
        p.select_project(Some(folders[LIMIT - 1].clone()))?;
        assert_eq!(p.jobs.len(), 99);
        p.select_project(None)?;
        p.projects.forget(&folders[0])?;
        p.select_project(Some(folders[LIMIT].clone()))?;
        p.projects.clear_history();
        assert_eq!(p.all_jobs_mut().count(), 1);
        assert!(p.projects.recent().is_empty());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

/// Pin a workspace already recorded beside the saved project state.
/// The saved project log, 90-second page expiry and spoken confirmation stay here.
pub(crate) fn pin_registered(
    registry: &burnos_termws::WorkspaceRegistry,
    id: &burnos_termws::WorkspaceId,
) -> Result<burnos_termws::PinnedWorkspace> {
    burnos_termws::WorkspaceResolver::get(registry, id).map_err(|error| error.to_string().into())
}
