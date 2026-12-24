//! Voice terminal primitives. There is no shell expansion or ambient command execution.
use crate::{Result, store};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
mod manifest;
pub(crate) use manifest::Manifest;
mod output;
mod program;
pub(crate) use output::{ConsoleFrame, Monitor};
pub(crate) use program::ordinary as ordinary_terminal_text;
pub const OUTPUT: usize = 12 * 1024;
pub fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    format!(
        "{}…",
        &text[..text.floor_char_boundary(max.saturating_sub(3))]
    )
}
pub fn normal(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '!', '?', ',', ':'])
        .to_lowercase()
        .replace(['’', '\''], "")
        .replace([',', ';', '—'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
// Task, terminal and conversation numbers can grow past twenty. Accept
// ordinary English cardinals and exact unsigned digits. Do not turn a
// negative number or trailing instructions into a positive selection.
pub fn number(word: &str) -> Option<u64> {
    let word = word
        .trim()
        .trim_start_matches('#')
        .trim_end_matches(['.', ',', ':', '?', '!']);
    if word.is_empty() || word.len() > 128 {
        return None;
    }
    if word.as_bytes().iter().all(u8::is_ascii_digit) {
        return word.parse().ok();
    }
    if word.starts_with('-') || word.ends_with('-') {
        return None;
    }
    let word = word.replace('-', " ");
    let (high, tail) = if let Some((thousands, rest)) = word.split_once(" thousand") {
        let high = under_thousand(thousands).filter(|&n| n > 0)?;
        if rest.is_empty() {
            return Some(high * 1000);
        }
        let rest = rest.strip_prefix(' ')?;
        (high * 1000, rest.strip_prefix("and ").unwrap_or(rest))
    } else {
        (0, word.as_str())
    };
    Some(high + under_thousand(tail)?)
}
fn under_thousand(s: &str) -> Option<u64> {
    const SMALL: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let small = |n: &str| SMALL.iter().position(|x| *x == n).map(|i| i as u64);
    let digit = |n: &str| small(n).filter(|n| (1..=9).contains(n));
    let (base, rest) = if let Some((count, rest)) = s.split_once(" hundred") {
        let hundreds = digit(count)? * 100;
        if rest.is_empty() {
            return Some(hundreds);
        }
        let rest = rest.strip_prefix(' ')?;
        (hundreds, rest.strip_prefix("and ").unwrap_or(rest))
    } else {
        (0, s)
    };
    if let Some(n) = small(rest) {
        return Some(base + n);
    }
    let (tens, ones) = if let Some((a, b)) = rest.split_once(' ') {
        (a, digit(b)?)
    } else {
        (rest, 0)
    };
    let n = TENS.iter().position(|x| *x == tens)?;
    Some(base + (n as u64 + 2) * 10 + ones)
}
pub(crate) fn check_component(name: &std::ffi::OsStr) -> Result<()> {
    let name = name.to_str().ok_or("Use a Unicode file name")?;
    if name.starts_with('.')
        || name.contains([':', '\\', '\0'])
        || name.ends_with([' ', '.'])
        || name.chars().any(char::is_control)
    {
        return Err("Hidden or special paths are unavailable".into());
    }
    Ok(())
}
pub fn resolve(root: &Path, rel: &Path) -> Result<PathBuf> {
    let root = root.canonicalize()?;
    let mut p = root.clone();
    for c in rel.components() {
        match c {
            Component::CurDir => continue,
            Component::Normal(name) => {
                check_component(name)?;
                p.push(name);
                let info = fs::symlink_metadata(&p)?;
                if info.is_symlink() || (!info.is_dir() && !info.is_file()) {
                    return Err("Use a regular file or folder, without links".into());
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if info.file_attributes() & 0x400 != 0 {
                        return Err("Reparse points are unavailable".into());
                    }
                }
            }
            _ => return Err("Stay inside the selected workspace".into()),
        }
    }
    let p = p.canonicalize()?;
    if !p.starts_with(root) {
        return Err("Path leaves the workspace".into());
    }
    Ok(p)
}
pub(crate) fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let f = fs::File::open(path)?;
    if !f.metadata()?.is_file() {
        return Err("Expected a regular file".into());
    }
    let mut bytes = vec![];
    f.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(format!("File exceeds {limit} bytes").into());
    }
    Ok(bytes)
}
pub fn read(root: &Path, path: &Path) -> Result<String> {
    let p = resolve(root, path)?;
    let bytes = read_limited(&p, 256 * 1024)?;
    if bytes.contains(&0) {
        return Err("This looks like a binary file".into());
    }
    Ok(clip(&String::from_utf8(bytes)?, OUTPUT))
}
pub fn list(root: &Path, path: &Path) -> Result<String> {
    let mut names = vec![];
    let mut more = false;
    for entry in fs::read_dir(resolve(root, path)?)?.take(1001) {
        let e = entry?;
        if check_component(&e.file_name()).is_err() || e.file_type()?.is_symlink() {
            continue;
        }
        if names.len() >= 200 {
            more = true;
            break;
        }
        names.push(format!(
            "{}{}",
            e.file_name().to_string_lossy(),
            if e.file_type()?.is_dir() { "/" } else { "" }
        ));
    }
    names.sort();
    if more {
        names.push("Results truncated".to_string())
    }
    Ok(if names.is_empty() {
        "This folder is empty.".into()
    } else {
        clip(&names.join(", "), OUTPUT)
    })
}
pub fn search(root: &Path, dir: &Path, needle: &str, stop: &AtomicBool) -> Result<String> {
    search_local(root, dir, needle, stop, false)
}

/// Count all non-overlapping text occurrences within the same search
/// boundary. A path match is not a text hit. Do not retain matching lines.
pub(crate) fn count_matches(
    root: &Path,
    dir: &Path,
    needle: &str,
    stop: &AtomicBool,
) -> Result<String> {
    search_local(root, dir, needle, stop, true)
}

fn search_local(
    root: &Path,
    dir: &Path,
    needle: &str,
    stop: &AtomicBool,
    counts: bool,
) -> Result<String> {
    if needle.trim().is_empty() {
        return Err("Say what to search for".into());
    }
    let lower = needle.to_lowercase();
    let mut todo = vec![dir.to_owned()];
    let mut hits = vec![];
    let (mut matches, mut files) = (0, 0);
    let mut count = 0;
    let mut remaining = 8 * 1024 * 1024;
    let mut limited = false;
    'scan: while let Some(rel) = todo.pop() {
        for entry in fs::read_dir(resolve(root, &rel)?)? {
            if stop.load(Ordering::Relaxed) {
                return Err("Search cancelled".into());
            }
            count += 1;
            if count > 1000 || remaining == 0 || hits.len() >= 40 {
                limited = true;
                break 'scan;
            }
            let e = entry?;
            let name = e.file_name();
            let kind = e.file_type()?;
            if check_component(&name).is_err()
                || kind.is_symlink()
                || name == "target"
                || name == "node_modules"
            {
                continue;
            }
            let p = rel.join(name);
            if kind.is_dir() {
                if p.components().count() <= 10 {
                    todo.push(p)
                } else {
                    limited = true;
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            if !counts && p.to_string_lossy().to_lowercase().contains(&lower) {
                hits.push(p.display().to_string())
            }
            let limit = remaining.min(256 * 1024);
            if e.metadata()?.len() > limit as u64 {
                limited = true;
                continue;
            }
            let Ok(content) = read_limited(&resolve(root, &p)?, limit) else {
                limited = true;
                continue;
            };
            remaining -= content.len();
            if content.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&content) else {
                continue;
            };
            if counts {
                let n = text.to_lowercase().matches(lower.as_str()).count();
                matches += n;
                files += usize::from(n > 0);
            } else {
                for (i, line) in text.lines().enumerate() {
                    if line.to_lowercase().contains(&lower) {
                        hits.push(format!("{}:{} {}", p.display(), i + 1, clip(line, 180)));
                        if hits.len() >= 40 {
                            limited = true;
                            break 'scan;
                        }
                    }
                }
            }
        }
    }
    if counts {
        let found = if matches == 1 { "match" } else { "matches" };
        let unit = if files == 1 { "file" } else { "files" };
        let summary = format!("{matches} {found} in {files} {unit}.");
        return Ok(if limited {
            format!("Partial count. {summary} I couldn't check every file.")
        } else {
            summary
        });
    }
    if limited {
        hits.push("Search truncated.".into());
    }
    Ok(if hits.is_empty() {
        "No matches in readable text.".into()
    } else {
        clip(&hits.join("\n"), OUTPUT)
    })
}
pub fn file_name(spoken: &str) -> String {
    // Parakeet can produce “report.txt” or spell out “report dot text”.
    // Only translate spoken endings. A literal .text is a different file.
    let spoken = spoken.trim();
    let folded = spoken.to_ascii_lowercase();
    let (base, extension) = [
        (" dot text", ".txt"),
        (" dot t x t", ".txt"),
        (" dot txt", ".txt"),
        (" dot m d", ".md"),
        (" dot markdown", ".md"),
    ]
    .into_iter()
    .find_map(|(suffix, ext)| {
        folded
            .strip_suffix(suffix)
            .map(|name| (&spoken[..name.len()], ext))
    })
    .unwrap_or((spoken, ""));
    let mut path = base.to_owned();
    for (spoken, symbol) in [
        (" dot ", "."),
        (" slash ", "/"),
        (" underscore ", "_"),
        (" dash ", "-"),
    ] {
        for (start, _) in path.to_ascii_lowercase().rmatch_indices(spoken) {
            path.replace_range(start..start + spoken.len(), symbol);
        }
    }
    path.push_str(extension);
    path
}
pub fn note_name(spoken: &str) -> Result<String> {
    let s = spoken.trim();
    if s.is_empty() || s.len() > 80 || !s.chars().all(|c| c.is_alphanumeric() || " -_".contains(c))
    {
        return Err("Use a short note name with letters or numbers".into());
    }
    Ok(format!("{s}.md"))
}
#[derive(Clone, Debug)]
pub struct Edit {
    pub name: String,
    pub before: Option<String>,
    pub after: String,
}
impl Edit {
    pub fn propose(root: &Path, name: String, after: String) -> Result<Self> {
        Self::write(root, note_name(&name)?, after)
    }
    pub fn write(root: &Path, file: String, after: String) -> Result<Self> {
        let path = Path::new(&file);
        let dir = path.parent().ok_or("Specify a workspace file")?;
        if !resolve(root, dir)?.is_dir() {
            return Err("Choose an existing workspace folder".into());
        }
        check_component(path.file_name().ok_or("Name the file")?)?;
        if after.contains('\0') || file.len() > 220 {
            return Err("Use a short file name and plain text".into());
        }
        let before = if root.join(&file).try_exists()? {
            Some(String::from_utf8(read_limited(
                &resolve(root, Path::new(&file))?,
                OUTPUT,
            )?)?)
        } else {
            None
        };
        if after.is_empty() || after.len() > OUTPUT {
            return Err("Use shorter nonempty text".into());
        }
        Ok(Self {
            name: file,
            before,
            after,
        })
    }
    pub fn patch(root: &Path, path: String, old: String, new: String) -> Result<Self> {
        if old.is_empty() || old == new {
            return Err("Provide a distinct change and an exact match".into());
        }
        let raw = String::from_utf8(read_limited(&resolve(root, Path::new(&path))?, OUTPUT)?)?;
        if raw.matches(&old).count() != 1 {
            return Err("Expected a single match. Read the file and try again.".into());
        }
        let mut edit = Self::write(root, path, raw.replacen(&old, &new, 1))?;
        if edit.before.as_deref() != Some(raw.as_str()) {
            return Err("File changed while preparing the edit".into());
        }
        edit.before = Some(raw);
        Ok(edit)
    }
    pub fn preview(&self) -> String {
        let old = self.before.as_deref().unwrap_or("");
        let prefix = old
            .chars()
            .zip(self.after.chars())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>();
        let prefix = old[..prefix].rfind('\n').map_or(0, |i| i + 1);
        let (old, new) = (&old[prefix..], &self.after[prefix..]);
        let end = old
            .chars()
            .rev()
            .zip(new.chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>();
        let end = old[old.len() - end..].find('\n').map_or(0, |i| end - i);
        if self.before.is_none() {
            format!("Create {} with {}", self.name, new)
        } else {
            format!(
                "Edit {}. Replace “{}” with “{}”",
                self.name,
                &old[..old.len() - end],
                &new[..new.len() - end]
            )
        }
    }
    pub fn apply(&self, root: &Path) -> Result<()> {
        let path = Path::new(&self.name);
        let dir = resolve(root, path.parent().ok_or("Missing folder")?)?;
        let name = path.file_name().ok_or("Missing file name")?;
        check_component(name)?;
        let file = dir.join(name);
        if let Some(old) = &self.before {
            let existing = resolve(root, Path::new(&self.name))?;
            if read_limited(&existing, OUTPUT)? != old.as_bytes() {
                return Err("File changed. Propose the edit again.".into());
            }
            store::atomic_write(&file, self.after.as_bytes())?;
        } else {
            use std::io::Write;
            let mut f = fs::File::create_new(&file)?;
            // The file already exists once create_new succeeds. A partial
            // write or failed flush cannot be classified as safe to retry.
            f.write_all(self.after.as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(|_| store::UnconfirmedWrite)?;
            store::sync_parent(&file)?;
        }
        if read_limited(&file, OUTPUT).map_err(|_| store::UnconfirmedWrite)?
            != self.after.as_bytes()
        {
            return Err(store::UnconfirmedWrite.into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Bundle {
    pub name: String,
    pub content: String,
    pub hash: String,
    pub files: usize,
}
impl Bundle {
    pub fn load(root: &Path, spoken: &str) -> Result<Self> {
        let name = spoken.trim().replace(' ', "-");
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("Invalid skill name".into());
        }
        let base = resolve(root, Path::new(&name))?;
        let mut todo = vec![PathBuf::new()];
        let mut files = BTreeMap::new();
        let mut total = 0;
        let mut visited = 0;
        while let Some(rel) = todo.pop() {
            for e in fs::read_dir(resolve(&base, &rel)?)? {
                let e = e?;
                let p = rel.join(e.file_name());
                if matches!(
                    e.file_name().to_str(),
                    Some(".git" | "__pycache__" | "__pypackages__" | "metadata.json")
                ) {
                    continue;
                }
                visited += 1;
                if visited > 128 || p.components().count() > 10 {
                    return Err("Skill directory limit".into());
                }
                let full = resolve(&base, &p)?;
                if full.is_dir() {
                    todo.push(p);
                    continue;
                }
                let raw = read_limited(&full, 128 * 1024)?;
                total += raw.len();
                if total > 512 * 1024 {
                    return Err("Skill bundle exceeds 512 KiB".into());
                }
                let text = String::from_utf8(raw)?.replace("\r\n", "\n");
                files.insert(p.to_string_lossy().replace('\\', "/"), text);
            }
        }
        if !files.contains_key("SKILL.md") {
            return Err("Missing SKILL.md".into());
        }
        let mut h = Sha256::new();
        let mut content = String::new();
        for (path, text) in &files {
            h.update(format!("{path}\0{}\0{text}", text.len()).as_bytes());
            content.push_str(&format!("\n[{path}]\n{text}"));
        }
        let hash = h.finalize().iter().map(|x| format!("{x:02x}")).collect();
        Ok(Self {
            name,
            content,
            hash,
            files: files.len(),
        })
    }
}

pub type Cancel = Arc<AtomicBool>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminalMode {
    Closed,
    Pipe,
    Console,
}
#[derive(Clone, Debug)]
pub struct Program {
    name: String,
    args: Vec<String>,
    pinned: Option<program::Location>,
    folder: Option<Arc<crate::platform::folders::OpenFolder>>,
    pub(crate) directory: Option<PathBuf>,
    pub(crate) mode: TerminalMode,
    timeout: Duration,
}
impl Program {
    pub(crate) fn review(&self, terminal: u64, cwd: &Path) -> String {
        let folder = if cwd.as_os_str().is_empty() {
            "the workspace root".into()
        } else {
            format!("workspace/{}", cwd.display())
        };
        let mut message = format!(
            "Run {} in terminal {terminal} at {folder}? Code runs with your access.",
            self.display()
        );
        if let Some(target) = &self.pinned {
            message.push_str(&format!("\nFile {}.", target.path.display()));
        }
        match self.mode {
            TerminalMode::Closed => {}
            TerminalMode::Pipe => message.push_str(" Keep piped input open for reviewed text."),
            TerminalMode::Console => {
                message.push_str(" Keep console input open? Replies may appear on screen.")
            }
        }
        if self.timeout != Duration::from_secs(180) {
            message.push_str(&format!(" Time limit {} seconds.", self.timeout.as_secs()));
        }
        message
    }

    pub fn parse(text: &str) -> Result<Self> {
        let line = match text {
            "run tests" | "run the tests" | "test" => "cargo test --locked",
            "check the build" => "cargo check --locked",
            "build the project" => "cargo build --locked",
            "show changes" => "git diff --stat",
            "git status" => "git status --short",
            other => other,
        };
        let program = Self::words(line)?;
        if !program.project_tool() {
            return Err("Choose a project command, or say run program and name the installed tool yourself.".into());
        }
        Ok(program)
    }

    /// A Finder launch has a small PATH. Use installed programs at absolute
    /// locations and preserve the rustup proxy name. Never search "." or the
    /// currently selected project for a program to launch.
    fn command(&self, root: &Path) -> Result<Command> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut folders: Vec<_> = std::env::split_paths(&path)
            .filter(|p| p.is_absolute() && !p.starts_with(root))
            .collect();
        if let Some(dir) = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|d| d.join(".cargo")))
        {
            folders.push(dir.join("bin"));
        }
        #[cfg(target_os = "macos")]
        folders
            .extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
        #[cfg(windows)]
        if self.name == "git"
            && let Some(base) = std::env::var_os("ProgramFiles")
        {
            folders.push(PathBuf::from(base).join("Git/cmd"));
        }
        let filename = format!("{}{}", self.name, std::env::consts::EXE_SUFFIX);
        let program = folders
            .iter()
            .filter(|p| p.is_absolute())
            .map(|p| p.join(&filename))
            .find(|p| p.is_file() && p.canonicalize().is_ok_and(|t| !t.starts_with(root)))
            .ok_or_else(|| {
                format!(
                    "I couldn't find {}. Install it on this computer and try again.",
                    self.name
                )
            })?;
        if let Some(reviewed) = &self.pinned {
            reviewed.recheck(&program)?;
        }
        let mut command = Command::new(program);
        let dirs = folders
            .into_iter()
            .filter(|dir| dir.is_absolute() && !dir.starts_with(root));
        command.env_clear().env("PATH", std::env::join_paths(dirs)?);
        for (name, value) in std::env::vars_os() {
            if matches!(
                name.to_string_lossy().to_ascii_uppercase().as_str(),
                "HOME"
                    | "USER"
                    | "LOGNAME"
                    | "TMPDIR"
                    | "TEMP"
                    | "TMP"
                    | "LANG"
                    | "LC_ALL"
                    | "LC_CTYPE"
                    | "TZ"
                    | "SYSTEMROOT"
                    | "WINDIR"
                    | "PATHEXT"
                    | "COMSPEC"
                    | "USERPROFILE"
                    | "USERNAME"
                    | "APPDATA"
                    | "LOCALAPPDATA"
                    | "PROGRAMDATA"
                    | "PROGRAMFILES"
                    | "PROGRAMFILES(X86)"
                    | "PROGRAMW6432"
                    | "HOMEDRIVE"
                    | "HOMEPATH"
                    | "NUMBER_OF_PROCESSORS"
                    | "PROCESSOR_ARCHITECTURE"
                    | "RUSTUP_HOME"
                    | "RUSTUP_TOOLCHAIN"
                    | "CARGO_HOME"
                    | "SDKROOT"
                    | "DEVELOPER_DIR"
                    | "MACOSX_DEPLOYMENT_TARGET"
            ) {
                command.env(name, value);
            }
        }
        Ok(command)
    }
    pub(crate) fn launch_name(&self) -> &str {
        &self.name
    }
    pub(crate) fn launch_args(&self) -> &[String] {
        &self.args
    }
    pub(crate) fn launch_timeout(&self) -> Duration {
        self.timeout
    }
    pub(crate) fn closed_input(&self) -> bool {
        self.mode == TerminalMode::Closed
    }
    pub fn display(&self) -> String {
        shlex::try_join(
            std::iter::once(self.name.as_str()).chain(self.args.iter().map(String::as_str)),
        )
        .expect("Program words never contain NUL")
    }
}
pub fn execute(p: &Program, root: &Path, cwd: &Path, cancel: &Cancel) -> Result<(bool, String)> {
    execute_with_output(p, root, cwd, cancel, &Monitor::default())
}
pub(crate) fn execute_with_output(
    p: &Program,
    root: &Path,
    cwd: &Path,
    cancel: &Cancel,
    monitor: &Monitor,
) -> Result<(bool, String)> {
    if cancel.load(Ordering::Acquire) {
        return Err("Stopped before launch".into());
    }
    let mut cmd = p.command(root)?;
    let dir = p.reviewed_directory(root, cwd)?;
    #[cfg(unix)]
    if let Some(folder) = &p.folder {
        folder.anchor(&mut cmd)
    }
    cmd.args(&p.args)
        .current_dir(dir)
        .stdin(if p.mode == TerminalMode::Pipe {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("CARGO_TERM_COLOR", "never");
    if p.mode == TerminalMode::Console {
        return output::console::run(cmd, cancel, monitor, p.timeout);
    }
    output::run(&mut cmd, cancel, monitor, p.timeout)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spoken_selections_remain_unambiguous_after_twenty() {
        for (spoken, n) in [
            ("twenty-five", 25),
            ("forty three", 43),
            ("one hundred and three", 103),
            ("400", 400),
            ("two thousand six hundred and fifty-one", 2651),
        ] {
            assert_eq!(number(spoken), Some(n));
        }
        for spoken in [
            "-1",
            "two or three",
            "1 2",
            "one and four",
            "twenty-one more",
            "three hundred nine twelve",
            "plus one",
            "+3",
        ] {
            assert_eq!(number(spoken), None, "{spoken}")
        }
    }
    #[test]
    fn disallow_shell_and_arbitrary_subcommands() {
        for s in [
            "git checkout main",
            "cargo test && echo unsafe",
            "cargo publish",
            "git diff --output=out",
            "cargo fmt",
            "sh",
            "git -c x=y status",
        ] {
            assert!(Program::parse(s).is_err(), "{s}")
        }
        assert_eq!(
            Program::parse("run the tests").unwrap().display(),
            "cargo test --locked"
        );
    }
    #[test]
    fn file_extensions_follow_spoken_words_but_keep_literal_paths() {
        for input in [
            "Report.txt",
            "Report dot text",
            "Report Dot T X T",
            "Report dot TXT",
        ] {
            assert_eq!(file_name(input), "Report.txt");
        }
        assert_eq!(file_name("Report.text"), "Report.text");
        assert_eq!(
            file_name("Café Slash QA Dash Notes Dot M D"),
            "Café/QA-Notes.md"
        );
        assert_eq!(
            file_name("folder dot text slash report dot text"),
            "folder.text/report.txt"
        );
    }
    #[test]
    fn filesystem_boundaries_and_stale_edits() {
        let dir = store::fixture();
        fs::create_dir_all(&dir).unwrap();
        for path in ["../secret", "/", "a:b", ".env", "/etc/hosts"] {
            assert!(resolve(&dir, Path::new(path)).is_err())
        }
        let new = Edit::propose(&dir, "sample".into(), "first".into()).unwrap();
        new.apply(&dir).unwrap();
        assert!(new.apply(&dir).is_err());
        let edit = Edit::propose(&dir, "sample".into(), "second".into()).unwrap();
        fs::write(dir.join("sample.md"), "concurrent").unwrap();
        assert!(edit.apply(&dir).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, dir.join("link")).unwrap();
            assert!(resolve(&dir, Path::new("link/sample.md")).is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn hashes_support_files_and_normalizes_line_endings() {
        let dir = store::fixture();
        let base = dir.join("sample");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("SKILL.md"), "hi\r\n").unwrap();
        let a = Bundle::load(&dir, "sample").unwrap();
        fs::write(base.join("SKILL.md"), "hi\n").unwrap();
        let b = Bundle::load(&dir, "sample").unwrap();
        assert_eq!(a.hash, b.hash);
        fs::write(base.join("guide.md"), "extra").unwrap();
        let c = Bundle::load(&dir, "sample").unwrap();
        assert_ne!(a.hash, c.hash);
        assert_eq!(c.files, 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
