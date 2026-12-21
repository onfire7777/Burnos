//! Directory enumeration is a foreground request on a background worker.
//! Only folder names on the requested level are read. The four visible
//! selections hold their own handles until another page replaces them.
use super::*;
use crate::platform::folders::{self, Place};
use std::fs;

const CHECK: usize = 4096;
const SHOW: usize = 400;
pub(super) const SIZE: usize = 4;

#[derive(Debug, Clone)]
pub(super) struct Location {
    base: OpenFolder,
    pub current: OpenFolder,
    filter: String,
    pub offset: usize,
}

pub(super) enum Start {
    Known(Place),
    Project(OpenFolder),
    Page(Location),
}

impl Start {
    pub fn scan(self, profile: &Path, cancel: &AtomicBool) -> Result<Page> {
        let at = match self {
            Start::Known(place) => Location::new(OpenFolder::open(&folders::known(place)?)?),
            Start::Project(project) => Location::new(project),
            Start::Page(location) => location,
        };
        at.current.verify()?;
        at.base.verify()?;
        let root = &at.current.folder.path;
        if !root.starts_with(&at.base.folder.path) || root.components().count() > 64 {
            return Err("Choose a folder inside the location you opened.".into());
        }
        let allowed = profile.join("workspace");
        if root.starts_with(profile) && !root.starts_with(&allowed) {
            return Err("The app profile stays private.".into());
        }
        let mut names = Vec::new();
        let mut limited = false;
        for (i, entry) in fs::read_dir(root)
            .map_err(|_| "Cannot browse that location. Check folder access and try again.")?
            .enumerate()
        {
            if cancel.load(Ordering::Acquire) {
                return Err("Dismissed.".into());
            }
            if i >= CHECK {
                limited = true;
                break;
            }
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if tools::check_component(name.as_ref()).is_err()
                || name.len() > 160
                || name.contains([
                    '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}',
                    '\u{2067}', '\u{2068}', '\u{2069}',
                ])
                || sensitive(&normal(&name))
                || !entry.file_type().is_ok_and(|t| t.is_dir())
            {
                continue;
            }
            let key = key(&name);
            if key.is_empty() || !key.contains(&at.filter) {
                continue;
            }
            let path = entry.path();
            if profile.starts_with(&path)
                || !fs::symlink_metadata(&path).is_ok_and(|m| folders::ordinary_dir(&m))
            {
                continue;
            }
            names.push((key, path));
            if names.len() >= SHOW {
                limited = true;
                break;
            }
        }
        names.sort_unstable();
        let count = names.len();
        if at.offset > 0 && at.offset >= count {
            return Err("No more folders here. Say previous folders or browse again.".into());
        }
        let mut options = Vec::new();
        for (_, path) in names.into_iter().skip(at.offset).take(SIZE) {
            if cancel.load(Ordering::Acquire) {
                return Err("Dismissed.".into());
            }
            let Ok(handle) = OpenFolder::open(&path) else {
                // Preserve all visible numbers even when one neighbor denies access.
                options.push(None);
                continue;
            };
            if handle.folder.path.parent() != Some(root) {
                return Err("That folder changed. Browse again.".into());
            }
            options.push(Some(handle));
        }
        at.current.verify()?;
        Ok(Page {
            at,
            options,
            count,
            limited,
        })
    }
}

impl Location {
    fn new(root: OpenFolder) -> Self {
        Self {
            base: root.clone(),
            current: root,
            filter: String::new(),
            offset: 0,
        }
    }

    pub fn up(&self) -> Result<Self> {
        let here = &self.current.folder.path;
        if here == &self.base.folder.path {
            return Err("You are at the first folder. Say browse home to change locations.".into());
        }
        self.current.verify()?;
        self.child(OpenFolder::open(here.parent().ok_or("No parent folder.")?)?)
    }

    pub fn child(&self, current: OpenFolder) -> Result<Self> {
        if !current.folder.path.starts_with(&self.base.folder.path) {
            return Err("Choose a folder inside this location.".into());
        }
        Ok(Self {
            base: self.base.clone(),
            current,
            filter: String::new(),
            offset: 0,
        })
    }

    pub fn filter(&self, query: &str) -> Result<Self> {
        let s = key(query);
        if s.is_empty() && !query.is_empty() {
            return Err("Say a few letters of the name.".into());
        }
        Ok(Self {
            filter: s,
            offset: 0,
            ..self.clone()
        })
    }
}

pub(super) fn key(name: &str) -> String {
    normal(name)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

pub(super) struct Page {
    pub at: Location,
    options: Vec<Option<OpenFolder>>,
    count: usize,
    limited: bool,
}

impl Page {
    pub fn get(&self, n: &str) -> Result<OpenFolder> {
        let index = position(n, self.at.offset)?;
        self.options
            .get(index)
            .ok_or("Choose a number from this page.")?
            .clone()
            .ok_or("That folder is unavailable. Try another number or check access.".into())
    }
    pub fn step(&self, next: bool) -> Result<Location> {
        let offset = if next {
            if self.at.offset + SIZE >= self.count {
                return Err("This is the last page. Try filter folders for and a name.".into());
            }
            self.at.offset + SIZE
        } else {
            self.at.offset.saturating_sub(SIZE)
        };
        Ok(Location {
            offset,
            ..self.at.clone()
        })
    }
    pub fn show(&self) -> Reply {
        let names = self
            .options
            .iter()
            .map(|d| {
                d.as_ref()
                    .map(|x| x.folder.label())
                    .unwrap_or_else(|| "Unavailable".into())
            })
            .collect();
        let first = self.at.offset + 1;
        let title = if self.limited {
            "Folders · partial list"
        } else {
            "Folders"
        };
        let here = if self.at.filter.is_empty() {
            self.at.current.folder.label()
        } else {
            format!("{} · {}", self.at.current.folder.label(), self.at.filter)
        };
        let available = self
            .options
            .iter()
            .position(Option::is_some)
            .map(|i| first + i);
        let hint = if self.count == 0 {
            "Say “Use this folder” or “Go up one folder”".to_owned()
        } else if let Some(n) = available {
            if self.at.offset + SIZE < self.count {
                format!("Say “Use folder {n}” or “More folders”")
            } else {
                format!("Say “Open folder {n}” or “Use folder {n}”")
            }
        } else if self.at.offset + SIZE < self.count {
            "Say “More folders”".into()
        } else {
            "Check folder access or say “Browse Home”".into()
        };
        folder_list(FolderPage {
            title,
            location: here,
            first,
            total: self.count,
            names,
            hint,
        })
    }
}
