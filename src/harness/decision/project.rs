//! Map a goal to an inspectable project tool. Arguments are typed, scoped
//! and validated again by Program. Do not infer an arbitrary executable.
use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Project {
    Rust,
    Node,
    Python,
    Go,
    Dotnet,
}
impl Project {
    fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Node => "Node",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Dotnet => ".NET",
        }
    }
}
fn named(line: &str) -> Option<Project> {
    use Project::*;
    line.split_whitespace().find_map(|word| {
        Some(match word {
            "cargo" | "rust" | "clippy" => Rust,
            "node" | "npm" | "javascript" => Node,
            "python" | "python3" | "pytest" => Python,
            "golang" => Go,
            "go" if line == "go"
                || line.ends_with(" in go")
                || line.ends_with(" with go")
                || line.split_once("go ").is_some_and(|(prefix, tail)| {
                    (prefix.is_empty() || prefix.ends_with(' '))
                        && matches!(
                            tail.split_whitespace().next(),
                            Some(
                                "vet"
                                    | "test"
                                    | "tests"
                                    | "build"
                                    | "project"
                                    | "code"
                                    | "module"
                                    | "program"
                                    | "workspace"
                                    | "language"
                            )
                        )
                }) =>
            {
                Go
            }
            "dotnet" | ".net" => Dotnet,
            _ => return None,
        })
    })
}
fn toolchains(root: &Path, cwd: &Path, line: &str) -> Result<Vec<Project>> {
    use Project::*;
    if let Some(tool) = named(line) {
        return Ok(vec![tool]);
    }
    let folder = tools::resolve(root, cwd)?;
    let has = |file: &str| folder.join(file).is_file();
    let mut types = Vec::new();
    if has("Cargo.toml") {
        types.push(Rust);
    }
    if has("go.mod") || has("go.work") {
        types.push(Go);
    }
    if has("package.json") {
        types.push(Node);
    }
    if has("pytest.ini") || has("pyproject.toml") || has("setup.py") || has("requirements.txt") {
        types.push(Python);
    }
    Ok(types)
}

fn program(
    tool: Option<Project>,
    intent: I,
    target: Option<&str>,
    line: &str,
) -> Result<Option<Program>> {
    use Project::*;
    let word = |term: &str| line.split_whitespace().any(|w| term == w);
    let command = match intent {
        I::Version => {
            let Some(cmd) = target
                .and_then(|s| processes::version_command(&normal(s)))
                .or_else(|| processes::version_request(line))
            else {
                return Ok(None);
            };
            cmd
        }
        I::Branch => {
            if word("branches") {
                "git branch --list"
            } else {
                "git branch --show-current"
            }
        }
        I::Changes => {
            if word("staged") {
                "git diff --staged --stat"
            } else if word("files") {
                "git diff --name-only"
            } else {
                "git diff --stat"
            }
        }
        I::GitStatus => "git status --short",
        I::Commits => {
            let n = target
                .and_then(number)
                .or_else(|| line.split_whitespace().find_map(number))
                .unwrap_or(if word("commit") { 1 } else { 5 });
            if !(1..=50).contains(&n) {
                return Err("Choose between one and fifty commits.".into());
            }
            return Program::parse(&format!("git log --oneline -{n}")).map(Some);
        }
        I::Test | I::Build | I::Check => {
            let Some(kind) = tool else {
                return Ok(None);
            };
            match (kind, intent) {
                (Rust, I::Test) if word("workspace") => "cargo test --workspace --locked",
                (Rust, I::Test) => "cargo test --locked",
                (Rust, I::Build) if word("release") || word("production") => {
                    "cargo build --release --locked"
                }
                (Rust, I::Build) => "cargo build --locked",
                (Rust, I::Check) if word("clippy") || word("warnings") => {
                    "cargo clippy --locked --all-targets"
                }
                (Rust, I::Check) if word("formatting") || word("formatted") => "cargo fmt --check",
                (Rust, I::Check) => "cargo check --locked",
                (Node, I::Test) => "npm test",
                (Node, I::Build) => "npm run build",
                (Node, I::Check) => "npm run check",
                (Python, I::Test) if cfg!(windows) => "python -m pytest -q",
                (Python, I::Test) => "python3 -m pytest -q",
                (Go, I::Test) => "go test ./...",
                (Go, I::Build) => "go build ./...",
                (Go, I::Check) => "go vet ./...",
                (Dotnet, I::Test) => "dotnet test",
                (Dotnet, I::Build) => "dotnet build",
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    Program::parse(command).map(Some)
}

impl Harness {
    pub(super) fn program_choice(
        &mut self,
        intent: I,
        request: &str,
        choice: &str,
    ) -> Result<Reply> {
        self.projects.check()?;
        let Some(program) = program(named(&normal(choice)), intent, None, request)? else {
            return Err("I don't know how to do that with this project.".into());
        };
        self.review_program(program, intent)
    }
    fn review_program(&mut self, program: Program, intent: I) -> Result<Reply> {
        let id = match self.profile().current {
            Some(i) => i,
            None => self.open_terminal()?,
        };
        let follow =
            matches!(intent, I::Test | I::Check | I::Build).then_some(FollowUp::ExplainFailures);
        let (action, summary) = self.terminal_action(program, id, self.cwd(), follow)?;
        Ok(self.review(action, summary))
    }
    pub(super) fn project_goal(&mut self, p: &Prediction, line: &str) -> Result<Option<Reply>> {
        self.projects.check()?;
        let cwd = self.cwd();
        let current = self.profile().current;
        if line.starts_with("terminal ")
            || line.starts_with("switch ")
            || line.starts_with("git ")
            || line.starts_with("cargo ")
            || line.starts_with("rustc ")
        {
            return Ok(None);
        }
        match p.intent {
            I::Terminal => {
                if line.contains(" and ")
                    || line.contains(" then ")
                    || line.contains("output")
                    || line.contains("run ")
                    || line.split_whitespace().any(|w| number(w).is_some())
                {
                    return Ok(None);
                }
                let id = self.open_terminal()?;
                Ok(Some(Reply::new(
                    Card::Terminal,
                    format!("Terminal {id} is ready. What would you like to do here?"),
                )))
            }
            I::Output | I::Watch => {
                if let Some(r) = self.process_command(line)? {
                    return Ok(Some(r));
                }
                if let Some(r) = self.terminal_follow_up(line)? {
                    return Ok(Some(r));
                }
                let id = p
                    .target
                    .as_deref()
                    .and_then(number)
                    .or_else(|| line.split_whitespace().find_map(number))
                    .or(current)
                    .ok_or("There isn't an active terminal.")?;
                if let Some(job) = self.active_terminal_job(id)? {
                    return if p.intent == I::Watch {
                        self.watched(job)
                    } else {
                        self.running_output(job, true)
                    }
                    .map(Some);
                }
                let last = &self
                    .profile()
                    .terminals
                    .get(&id)
                    .ok_or("That terminal isn't open.")?
                    .last;
                Ok(Some(Reply::new(
                    Card::Terminal,
                    if last.is_empty() {
                        format!("Terminal {id} is idle.")
                    } else {
                        last.clone()
                    },
                )))
            }
            I::Files | I::Count | I::Read | I::Find => {
                if line.contains(" and ")
                    || line.contains(" then ")
                    || line.contains("agent")
                    || line.contains("page ")
                    || line.contains("project folder")
                {
                    return Ok(None);
                }
                let text = match p.intent {
                    I::Files => tools::list(&self.workspace, &cwd)?,
                    I::Count => {
                        return self
                            .local_worker(line, crate::store::LocalRead::Count)
                            .map(Some);
                    }
                    I::Read => {
                        let Some(file) = p.target.as_deref() else {
                            return Ok(None);
                        };
                        tools::read(&self.workspace, &cwd.join(tools::file_name(file)))?
                    }
                    _ => {
                        let Some(query) = p.target.as_deref() else {
                            return Ok(None);
                        };
                        return self
                            .local_worker(line, crate::store::LocalRead::Find(query.into()))
                            .map(Some);
                    }
                };
                let id = match current {
                    Some(i) => i,
                    None => self.open_terminal()?,
                };
                self.data().terminals.get_mut(&id).unwrap().last = text.clone();
                self.store.save()?;
                Ok(Some(Reply::new(Card::Terminal, text)))
            }
            _ => {
                if let Some(r) = self.terminal_follow_up(line)? {
                    return Ok(Some(r));
                }
                if line.contains("agent")
                    || line.contains(" then ")
                    || line.contains(" and ")
                        && !line.contains("explain")
                        && !line.contains("tell me")
                {
                    return Ok(None);
                }
                let tool = if matches!(p.intent, I::Test | I::Build | I::Check) {
                    let mut options = toolchains(&self.workspace, &cwd, line)?;
                    let detected = options.first().copied();
                    options.retain(|kind| {
                        !matches!(
                            (kind, p.intent),
                            (Project::Python, I::Build | I::Check) | (Project::Dotnet, I::Check)
                        )
                    });
                    if options.is_empty()
                        && let Some(tool) = detected
                    {
                        return Ok(Some(self.ask_tool(&format!(
                                "I don't have a default command for that {} project. Which program would you like to run?",
                                tool.name()
                            ),vec![],Missing::Executable{mode:tools::TerminalMode::Closed,cwd,terminal:current})));
                    }
                    if let [language] = options.as_slice() {
                        Some(*language)
                    } else {
                        let (prompt, choices) = if options.is_empty() {
                            (
                                "I couldn't identify the project in this folder. Which tools should I use?",
                                match p.intent {
                                    I::Test => vec![
                                        Project::Rust,
                                        Project::Node,
                                        Project::Python,
                                        Project::Go,
                                    ],
                                    I::Build => vec![
                                        Project::Rust,
                                        Project::Node,
                                        Project::Go,
                                        Project::Dotnet,
                                    ],
                                    _ => vec![Project::Rust, Project::Node, Project::Go],
                                },
                            )
                        } else {
                            (
                                "I found more than one project here. Which tools should I use?",
                                options,
                            )
                        };
                        return Ok(Some(self.ask_tool(
                            prompt,
                            choices.into_iter().map(|t| t.name().to_string()).collect(),
                            Missing::Program {
                                intent: p.intent,
                                request: line.into(),
                                cwd,
                                terminal: current,
                            },
                        )));
                    }
                } else {
                    None
                };
                let Some(program) = program(tool, p.intent, p.target.as_deref(), line)? else {
                    return Ok(None);
                };
                self.review_program(program, p.intent).map(Some)
            }
        }
    }
}
