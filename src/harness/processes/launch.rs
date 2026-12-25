//! Bind direct voice launches to one installed program. Agent and skill
//! calls never pass through the broad "run program" entry.
use super::*;

fn flags(raw: &str) -> String {
    flags_for(raw, cfg!(windows))
}

fn flags_for(raw: &str, windows: bool) -> String {
    let raw = raw.trim().trim_end_matches(['!', '?', ',']);
    let raw = if raw.ends_with('.') && !raw.ends_with("..") && !raw.ends_with(" .") {
        &raw[..raw.len() - 1]
    } else {
        raw
    };
    if raw.contains(['"', '\'']) {
        return raw.to_owned();
    }
    let mut parts = raw.split_whitespace().peekable();
    let mut args = Vec::new();
    if let Some(first) = parts.next() {
        let tool = if first.eq_ignore_ascii_case("rust")
            && parts.peek().is_some_and(|s| s.eq_ignore_ascii_case("c"))
        {
            parts.next();
            "rustc"
        } else if first.eq_ignore_ascii_case("python")
            && parts
                .peek()
                .is_some_and(|s| s.eq_ignore_ascii_case("three") || *s == "3")
        {
            parts.next();
            if windows { "python" } else { "python3" }
        } else if first.eq_ignore_ascii_case("dot")
            && parts.peek().is_some_and(|s| s.eq_ignore_ascii_case("net"))
        {
            parts.next();
            "dotnet"
        } else if first.eq_ignore_ascii_case(".net") {
            "dotnet"
        } else if first.eq_ignore_ascii_case("node")
            && parts.peek().is_some_and(|s| s.eq_ignore_ascii_case("js"))
        {
            parts.next();
            "node"
        } else if first.eq_ignore_ascii_case("node.js") {
            "node"
        } else {
            first
        };
        args.push(tool.to_owned());
    }
    while let Some(word) = parts.next() {
        if word.eq_ignore_ascii_case("double-version")
            || word.eq_ignore_ascii_case("double-dash-version")
        {
            args.push("--version".into());
            continue;
        }
        let mut flag = "";
        if word.eq_ignore_ascii_case("double")
            && parts.peek().is_some_and(|w| w.eq_ignore_ascii_case("dash"))
        {
            parts.next();
            flag = "--";
        } else if word.eq_ignore_ascii_case("dash") {
            flag = if parts.peek().is_some_and(|w| w.eq_ignore_ascii_case("dash")) {
                parts.next();
                "--"
            } else {
                "-"
            };
        }
        if !flag.is_empty() {
            args.push(format!("{flag}{}", parts.next().unwrap_or_default()));
        } else {
            args.push(word.to_owned());
        }
    }
    // Parakeet sometimes drops spoken punctuation in "rustc --version".
    // This compiler has no "version" subcommand. Do not generalize the
    // repair to other programs or change quoted arguments.
    if args.len() == 2
        && args[0].eq_ignore_ascii_case("rustc")
        && args[1].eq_ignore_ascii_case("version")
    {
        return "rustc --version".into();
    }
    args.join(" ")
}

impl Harness {
    pub(in crate::harness) fn launch_command(
        &mut self,
        line: &str,
        raw: &str,
    ) -> Result<Option<Reply>> {
        let line = commands::lead(line);
        let line = line.strip_prefix("terminal ").unwrap_or(line);
        let direct = suffix(
            line,
            &[
                "run program ",
                "run the program ",
                "run command ",
                "run the command ",
                "execute program ",
                "run in terminal ",
                "run in the terminal ",
                "open a terminal and run ",
            ],
        );
        let interactive = suffix(
            line,
            &[
                "start interactive program ",
                "run interactive program ",
                "open interactive program ",
            ],
        );
        let piped = line.strip_prefix("start piped program ");
        let Some(tail) = direct.or(interactive).or(piped) else {
            return Ok(None);
        };
        let raw = recall::spoken_tail(raw, tail);
        let mode = if interactive.is_some() {
            tools::TerminalMode::Console
        } else if piped.is_some() {
            tools::TerminalMode::Pipe
        } else {
            tools::TerminalMode::Closed
        };
        self.review_installed_program(&raw, mode).map(Some)
    }
    pub(in crate::harness) fn review_installed_program(
        &mut self,
        raw: &str,
        mode: tools::TerminalMode,
    ) -> Result<Reply> {
        if self.providers.contains_key(raw) || !tools::ordinary_terminal_text(raw) {
            return Err("Keep private details out of terminal commands.".into());
        }
        self.projects.check()?;
        let program = Program::explicit(&self.workspace, &flags(raw), mode)?;
        let id = match self.profile().current {
            Some(n) => n,
            None => self.open_terminal()?,
        };
        let (action, summary) = self.terminal_action(program, id, self.cwd(), None)?;
        Ok(self.review(action, summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_known_spoken_flags_and_verbs() {
        assert_eq!(
            flags("Git log dash dash oneline dash 5."),
            "Git log --oneline -5"
        );
        assert_eq!(flags("go test ./..."), "go test ./...");
        for heard in [
            "Rust C double-version.",
            "Rust C double dash version.",
            "Rust C version.",
        ] {
            assert_eq!(flags(heard), "rustc --version");
        }
        assert_eq!(
            flags("tool \"double dash value\""),
            "tool \"double dash value\""
        );
        assert_eq!(flags("go version."), "go version");
        assert_eq!(flags("rustc \"version\"."), "rustc \"version\"");
        assert_eq!(
            flags_for("python three double dash version.", false),
            "python3 --version"
        );
        assert_eq!(
            flags_for("python 3 dash m pytest.", false),
            "python3 -m pytest"
        );
        assert_eq!(
            flags_for("python three double dash version.", true),
            "python --version"
        );
        assert_eq!(
            flags_for("python 3 dash m pytest.", true),
            "python -m pytest"
        );
        assert_eq!(
            flags_for("dot net double dash version.", false),
            "dotnet --version"
        );
        assert_eq!(flags_for("Dot Net test.", true), "dotnet test");
        assert_eq!(
            flags_for("node js double dash version.", false),
            "node --version"
        );
        assert_eq!(flags_for("Node JS dash v.", true), "node -v");
    }
}
