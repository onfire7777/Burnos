//! Only the foreground user can change a workspace. A model never chooses
//! a root, opens the folder picker, grants access or creates a recent entry.
mod browse;

use super::*;
use crate::platform::folders::{Folder, OpenFolder, Place};
use browse::{SIZE, Start};

const STALE: &str = "That list changed. Say recent projects or browse a folder again.";

#[derive(Clone, Debug)]
pub(super) enum Change {
    Switch(OpenFolder),
    Forget(Folder),
}

enum Page {
    Browse(browse::Page),
    Recent { choices: Vec<Folder>, offset: usize },
}
struct Reading {
    receiver: Receiver<Result<browse::Page>>,
    cancel: Cancel,
    at: Instant,
}
impl Drop for Reading {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release)
    }
}

pub(super) struct Picker {
    private: OpenFolder,
    active: OpenFolder,
    page: Option<(Instant, Page)>,
    reading: Option<Reading>,
    workspaces: burnos_termws::WorkspaceRegistry,
    pinned: Option<burnos_termws::PinnedWorkspace>,
}

fn remember_workspace(
    registry: &mut burnos_termws::WorkspaceRegistry,
    root: &Path,
) -> Result<burnos_termws::WorkspaceId> {
    use burnos_termws::WorkspaceResolver;
    if let Some(found) = registry
        .list()
        .into_iter()
        .find(|workspace| workspace.canonical_root == root)
    {
        return Ok(found.id);
    }
    registry
        .register(root, None, Vec::new())
        .map(|workspace| workspace.id)
        .map_err(|error| error.to_string().into())
}

fn pin_active(
    registry: &mut burnos_termws::WorkspaceRegistry,
    root: &Path,
) -> Result<burnos_termws::PinnedWorkspace> {
    let id = remember_workspace(registry, root)?;
    crate::store::pin_registered(registry, &id)
}

impl Picker {
    pub fn initialize(store: &mut Store, requested: Option<&Path>) -> Result<Self> {
        let private = OpenFolder::open(&store.workspace())?;
        let active = if let Some(path) = requested {
            OpenFolder::open(&path.canonicalize()?)?
        } else {
            private.clone()
        };
        let selected = (active.folder != private.folder).then(|| active.folder.clone());
        if selected != store.data.projects.active {
            store.data.select_project(selected)?;
            store.save()?;
        }
        let mut workspaces = burnos_termws::WorkspaceRegistry::default();
        remember_workspace(&mut workspaces, &private.folder.path)?;
        let pinned = pin_active(&mut workspaces, &active.folder.path)?;
        Ok(Self {
            private,
            active,
            page: None,
            reading: None,
            workspaces,
            pinned: Some(pinned),
        })
    }
    pub fn root(&self) -> PathBuf {
        self.active.folder.path.clone()
    }
    pub fn handle(&self) -> OpenFolder {
        self.active.clone()
    }
    fn review_path(&self, folder: &Folder) -> String {
        if let Ok(rel) = folder.path.strip_prefix(&self.private.folder.path) {
            if rel.as_os_str().is_empty() {
                return "the private workspace".into();
            }
            return format!("private workspace/{}", rel.display());
        }
        if let Some(home) = std::env::home_dir().and_then(|p| p.canonicalize().ok())
            && let Ok(rel) = folder.path.strip_prefix(home)
        {
            return format!("Home/{}", rel.display());
        }
        folder.display()
    }
    pub fn check(&self) -> Result<()> {
        self.active.verify()
    }
    pub fn busy(&self) -> bool {
        self.reading.is_some()
    }
    pub fn close(&mut self) {
        self.reading = None;
        self.page = None;
    }
    fn page(&self) -> Result<&Page> {
        self.page
            .as_ref()
            .filter(|(time, _)| time.elapsed() < Duration::from_secs(90))
            .map(|(_, p)| p)
            .ok_or(STALE.into())
    }
    fn browse(&self) -> Result<&browse::Page> {
        match self.page()? {
            Page::Browse(page) => Ok(page),
            _ => Err("Say browse documents first.".into()),
        }
    }
    fn recent(&self) -> Result<(&[Folder], usize)> {
        match self.page()? {
            Page::Recent { choices, offset } => Ok((choices, *offset)),
            _ => Err("Say recent projects first.".into()),
        }
    }
}

fn position(n: &str, offset: usize) -> Result<usize> {
    number(n)
        .and_then(|n| n.checked_sub(1))
        .map(|n| n as usize)
        .and_then(|i| i.checked_sub(offset))
        .filter(|i| *i < SIZE)
        .ok_or("Choose a number from this page.".into())
}

fn folder_list(page: FolderPage) -> Reply {
    let mut words = format!("{}. {}.", page.title, page.location);
    for (i, name) in page.names.iter().enumerate() {
        words.push_str(&format!(" {}. {}.", page.first + i, name))
    }
    if page.names.is_empty() {
        words.push_str(" No matches.")
    }
    words.push_str(&format!(" {}.", page.hint));
    let mut r = Reply::new(Card::Project, words);
    r.view = View::Folders(page);
    r
}

impl Harness {
    fn browse_projects(&mut self, start: Start) -> Reply {
        self.projects.close();
        let (tx, receiver) = mpsc::channel();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let profile = self.store.dir.clone();
        std::thread::spawn(move || {
            let _ = tx.send(start.scan(&profile, &stop));
        });
        self.projects.reading = Some(Reading {
            receiver,
            cancel,
            at: Instant::now(),
        });
        Reply::silent(Card::Project, "Looking for folders…")
    }
    pub(super) fn poll_projects(&mut self) -> Result<Option<Reply>> {
        let Some(p) = &self.projects.reading else {
            if self
                .projects
                .page
                .as_ref()
                .is_some_and(|(t, _)| t.elapsed() >= Duration::from_secs(90))
            {
                self.projects.page = None;
            }
            return Ok(None);
        };
        if self.muted || self.input_off || !self.awake || self.dictating || self.has_pending() {
            self.projects.close();
            return Ok(None);
        }
        let result = match p.receiver.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) if p.at.elapsed() < Duration::from_secs(20) => {
                return Ok(None);
            }
            _ => Err(
                "Folder unavailable. Check your computer’s access settings and try again.".into(),
            ),
        };
        self.projects.reading = None;
        let page = result?;
        let r = page.show();
        self.projects.page = Some((Instant::now(), Page::Browse(page)));
        Ok(Some(r))
    }

    fn project_label(&self) -> String {
        self.profile()
            .projects
            .active
            .as_ref()
            .map(Folder::label)
            .unwrap_or_else(|| "Private workspace".into())
    }
    fn show_project(&self) -> Reply {
        let name = self.project_label();
        let count = self
            .profile()
            .jobs
            .iter()
            .filter(|j| j.role != Role::Talk)
            .count();
        let terms = self.profile().terminals.len();
        let mut r = Reply::new(
            Card::Project,
            format!(
                "Current folder. {name}. Say browse documents, browse desktop, or recent projects."
            ),
        );
        r.view = View::Facts {
            rows: vec![
                ("Folder", name),
                ("Tasks", count.to_string()),
                ("Terminals", terms.to_string()),
            ],
            hint: "Say “Browse Documents” or “Recent projects”",
        };
        r
    }
    fn recent_projects(&mut self, offset: usize) -> Result<Reply> {
        let recent = self.profile().projects.recent();
        if recent.is_empty() {
            self.projects.close();
            return Ok(Reply::new(
                Card::Project,
                "No other projects yet. Say browse documents or browse desktop.",
            ));
        }
        let choices = recent
            .iter()
            .skip(offset)
            .take(SIZE)
            .cloned()
            .collect::<Vec<_>>();
        if choices.is_empty() {
            return Err("This is the last page.".into());
        }
        let names = choices
            .iter()
            .map(|p| {
                let label = p.label();
                if recent
                    .iter()
                    .filter(|f| browse::key(&f.label()) == browse::key(&label))
                    .count()
                    > 1
                    || browse::key(&label) == browse::key(&self.project_label())
                {
                    self.projects.review_path(p)
                } else {
                    label
                }
            })
            .collect();
        let title = "Recent projects";
        let first = offset + 1;
        let hint = if recent.len() > offset + SIZE {
            format!("Say “Use project {first}” or “More projects”")
        } else {
            format!("Say “Use project {first}” or “Use private workspace”")
        };
        let r = folder_list(FolderPage {
            title,
            location: format!("Active · {}", self.project_label()),
            first,
            total: recent.len(),
            names,
            hint,
        });
        self.projects.page = Some((Instant::now(), Page::Recent { choices, offset }));
        Ok(r)
    }
    fn available_for_project(&self) -> Result<()> {
        if self.memory.changing() {
            return Err("Finish the memory update before switching projects.".into());
        }
        if self.terminal_workers.active() && self.monitors.is_empty() {
            return Err(
                "The previous command is stopping. Wait a moment, then switch projects.".into(),
            );
        }
        if !self.running.is_empty()
            || self.profile().jobs.iter().any(|j| {
                matches!(
                    j.status,
                    Status::Review | Status::Applying | Status::Waiting | Status::Running
                )
            })
        {
            return Err(
                "Finish or stop running tasks before switching projects. Say show running tasks."
                    .into(),
            );
        }
        Ok(())
    }
    fn review_project(&mut self, handle: OpenFolder) -> Result<Reply> {
        self.available_for_project()?;
        handle.verify()?;
        let folder = &handle.folder;
        if folder == &self.projects.active.folder {
            return Ok(self.show_project());
        }
        let private = folder == &self.projects.private.folder;
        if !private
            && (self.store.dir.starts_with(&folder.path)
                || folder.path.starts_with(&self.store.dir)
                    && !folder.path.starts_with(self.store.workspace())
                || std::env::home_dir()
                    .and_then(|h| h.canonicalize().ok())
                    .as_ref()
                    == Some(&folder.path))
        {
            return Err("Choose a project inside that folder, outside the BurnOS profile.".into());
        }
        let location = self.projects.review_path(folder);
        if location.len() > 1000
            || location.chars().any(char::is_control)
            || sensitive(&location)
            || self.providers.contains_key(&location)
        {
            return Err("Choose a project with a short, public name.".into());
        }
        let message = format!(
            "Use {location}? Agents can read here. Review edits and commands. Chat and memory stay shared."
        );
        Ok(self.review(Action::Project(Change::Switch(handle)), message))
    }
    pub(super) fn apply_project(&mut self, action: Change) -> Result<Reply> {
        let mut next = self.profile().clone();
        let root = match action {
            Change::Switch(handle) => {
                self.available_for_project()?;
                handle.verify()?;
                let selected =
                    (handle.folder != self.projects.private.folder).then(|| handle.folder.clone());
                next.select_project(selected)?;
                Some(handle)
            }
            Change::Forget(folder) => {
                next.projects.forget(&folder)?;
                None
            }
        };
        let prior = std::mem::replace(self.data(), next);
        if let Err(e) = self.store.save() {
            *self.data() = prior;
            return Err(e);
        }
        self.projects.close();
        self.readback = None;
        if let Some(chosen) = root {
            self.workspace = chosen.folder.path.clone();
            self.projects.active = chosen;
            if let Ok(pinned) = pin_active(
                &mut self.projects.workspaces,
                &self.projects.active.folder.path,
            ) {
                self.projects.pinned = Some(pinned);
            }
            self.task_board = None;
            self.job_workflows.clear();
            self.undo = None;
            self.waiting = Default::default();
            self.desktop.clear();
            #[cfg(any(windows, test))]
            self.clear_windows_agent();
            self.memory.interrupt();
            self.bump_speech();
            return Ok(self.show_project());
        }
        Ok(Reply::new(
            Card::Project,
            "Removed this project and its local task history. The files are unchanged.",
        ))
    }
}

impl Harness {
    pub(super) fn project_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        let card = match line {
            "show project path" | "show workspace path" | "what folder am i working in" => {
                Reply::new(Card::Project, self.projects.active.folder.display())
            }
            "show project"
            | "show workspace"
            | "current project"
            | "current workspace"
            | "what project am i in"
            | "which project is open"
            | "which project am i in" => self.show_project(),
            "show projects"
            | "list projects"
            | "show recent projects"
            | "recent projects"
            | "switch projects" => self.recent_projects(0)?,
            "more projects" | "next projects" | "previous projects" => {
                let (_, offset) = self.projects.recent()?;
                self.recent_projects(if line == "previous projects" {
                    offset.saturating_sub(SIZE)
                } else {
                    offset + SIZE
                })?
            }
            "use private workspace"
            | "use the private workspace"
            | "switch to private workspace"
            | "go back to the private workspace"
            | "close project"
            | "close the project" => self.review_project(self.projects.private.clone())?,
            "browse folders"
            | "browse project"
            | "show project folders"
            | "browse current project"
            | "browse this project"
            | "browse workspace"
            | "show folders" => self.browse_projects(Start::Project(self.projects.active.clone())),
            "more folders" | "next folders" | "previous folders" | "next folder page" => {
                let at = self.projects.browse()?.step(line != "previous folders")?;
                self.browse_projects(Start::Page(at))
            }
            "go up one folder" | "go up a folder" | "parent folder" | "back one folder" => {
                let at = self.projects.browse()?.at.up()?;
                self.browse_projects(Start::Page(at))
            }
            "clear folder filter" | "all folders" => {
                let at = self.projects.browse()?.at.filter("")?;
                self.browse_projects(Start::Page(at))
            }
            "use this folder"
            | "use current folder"
            | "use this as my project"
            | "use this as the project" => {
                let chosen = self.projects.browse()?.at.current.clone();
                self.review_project(chosen)?
            }
            _ if let Some(name) = suffix(
                line,
                &[
                    "filter folders for ",
                    "find folder named ",
                    "filter folders by ",
                    "find folders for ",
                ],
            ) =>
            {
                let at = self.projects.browse()?.at.filter(name)?;
                self.browse_projects(Start::Page(at))
            }
            _ if let Some(n) = suffix(
                line,
                &[
                    "use folder ",
                    "open folder ",
                    "choose folder ",
                    "browse folder ",
                ],
            ) =>
            {
                if line.starts_with("open folder ") && number(n).is_none() {
                    // The terminal has long supported "open folder <name>".
                    return Ok(None);
                }
                let page = self.projects.browse()?;
                let chosen = page.get(n)?;
                if line.starts_with("use ") || line.starts_with("choose ") {
                    self.review_project(chosen)?
                } else {
                    let at = page.at.child(chosen)?;
                    self.browse_projects(Start::Page(at))
                }
            }
            _ if let Some(n) = suffix(
                line,
                &[
                    "use project ",
                    "switch to project ",
                    "open project ",
                    "forget project ",
                    "remove recent project ",
                ],
            ) =>
            {
                let forget = line.starts_with("forget ") || line.starts_with("remove ");
                let choice = if forget || number(n).is_some() {
                    let (list, offset) = self.projects.recent()?;
                    list.get(position(n, offset)?).ok_or(STALE)?.clone()
                } else {
                    let key = browse::key(n);
                    let mut matches = self
                        .profile()
                        .projects
                        .recent()
                        .into_iter()
                        .filter(|p| !key.is_empty() && browse::key(&p.label()) == key);
                    let selected = matches.next().ok_or(
                        "No saved project by that name. Say recent projects or browse documents.",
                    )?;
                    if matches.next().is_some() {
                        return Err("More than one project has that name. Say recent projects and use a number.".into());
                    }
                    selected
                };
                if forget {
                    let review = format!(
                        "Remove {} from recent projects and clear its plan, task and terminal history? The files will stay.",
                        self.projects.review_path(&choice)
                    );
                    self.review(Action::Project(Change::Forget(choice)), review)
                } else {
                    self.review_project(choice.reopen()?)?
                }
            }
            _ if let Some(name) =
                suffix(line, &["browse ", "show folders in ", "list folders in "]) =>
            {
                let place = match name.strip_prefix("my ").unwrap_or(name) {
                    "documents" | "documents folder" => Place::Documents,
                    "desktop" | "desktop folder" => Place::Desktop,
                    "downloads" | "downloads folder" => Place::Downloads,
                    "home" | "home folder" => Place::Home,
                    _ => return Ok(None),
                };
                self.browse_projects(Start::Known(place))
            }
            _ => return Ok(None),
        };
        if !matches!(card.view, View::Folders(_)) && !self.projects.busy() {
            self.projects.close();
        }
        Ok(Some(card))
    }
}
impl Harness {
    pub(super) fn in_project(&self, text: String) -> String {
        match &self.profile().projects.active {
            Some(project) => format!("Project “{}”.\n{text}", project.label()),
            None => text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    use std::fs;

    #[test]
    fn stale_or_busy_pick_and_failed_save_leave_active_project_unchanged() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        h.model = brain::Dispatcher::dormant();
        let root = h.workspace.clone();
        fs::create_dir(root.join("Demo"))?;
        let other = OpenFolder::open(&root.join("Demo"))?;
        let picker = Start::Project(h.projects.active.clone())
            .scan(&h.store.dir, &AtomicBool::new(false))?;
        h.projects.page = Some((
            Instant::now() - Duration::from_secs(92),
            Page::Browse(picker),
        ));
        assert_eq!(h.hear("Use folder one").card, Card::Error);
        assert!(h.poll_projects()?.is_none() && h.projects.page.is_none());
        let mut task = Job::new(1, Role::Agent, "check");
        task.status = Status::Running;
        h.data().jobs.push(task);
        assert!(h.review_project(other.clone()).is_err());
        h.data().jobs[0].status = Status::Finished;
        let (done, wait) = mpsc::channel();
        h.terminal_workers.spawn(move || {
            let _ = wait.recv();
        });
        assert!(h.review_project(other.clone()).is_err());
        done.send(())?;
        let now = Instant::now();
        while h.terminal_workers.active() {
            assert!(now.elapsed() < Duration::from_secs(3));
            std::thread::yield_now();
        }
        let prior = serde_json::to_vec(h.profile())?;
        let path = dir.join("profile.json");
        if path.exists() {
            fs::remove_file(&path)?;
        }
        fs::create_dir(&path)?;
        assert!(h.apply_project(Change::Switch(other)).is_err());
        assert_eq!(h.workspace, root);
        assert_eq!(h.projects.root(), root);
        assert_eq!(serde_json::to_vec(h.profile())?, prior);
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
