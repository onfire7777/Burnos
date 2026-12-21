//! Derive one reusable local step from a successful task. Never copy
//! the task result, file name, search words or a model's explanation.
use super::*;

const READ: &str = "read a workspace file named each time";
const SEARCH: &str = "search workspace files for words supplied each time";
const PROGRAM: &str = "request approval to run ";

fn learned_step(job: &Job) -> Result<(&'static str, String)> {
    if job.status != Status::Finished
        || job.run == 0
        || job.provider.is_some()
        || job.memory_source.is_some()
        || !job.result_inputs.is_empty()
        || job.skill.is_some()
    {
        return Err("Choose a successful local task with a new step to save.".into());
    }
    let step = job.evidence.as_slice();
    match job.role {
        Role::Terminal if step == [format!("Program: {}", job.goal)] => {
            let program = Program::parse(&job.goal)?;
            if program.display() == job.goal {
                let name = match job.goal.split_whitespace().nth(1) {
                    Some("test") => "test suite",
                    Some("check") => "project check",
                    Some("build") => "build project",
                    Some("diff") => "review changes",
                    Some("status") => "project status",
                    _ => "terminal check",
                };
                return Ok((name, format!("{PROGRAM}{}", program.display())));
            }
        }
        Role::Agent if step == [format!("Workspace read: {}", job.goal)] => {
            let task = normal(&job.goal);
            if providers::local_read(&task) {
                return Ok(match task.as_str() {
                    "count files" | "count the files" => ("file count", "count files".into()),
                    "list files" | "list the files" => ("file list", "list files".into()),
                    _ if task.starts_with("find ") => ("project search", SEARCH.into()),
                    _ if task.starts_with("read file ") => ("file reader", READ.into()),
                    _ => return Err("I can't save that step.".into()),
                });
            }
        }
        _ => {}
    }
    Err("I can learn a file count, list, search, read or successful terminal command. Say show tasks.".into())
}

fn parse(line: &str) -> Option<(&str, Option<&str>)> {
    let rest = suffix(commands::polite(line), &["save ", "make ", "turn "])?;
    let (object, name) = [
        " as a skill",
        " as a saved skill",
        " into a skill",
        " a skill",
    ]
    .iter()
    .find_map(|p| rest.split_once(p))?;
    let name = if name.is_empty() {
        None
    } else {
        Some(suffix(name, &[" called ", " named "])?)
    };
    Some((object, name))
}

impl Harness {
    pub(super) fn learn_task(&mut self, line: &str) -> Result<Option<Reply>> {
        let Some((object, name)) = parse(line) else {
            return Ok(None);
        };
        if !self.profile().memory_on || !self.memory.connected() {
            return Err("Turn on Mnemosyne to save a skill.".into());
        }
        let job = self.task_for_lesson(object)?;
        let (suggestion, instruction) = learned_step(job)?;
        let lesson = Lesson::new(name.unwrap_or(suggestion), &instruction, None)?;
        Ok(Some(self.offer_lesson(job.id, job.run, lesson)))
    }

    fn offer_lesson(&mut self, id: u64, run: u64, lesson: Lesson) -> Reply {
        let message = format!(
            "Save task {id}, attempt {run}, as “{}” in Mnemosyne?\n{}.\nOnly the step is saved. Say “call it” and a new name to rename it.",
            lesson.name, lesson.instruction
        );
        self.review(Action::LearnTask { id, run, lesson }, message)
    }

    pub(in crate::harness) fn rename_lesson(&mut self, line: &str) -> Result<Option<Reply>> {
        let Some(Pending {
            action: Action::LearnTask { id, run, lesson },
            expires,
            ..
        }) = &self.pending
        else {
            return Ok(None);
        };
        let Some(name) = suffix(line, &["call it ", "name it ", "rename it "]) else {
            return Ok(None);
        };
        if *expires <= Instant::now() {
            self.dismiss_review()?;
            return Err("Review expired. Ask to save the task again.".into());
        }
        let (id, run, instruction) = (*id, *run, lesson.instruction.clone());
        self.dismiss_review()?;
        if sensitive(name) || self.providers.contains_key(name) {
            return Err("Give the skill a name without credentials.".into());
        }
        Ok(Some(self.offer_lesson(
            id,
            run,
            Lesson::new(name, &instruction, None)?,
        )))
    }

    pub(in crate::harness) fn save_task_lesson(
        &mut self,
        id: u64,
        run: u64,
        lesson: Lesson,
    ) -> Result<Reply> {
        let job = self
            .profile()
            .jobs
            .iter()
            .find(|j| j.id == id && j.run == run)
            .ok_or("That task changed. Choose the task again.")?;
        if learned_step(job)?.1 != lesson.instruction {
            return Err("That step changed. Review it again.".into());
        }
        self.send_skill(Call::Teach(lesson))
    }
}

pub(super) enum Step {
    Read,
    Search,
    Terminal(Program),
}

impl Step {
    /// Only an exact, single-instruction document can select the fast path.
    /// The document and skill revision are checked again after each review.
    pub(super) fn parse(instruction: &str) -> Result<Option<Self>> {
        Ok(match instruction {
            READ => Some(Self::Read),
            SEARCH => Some(Self::Search),
            s if s.starts_with(PROGRAM) => {
                let command = &s[PROGRAM.len()..];
                let program = Program::parse(command)?;
                if program.display() != command {
                    return Err("This step needs an exact supported command.".into());
                }
                Some(Self::Terminal(program))
            }
            _ => None,
        })
    }
    pub(super) fn bind(&self, input: &str) -> Result<String> {
        let input = input.trim_end_matches(['.', '!', '?', ',', ':']).trim();
        if input.len() > 350 || input.chars().any(char::is_control) || sensitive(&normal(input)) {
            return Err("Use a short value without secrets.".into());
        }
        let (verb, example) = match self {
            Self::Read => ("read file", "report dot text"),
            Self::Search => ("find", "blue"),
            Self::Terminal(_) if input.is_empty() => return Ok(String::new()),
            Self::Terminal(_) => {
                return Err(
                    "This skill uses its saved command. To change it, request a new command."
                        .into(),
                );
            }
        };
        if input.is_empty() {
            return Err(format!("Say use saved skill, its name, then for {example}.").into());
        }
        let prefix = format!("{verb} ");
        let goal = if normal(input).starts_with(&prefix) {
            input.to_string()
        } else {
            format!("{prefix}{input}")
        };
        if !providers::local_read(&normal(&goal)) {
            return Err("Name the input again.".into());
        }
        if matches!(self, Self::Read) {
            let arg = spoken_tail(
                &goal,
                normal(&goal).strip_prefix(&prefix).ok_or("Name a file.")?,
            );
            let path = tools::file_name(&arg);
            let path = Path::new(&path);
            if path.file_name().is_none() {
                return Err("Name a workspace file.".into());
            }
            for component in path.components() {
                let std::path::Component::Normal(name) = component else {
                    return Err("Stay inside the selected workspace.".into());
                };
                tools::check_component(name)?;
            }
            return Ok(format!("read file {}", path.display()));
        }
        Ok(goal)
    }
}

impl Harness {
    pub(super) fn review_terminal_skill(
        &mut self,
        skill: Skill,
        program: Program,
        digest: String,
    ) -> Result<Reply> {
        let terminal = match self.profile().current {
            Some(id) => id,
            None => self.open_terminal()?,
        };
        let cwd = self.cwd();
        let summary = format!("{}.\n{}", skill.source(), program.review(terminal, &cwd));
        let call = Call::Open(
            skill,
            Purpose::Execute {
                terminal,
                cwd,
                digest,
            },
        );
        Ok(self.review(Action::SavedSkill(call), self.in_project(summary)))
    }
    pub(super) fn run_terminal_skill(
        &mut self,
        skill: Skill,
        program: Program,
        terminal: u64,
        cwd: PathBuf,
    ) -> Result<Reply> {
        if self.profile().current != Some(terminal) || self.cwd() != cwd {
            return Err("Terminal changed. Use the skill again.".into());
        }
        self.create_job(
            &program.display(),
            Role::Terminal,
            Some(program),
            String::new(),
            JobInput::Skill(skill),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    use crate::store::fixture;

    fn completed() -> Job {
        let mut j = Job::new(1, Role::Agent, "find Canary");
        j.run = 4;
        j.status = Status::Finished;
        j.evidence.push("Workspace read: find Canary".into());
        j.result = "Program: cargo build --locked".into();
        j
    }

    #[test]
    fn learns_only_one_verified_local_step() -> Result<()> {
        let j = completed();
        assert_eq!(learned_step(&j)?.1, SEARCH);
        let mut copy = j.clone();
        copy.evidence.clear();
        assert!(learned_step(&copy).is_err());
        copy.evidence.push(j.result.clone());
        assert!(learned_step(&copy).is_err());
        copy.evidence.extend(j.evidence.clone());
        assert!(learned_step(&copy).is_err());
        copy = j.clone();
        copy.role = Role::Talk;
        assert!(learned_step(&copy).is_err());
        copy = j.clone();
        copy.status = Status::Failed;
        assert!(learned_step(&copy).is_err());
        copy = j.clone();
        copy.provider = Some("cloud".into());
        assert!(learned_step(&copy).is_err());
        copy = j.clone();
        copy.result_inputs.push((4, 1));
        assert!(learned_step(&copy).is_err());
        copy = j;
        copy.memory_source = Some("private".into());
        assert!(learned_step(&copy).is_err());
        Ok(())
    }

    #[test]
    fn review_binds_attempt_step_and_terminal() -> Result<()> {
        let dir = fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        h.data().jobs.push(completed());
        let lesson = Lesson::new("lookup", SEARCH, None)?;
        let _ = h.offer_lesson(1, 4, lesson.clone());
        let words = h.pending.as_ref().unwrap().words.clone();
        h.data().jobs[0].run += 1;
        let r = h.hear(&words);
        assert!(r.text.contains("changed"), "{r:?}");
        assert!(!h.has_pending());
        let wrong = Lesson::new("lookup", READ, None)?;
        assert!(
            h.save_task_lesson(1, 5, wrong)
                .unwrap_err()
                .to_string()
                .contains("step changed")
        );
        let _ = h.offer_lesson(1, 5, lesson);
        h.pending.as_mut().unwrap().expires = Instant::now();
        assert!(h.hear("call it canary").text.contains("expired"));
        let skill = Skill {
            name: "check".into(),
            id: "1".into(),
            revision: 1,
            effects: vec![],
            scripts: false,
            framework: false,
        };
        let program = Program::parse("cargo check --locked")?;
        let terminal = h.open_terminal()?;
        let cwd = h.cwd();
        h.data().terminals.get_mut(&terminal).unwrap().cwd = "other".into();
        assert!(
            h.run_terminal_skill(skill.clone(), program.clone(), terminal, cwd.clone())
                .is_err()
        );
        h.open_terminal()?;
        assert!(h.run_terminal_skill(skill, program, terminal, cwd).is_err());
        assert_eq!(h.profile().jobs.len(), 1);
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn steps_cannot_extend_terminal_authority() -> Result<()> {
        for invalid in [
            "run the tests",
            "test",
            "cargo test && git log",
            "rustc --version foo",
            "cargo check --locked\n",
        ] {
            assert!(Step::parse(&format!("{PROGRAM}{invalid}")).is_err());
        }
        let exact = Step::parse(&format!("{PROGRAM}cargo check --locked"))?.unwrap();
        assert!(exact.bind("--offline").is_err());
        assert!(Step::Read.bind("../file").is_err());
        assert!(Step::Read.bind(".hidden").is_err());
        assert!(Step::Read.bind("/root").is_err());
        assert_eq!(Step::Read.bind("Report dot text.")?, "read file Report.txt");
        assert!(Step::Search.bind("my password is private").is_err());
        assert_eq!(Step::Search.bind("find Mango")?, "find Mango");
        assert_eq!(
            Step::Read.bind("Next-Label.txt")?,
            "read file Next-Label.txt"
        );
        Ok(())
    }
}
