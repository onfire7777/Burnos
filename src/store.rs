//! Versioned, isolated per-user state. A crash must never replay a side effect.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn home() -> PathBuf {
    if let Some(path) = std::env::var_os("BURNOS_HOME") {
        return PathBuf::from(path);
    }
    #[cfg(windows)]
    let p = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let p = std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library/Application Support"));
    p.expect("A user profile is required").join("BurnOS 2")
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Paused,
    Cancelled,
    Finished,
    Failed,
    Unconfirmed,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Role {
    Talk,
    Agent,
    Terminal,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub role: Role,
    pub goal: String,
    pub run: u64,
    pub status: Status,
    pub result: String,
    pub progress: String,
    pub created: u64,
    pub terminal: Option<u64>,
    #[serde(default)]
    pub parent: Option<(u64, u64)>,
    pub cwd: PathBuf,
    pub evidence: Vec<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Terminal {
    pub cwd: PathBuf,
    pub last: String,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Fact {
    pub text: String,
    pub created: u64,
    pub source: String,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Dialogue {
    pub request: String,
    pub answer: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Profile {
    pub version: u32,
    pub onboarded: bool,
    pub next_id: u64,
    pub jobs: Vec<Job>,
    pub terminals: BTreeMap<u64, Terminal>,
    pub current: Option<u64>,
    pub next_terminal: u64,
    pub facts: Vec<Fact>,
    pub history: Vec<Dialogue>,
    /// First turn of the active conversation in the bounded history.
    pub chat_start: usize,
    pub conversation: u64,
    pub memory_on: bool,
    pub record_turns: bool,
    pub voice: String,
    pub speed: u16,
    pub volume: u8,
    pub pause_ms: u32,
    pub threshold: f32,
    pub wake: Option<String>,
    pub size: u32,
    pub topmost: bool,
    pub location: Option<[i32; 2]>,
    pub device: Option<String>,
    pub input_off: bool,
    pub muted: bool,
    pub skill_pins: BTreeMap<String, String>,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            version: 1,
            onboarded: false,
            next_id: 1,
            next_terminal: 1,
            voice: "af".into(),
            speed: 100,
            volume: 72,
            pause_ms: 700,
            threshold: 0.40,
            size: 210,
            topmost: true,
            jobs: vec![],
            terminals: BTreeMap::new(),
            current: None,
            facts: vec![],
            history: vec![],
            chat_start: 0,
            conversation: 1,
            memory_on: true,
            record_turns: true,
            wake: None,
            location: None,
            device: None,
            input_off: false,
            muted: false,
            skill_pins: BTreeMap::new(),
        }
    }
}
impl Profile {
    pub fn recent_chat(&self) -> Vec<Dialogue> {
        use crate::tools::clip;
        let start = self.chat_start.min(self.history.len());
        let turns = &self.history[start..];
        // Older builds sometimes got stuck repeating one answer to different
        // questions. Leave the transcript intact but do not prime a new loop.
        let after_loop = turns
            .windows(2)
            .rposition(|pair| same_answer(&pair[0].answer, &pair[1].answer))
            .map_or(0, |i| i + 2);
        turns[after_loop.max(turns.len().saturating_sub(3))..]
            .iter()
            .map(|d| Dialogue {
                request: clip(&d.request, 180),
                answer: clip(&d.answer, 320),
            })
            .collect()
    }
    pub fn remember_turn(&mut self, turn: Dialogue) {
        self.chat_start = self.chat_start.min(self.history.len());
        self.history.push(turn);
        if self.history.len() > 16 {
            let drop = self.history.len() - 16;
            self.history.drain(..drop);
            self.chat_start = self.chat_start.saturating_sub(drop);
        }
    }
}

pub(crate) fn same_answer(a: &str, b: &str) -> bool {
    let words = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let a = words(a);
    !a.is_empty() && a == words(b)
}

pub struct Store {
    pub dir: PathBuf,
    pub data: Profile,
    _lock: File,
}

pub fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        let mut create = fs::DirBuilder::new();
        create.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            create.mode(0o700);
        }
        create.create(path)?;
    }
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err("Expected a real profile directory".into());
    }
    Ok(())
}
pub fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.partial", std::process::id()));
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut f = open.open(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(content)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        if let Some(p) = path.parent() {
            File::open(p)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        private_dir(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("active.lock"))?;
        lock.try_lock()
            .map_err(|_| "This BurnOS profile is already in use")?;
        let path = dir.join("profile.json");
        let mut data: Profile = match File::open(&path) {
            Ok(file) => serde_json::from_reader(file.take(8 * 1024 * 1024))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Profile::default(),
            Err(e) => return Err(e.into()),
        };
        if data.version != 1 {
            return Err("Unsupported profile version. Open with its original version.".into());
        }
        data.volume = data.volume.min(100);
        data.size = data.size.clamp(140, 320);
        // Early 2.0 profiles stored amplitude. Only those profiles need
        // converting to probability, original speaker IDs and a longer pause.
        if data.threshold < 0.35 {
            if data.pause_ms == 300 {
                data.pause_ms = 700;
            }
            data.threshold = if (data.threshold - 0.012).abs() < 0.00001 {
                0.40
            } else {
                (0.34 + data.threshold * 10.).clamp(0.35, 0.85)
            };
            data.voice = match data.voice.as_str() {
                "kal16" => "am_michael",
                "kal" => "am_adam",
                _ => "af",
            }
            .to_owned();
        }
        data.threshold = data.threshold.clamp(0.35, 0.85);
        data.pause_ms = data.pause_ms.clamp(300, 3000);
        data.speed = data.speed.clamp(70, 150);
        for j in &mut data.jobs {
            if j.status == Status::Running {
                j.status = if j.role == Role::Terminal {
                    Status::Unconfirmed
                } else {
                    Status::Paused
                };
                j.progress = "Interrupted during the last session".into();
            }
        }
        for name in ["workspace", "skills"] {
            private_dir(&dir.join(name))?;
        }
        Ok(Self {
            dir: dir.canonicalize()?,
            _lock: lock,
            data,
        })
    }
    pub fn save(&self) -> Result<()> {
        let bytes = serde_json::to_vec(&self.data)?;
        if bytes.len() > 7 * 1024 * 1024 {
            return Err("Profile is full. Clear old tasks to continue.".into());
        }
        atomic_write(&self.dir.join("profile.json"), &bytes)
    }
    pub fn workspace(&self) -> PathBuf {
        self.dir.join("workspace")
    }
}

#[cfg(test)]
pub(crate) fn fixture() -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "burnos-fixture-{}-{}-{}",
        std::process::id(),
        now(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn excludes_simultaneous_writer_and_wont_clobber_broken_state() {
        let dir = fixture();
        let s = Store::open(&dir).unwrap();
        s.save().unwrap();
        assert!(Store::open(&dir).is_err());
        drop(s);
        fs::write(dir.join("profile.json"), "{broken").unwrap();
        assert!(Store::open(&dir).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("profile.json")).unwrap(),
            "{broken"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
