//! An explicit spoken launch is distinct from a proposal made by a
//! model or loaded from a saved skill. Both use argv and one review.
//! Never send the displayed representation to a shell.
use super::*;
use std::time::SystemTime;

const INVALID: &str = "Name one installed program and its arguments. Shell syntax and script wrappers aren't supported.";
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Location {
    pub(super) path: PathBuf,
    resolved: PathBuf,
    modified: SystemTime,
    size: u64,
}
impl Location {
    fn at(path: &Path) -> Result<Self> {
        let info = fs::metadata(path)?;
        if !info.is_file() {
            return Err(INVALID.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if info.permissions().mode() & 0o111 == 0 {
                return Err("That file isn't executable.".into());
            }
        }
        Ok(Self {
            path: path.to_owned(),
            resolved: path.canonicalize()?,
            modified: info.modified()?,
            size: info.len(),
        })
    }
    pub(super) fn recheck(&self, path: &Path) -> Result<()> {
        if &Self::at(path)? != self {
            return Err("The installed program changed. Review it again.".into());
        }
        Ok(())
    }
}

pub(crate) fn ordinary(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200b}'..='\u{200f}'|'\u{feff}'))
        && !output::scrub::sensitive(s) && !crate::harness::sensitive(&normal(s))
}
fn label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['-', '.'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b))
}

impl Program {
    pub(super) fn words(line: &str) -> Result<Self> {
        if line.len() > 1024
            || line.contains(['#', '&', '|', ';', '<', '>', '\u{60}', '$', '\\'])
            || !ordinary(line)
        {
            return Err(INVALID.into());
        }
        let mut words = shlex::split(line)
            .ok_or("Finish the quoted argument first.")?
            .into_iter();
        let name = words.next().ok_or(INVALID)?.to_ascii_lowercase();
        let name = if cfg!(windows) {
            name.strip_suffix(".exe").unwrap_or(&name)
        } else {
            &name
        };
        if !label(name)
            || name.contains(':')
            || name.ends_with('.')
            || words.len() > 48
            || matches!(
                name,
                "sh" | "bash"
                    | "zsh"
                    | "fish"
                    | "csh"
                    | "ksh"
                    | "dash"
                    | "cmd"
                    | "cmd.exe"
                    | "powershell"
                    | "pwsh"
                    | "sudo"
                    | "su"
                    | "env"
                    | "osascript"
                    | "wscript"
                    | "cscript"
                    | "runas"
                    | "xargs"
            )
        {
            return Err(INVALID.into());
        }
        let args: Vec<_> = words.collect();
        if args.iter().any(|a| !ordinary(a)) || !ordinary(&args.join(" ")) {
            return Err("Keep credentials out of terminal commands.".into());
        }
        Ok(Self {
            name: name.to_owned(),
            args,
            pinned: None,
            folder: None,
            directory: None,
            mode: TerminalMode::Closed,
            timeout: Duration::from_secs(180),
        })
    }
    // Deliberate user entry only. Agent and skill proposals always go
    // through parse() and cannot opt themselves into this route.
    pub(crate) fn explicit(root: &Path, text: &str, mode: TerminalMode) -> Result<Self> {
        let mut program = Self::words(text)?;
        let cmd = program.command(root)?;
        let file = Location::at(Path::new(cmd.get_program()))?;
        if !ordinary(file.path.to_str().ok_or(INVALID)?) {
            return Err(INVALID.into());
        }
        program.pinned = Some(file);
        program.mode = mode;
        if mode != TerminalMode::Closed {
            program.timeout = Duration::from_secs(900);
        }
        Ok(program)
    }
    pub(super) fn project_tool(&self) -> bool {
        let words = self.args.iter().map(String::as_str).collect::<Vec<_>>();
        let Some((&verb, rest)) = words.split_first() else {
            return false;
        };
        if verb == "--version" && rest.is_empty() {
            return matches!(
                self.name.as_str(),
                "git"
                    | "cargo"
                    | "rustc"
                    | "python"
                    | "python3"
                    | "node"
                    | "go"
                    | "uv"
                    | "bun"
                    | "deno"
                    | "java"
                    | "dotnet"
                    | "cmake"
            );
        }
        match (self.name.as_str(), verb) {
            ("cargo", "test" | "build" | "check" | "clippy") => {
                let mut args = rest.iter();
                let mut filter = false;
                while let Some(&arg) = args.next() {
                    match arg {
                        "--offline"
                        | "--locked"
                        | "--release"
                        | "--lib"
                        | "--all-targets"
                        | "--workspace"
                        | "--all-features"
                        | "--no-default-features"
                        | "--tests"
                        | "--bins"
                        | "--examples"
                        | "--quiet"
                        | "--verbose" => {}
                        "--test" | "-p" | "--package" | "--bin" | "--example" | "--features" => {
                            if !args.next().is_some_and(|s| label(s)) {
                                return false;
                            }
                        }
                        "--no-run" | "--doc" | "--no-fail-fast" if verb == "test" => {}
                        "--" if verb == "clippy" && args.as_slice() == ["-D", "warnings"] => {
                            return true;
                        }
                        _ if verb == "test" && !filter && label(arg) => filter = true,
                        _ => return false,
                    }
                }
                true
            }
            ("cargo", "fmt") => {
                rest.contains(&"--check") && rest.iter().all(|s| matches!(*s, "--check" | "--all"))
            }
            ("cargo", "tree" | "metadata") => {
                rest.contains(&"--offline")
                    && rest.iter().all(|s| {
                        matches!(*s, "--workspace" | "--locked" | "--offline" | "--no-deps")
                    })
            }
            ("git", "status") => rest
                .iter()
                .all(|s| matches!(*s, "--short" | "--branch" | "--porcelain")),
            ("git", "branch") => rest.is_empty() || matches!(rest, ["--list"] | ["--show-current"]),
            ("git", "log" | "show") => rest.iter().all(|s| {
                matches!(
                    *s,
                    "--oneline" | "--stat" | "--name-only" | "HEAD" | "--no-patch"
                ) || s
                    .strip_prefix('-')
                    .and_then(|n| n.parse::<u8>().ok())
                    .is_some_and(|n| (1..=50).contains(&n))
            }),
            ("git", "diff") => rest.iter().all(|s| {
                matches!(
                    *s,
                    "--stat"
                        | "--staged"
                        | "--cached"
                        | "--check"
                        | "--name-only"
                        | "--summary"
                        | "HEAD"
                )
            }),
            ("git", "ls-files") => rest.is_empty(),
            ("go", "test" | "build" | "vet") => rest.is_empty() || rest == ["./..."],
            ("go", "version") => rest.is_empty(),
            ("python" | "python3", "-m") => matches!(
                rest,
                ["pytest"] | ["pytest", "-q"] | ["unittest"] | ["unittest", "discover"]
            ),
            ("uv", "run") => matches!(rest, ["pytest"] | ["pytest", "-q"]),
            ("npm" | "pnpm" | "yarn" | "bun", "test") => rest.is_empty(),
            ("npm" | "pnpm" | "yarn" | "bun", "run") => {
                matches!(rest, ["test" | "build" | "check" | "lint" | "typecheck"])
            }
            ("dotnet", "test" | "build") => rest.is_empty(),
            _ => false,
        }
    }
    // A project can stay unchanged while a nested checkout or build
    // folder is replaced. Remember the actual chosen subdirectory too.
    pub(crate) fn bind_directory(&mut self, root: &Path, cwd: &Path) -> Result<()> {
        let path = resolve(root, self.directory.as_deref().unwrap_or(cwd))?;
        self.folder = Some(Arc::new(crate::platform::folders::OpenFolder::open(&path)?));
        Ok(())
    }
    pub(crate) fn reviewed_directory(&self, root: &Path, cwd: &Path) -> Result<PathBuf> {
        let path = resolve(root, cwd)?;
        if let Some(pinned) = &self.folder {
            if pinned.folder.path != path {
                return Err("The terminal folder changed. Please review it again.".into());
            }
            pinned.verify()?;
        }
        Ok(path)
    }
    pub(crate) fn settings(
        &mut self,
        root: &Path,
        dir: Option<String>,
        seconds: Option<u64>,
    ) -> Result<()> {
        if let Some(s) = seconds {
            if !(1..=3600).contains(&s) {
                return Err("Choose a timeout from one second to one hour.".into());
            }
            self.timeout = Duration::from_secs(s);
        }
        if let Some(s) = dir {
            let p = PathBuf::from(&s);
            if s.len() > 260 || !ordinary(&s) || !resolve(root, &p)?.is_dir() {
                return Err("Use an existing folder inside this project.".into());
            }
            self.directory = Some(p);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposals_are_scoped_separately_from_literal_user_launches() {
        for program in [
            "cargo test -p my_crate --locked",
            "python3 -m pytest -q",
            "go test ./...",
            "git log --oneline -12",
            "npm run lint",
            "dotnet test",
        ] {
            assert!(Program::parse(program).is_ok(), "{program}");
        }
        for program in [
            "rustc main.rs",
            "git push",
            "python3 -c hello",
            "npm run publish",
            "cat",
            "cargo test -p --help",
            "cargo test -- --list",
        ] {
            assert!(Program::parse(program).is_err(), "{program}");
        }
        for program in [
            "sh -c foo",
            "env sh",
            "sudo foo",
            "../tool",
            "cat | more",
            "cmd /c time",
            "test;echo",
            "a '",
            "x \u{202e}text",
        ] {
            assert!(Program::words(program).is_err(), "{program}");
        }
        assert_eq!(
            Program::words("printf '%s' \"Blue Sky\"").unwrap().args,
            ["%s", "Blue Sky"]
        );
    }

    #[test]
    fn model_workdir_is_project_relative_and_timeout_is_bounded() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut p = Program::parse("cargo test").unwrap();
        for (dir, secs) in [("..", 1), ("Cargo.toml", 50), ("src", 0), ("src", 3601)] {
            assert!(p.settings(root, Some(dir.into()), Some(secs)).is_err());
        }
        p.settings(root, Some("src".into()), Some(60)).unwrap();
        assert_eq!(p.directory.unwrap(), Path::new("src"));
        assert_eq!(p.timeout, Duration::from_secs(60));
    }
}
