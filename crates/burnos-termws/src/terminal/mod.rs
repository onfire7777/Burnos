//! Bounded argv-only sessions. This layer validates executable selection;
//! callers are still responsible for approving the program, arguments,
//! environment and input. It is not a sandbox for the approved executable.

pub mod buffer;
pub mod process;
pub mod session;

pub use session::{LocalTerminalManager, LocalTerminalSession};

use crate::{CommandSpec, TerminalError, workspace::identity::OpenDirectory};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn invalid(reason: &str) -> TerminalError {
    TerminalError::InvalidCommand {
        reason: reason.into(),
    }
}
fn bad_dir(path: &Path) -> TerminalError {
    TerminalError::InvalidWorkingDirectory {
        path: path.to_owned(),
        reason: "directory missing, changed or outside the workspace".into(),
    }
}
fn unsafe_text(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || buffer::is_bidi(c))
}
fn check_name(name: &str, block_wrappers: bool) -> Result<(), TerminalError> {
    let name = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // std::process can implicitly run a command interpreter for batch files.
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.ends_with(".bat")
        || name.ends_with(".cmd")
    {
        return Err(invalid("unsupported executable name"));
    }
    if block_wrappers
        && matches!(
            name.strip_suffix(".exe").unwrap_or(&name),
            "sh" | "ash"
                | "bash"
                | "zsh"
                | "fish"
                | "csh"
                | "tcsh"
                | "ksh"
                | "dash"
                | "cmd"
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
        return Err(invalid("shells and command wrappers are disabled"));
    }
    Ok(())
}

fn validate(spec: &CommandSpec) -> Result<(), TerminalError> {
    let policy = &spec.command_policy;
    let unsafe_token = |s: &str| {
        s.len() > policy.max_arg_bytes
            || unsafe_text(s)
            || s.contains(['#', '&', '|', ';', '<', '>', '`', '$'])
    };
    if spec.program.trim().is_empty()
        || unsafe_token(&spec.program)
        || spec.args.len() > policy.max_args
        || spec.args.iter().any(|s| unsafe_token(s))
    {
        return Err(invalid(
            "empty program, invalid argv character or argument limit exceeded",
        ));
    }
    check_name(&spec.program, policy.disallow_shell_wrappers)?;
    let path = Path::new(&spec.program);
    if !path.is_absolute()
        && (spec.program.contains(['/', '\\', ':']) || spec.program.starts_with(['.', '-']))
    {
        return Err(invalid("use a bare installed program or an absolute path"));
    }
    if spec.interactive_stdin && !policy.allow_interactive_stdin {
        return Err(invalid("interactive stdin not approved"));
    }
    if spec.env.iter().any(|(key, value)| {
        key.is_empty() || key.contains('=') || unsafe_text(key) || value.contains('\0')
    }) {
        return Err(invalid("invalid environment entry"));
    }
    Ok(())
}

fn executable(path: &Path) -> Option<fs::Metadata> {
    let meta = path.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    #[cfg(windows)]
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    Some(meta)
}

fn resolve(spec: &CommandSpec) -> Result<(PathBuf, fs::Metadata), TerminalError> {
    let name = Path::new(&spec.program);
    let current = env::current_dir()
        .ok()
        .and_then(|dir| dir.canonicalize().ok());
    let forbidden = |file: &Path| {
        file.parent() == Some(spec.working_dir.as_path())
            || file.parent() == current.as_deref()
            || spec
                .workspace_root
                .as_ref()
                .is_some_and(|root| file.starts_with(root))
    };
    let candidate = |file: PathBuf| -> Result<Option<(PathBuf, fs::Metadata)>, TerminalError> {
        let Ok(resolved) = file.canonicalize() else {
            return Ok(None);
        };
        if forbidden(&file) || forbidden(&resolved) {
            return if name.is_absolute() {
                Err(invalid(
                    "cannot run an executable from the working directory or project",
                ))
            } else {
                Ok(None)
            };
        }
        let Some(meta) = executable(&resolved) else {
            return Ok(None);
        };
        let text = resolved
            .to_str()
            .ok_or_else(|| invalid("invalid executable path"))?;
        if unsafe_text(text) {
            return Err(invalid("unsafe executable path"));
        }
        check_name(text, spec.command_policy.disallow_shell_wrappers)?;
        Ok(Some((resolved, meta)))
    };
    if name.is_absolute() {
        if let Some(found) = candidate(name.to_owned())? {
            return Ok(found);
        }
    } else {
        // Resolve *before* chdir. In particular, never delegate a bare name
        // to Windows' current-directory-first executable search.
        let search = spec
            .env
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| env::var_os("PATH"))
            .unwrap_or_default();
        for dir in env::split_paths(&search).filter(|d| d.is_absolute()) {
            let Ok(dir) = dir.canonicalize() else {
                continue;
            };
            let file = dir.join(name);
            #[cfg(windows)]
            let file = if file.extension().is_none() {
                file.with_extension("exe")
            } else {
                file
            };
            if let Some(found) = candidate(file)? {
                return Ok(found);
            }
        }
    }
    Err(TerminalError::ProgramNotFound {
        program: spec.program.clone(),
    })
}

// Pending can outlive the review. Keep the resolved path and recheck it,
// rather than re-running PATH lookup with potentially different results.
struct Prepared {
    spec: CommandSpec,
    program: PathBuf,
    metadata: fs::Metadata,
    directories: Vec<OpenDirectory>,
}
impl Prepared {
    fn new(mut spec: CommandSpec) -> Result<Self, TerminalError> {
        validate(&spec)?;
        let cwd = spec
            .working_dir
            .canonicalize()
            .map_err(|_| bad_dir(&spec.working_dir))?;
        if !cwd.is_dir() || cwd.to_str().is_none_or(unsafe_text) {
            return Err(bad_dir(&spec.working_dir));
        }
        let mut directories = Vec::new();
        if let Some(root) = &spec.workspace_root {
            let pinned = OpenDirectory::open(root).map_err(|_| bad_dir(root))?;
            if !cwd.starts_with(pinned.canonical_path()) {
                return Err(bad_dir(&cwd));
            }
            spec.workspace_root = Some(pinned.canonical_path().to_owned());
            if cwd != pinned.canonical_path() {
                directories.push(OpenDirectory::open(&cwd).map_err(|_| bad_dir(&cwd))?);
            }
            directories.push(pinned);
        }
        spec.working_dir = cwd;
        let (program, metadata) = resolve(&spec)?;
        Ok(Self {
            spec,
            program,
            metadata,
            directories,
        })
    }
    fn recheck(&self) -> Result<(), TerminalError> {
        let cwd = &self.spec.working_dir;
        for d in &self.directories {
            d.verify().map_err(|_| bad_dir(d.canonical_path()))?;
        }
        if !cwd.is_dir() || cwd.canonicalize().as_ref().ok() != Some(cwd) {
            return Err(bad_dir(cwd));
        }
        let changed = || invalid("installed program changed before launch");
        let now = executable(&self.program).ok_or_else(changed)?;
        if self.program.canonicalize().ok().as_ref() != Some(&self.program)
            || now.len() != self.metadata.len()
            || now.modified().ok() != self.metadata.modified().ok()
        {
            return Err(changed());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (now.dev(), now.ino()) != (self.metadata.dev(), self.metadata.ino()) {
                return Err(changed());
            }
        }
        Ok(())
    }
}
