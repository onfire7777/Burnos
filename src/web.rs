//! A browser destination is constructed here, never from a generic URL,
//! shell command, model answer, page title or accessibility label.
mod reader;
use crate::Result;
pub(crate) use reader::{Page, PageUrl, flagged, live};
use serde::{Deserialize, Serialize};
use std::fmt::Write;

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Engine {
    #[default]
    DuckDuckGo,
    Google,
    Bing,
    Brave,
    YouTube,
    Maps,
    GitHub,
    Wikipedia,
    Reddit,
}

impl Engine {
    pub fn named(s: &str) -> Option<Self> {
        Some(match s {
            "duckduckgo" | "duck duck go" => Self::DuckDuckGo,
            "google" => Self::Google,
            "bing" => Self::Bing,
            "brave search" | "brave" => Self::Brave,
            "youtube" | "you tube" => Self::YouTube,
            "google maps" | "maps" => Self::Maps,
            "github" | "git hub" => Self::GitHub,
            "wikipedia" => Self::Wikipedia,
            "reddit" => Self::Reddit,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Google => "Google",
            Self::Bing => "Bing",
            Self::Brave => "Brave Search",
            Self::YouTube => "YouTube",
            Self::Maps => "Google Maps",
            Self::GitHub => "GitHub",
            Self::Wikipedia => "Wikipedia",
            Self::Reddit => "Reddit",
        }
    }
    fn target(self) -> (&'static str, &'static str) {
        match self {
            Self::DuckDuckGo => ("duckduckgo.com", "/?q="),
            Self::Google => ("www.google.com", "/search?q="),
            Self::Bing => ("www.bing.com", "/search?q="),
            Self::Brave => ("search.brave.com", "/search?q="),
            Self::YouTube => ("www.youtube.com", "/results?search_query="),
            Self::Maps => ("www.google.com", "/maps/search/?api=1&query="),
            Self::GitHub => ("github.com", "/search?q="),
            Self::Wikipedia => ("en.wikipedia.org", "/w/index.php?search="),
            Self::Reddit => ("www.reddit.com", "/search/?q="),
        }
    }
    pub fn general(self) -> bool {
        matches!(
            self,
            Self::DuckDuckGo | Self::Google | Self::Bing | Self::Brave
        )
    }
}

/// Only direct user requests for the specified search provider are eligible
/// for one-step dispatch. The default is to show each query before sending.
#[derive(Default, Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Preferences {
    pub engine: Engine,
    pub quick: Option<Engine>,
}

pub(crate) fn encode(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for b in query.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}

const LOCAL_FILE_EXTENSIONS: &[&str] = &[
    "md", "txt", "rs", "toml", "json", "yaml", "yml", "py", "js", "ts", "css", "html", "xml",
    "csv", "log", "sh", "c", "h", "cpp", "go", "java", "docx", "xlsx", "pptx", "pdf", "png",
    "jpg", "wav", "mp3", "zip",
];

pub(crate) fn looks_like_local_file(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return false;
    }
    let without_trailing_slash = lower.strip_suffix('/').unwrap_or(&lower);
    if lower.starts_with("./")
        || lower.starts_with("../")
        || lower.starts_with('/')
        || lower.contains('\\')
        || lower.contains(" slash ")
        || without_trailing_slash.contains('/')
    {
        return true;
    }
    let normalized = without_trailing_slash
        .replace(" dot ", ".")
        .replace(" dash ", "-");
    if let Some((_, ext)) = normalized.rsplit_once('.')
        && LOCAL_FILE_EXTENSIONS.contains(&ext)
    {
        return true;
    }
    false
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct Site {
    url: String,
    label: String,
    review: Option<String>,
}
impl Site {
    pub fn from_reader(page: &PageUrl) -> Self {
        Self {
            url: page.url(),
            label: page.host().to_owned(),
            review: None,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn review(&self) -> Option<&str> {
        self.review.as_deref()
    }

    pub fn search(engine: Engine, query: &str, quick: Option<Engine>) -> Result<Self> {
        let q = query.trim().trim_end_matches(['.', '!', '?', ',']).trim();
        if q.is_empty() || q.len() > 500 || q.chars().any(|c| c.is_control() ||
            matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}'))
        {
            return Err("Use a short search without hidden characters.".into());
        }
        let (host, path) = engine.target();
        Ok(Self {
            url: format!("https://{host}{path}{}", encode(q)),
            label: format!("{} search", engine.name()),
            review: (quick != Some(engine)).then(|| {
                format!(
                    "Search {} in your browser? Send “{q}” to {host}.",
                    engine.name()
                )
            }),
        })
    }

    pub fn home(s: &str, explicit_web: bool) -> Result<Option<Self>> {
        let s = s.strip_prefix("the ").unwrap_or(s);
        let fixed = match s {
            "google drive" => Some(("Google Drive", "drive.google.com")),
            "google docs" => Some(("Google Docs", "docs.google.com")),
            "google sheets" => Some(("Google Sheets", "sheets.google.com")),
            "google calendar" => Some(("Google Calendar", "calendar.google.com")),
            "google mail" | "gmail" | "g mail" => Some(("Gmail", "mail.google.com")),
            "google maps" => Some(("Google Maps", "maps.google.com")),
            "chatgpt" | "chat gpt" if explicit_web => Some(("ChatGPT", "chatgpt.com")),
            "discord" if explicit_web => Some(("Discord", "discord.com")),
            "maps" | "brave" if !explicit_web => None, // prefer native apps
            _ => Engine::named(s).map(|e| (e.name(), e.target().0)),
        };
        if let Some((label, host)) = fixed {
            return Ok(Some(Self {
                url: format!("https://{host}/"),
                label: label.into(),
                review: None,
            }));
        }
        if !explicit_web {
            let lower = s.to_ascii_lowercase();
            if (!lower.contains('.') && !lower.contains(" dot ")) || looks_like_local_file(s) {
                return Ok(None);
            }
            let probe = lower
                .strip_prefix("https://")
                .unwrap_or(&lower)
                .replace(" dot ", ".")
                .replace(" dash ", "-");
            if probe.contains(' ') {
                return Ok(None);
            }
        }
        let name = s
            .strip_prefix("https://")
            .unwrap_or(s)
            .replace(" dot ", ".")
            .replace(" dash ", "-");
        let name = name.strip_suffix('/').unwrap_or(&name);
        let valid = name.len() <= 253
            && name.contains('.')
            && name.split('.').all(|part| {
                !part.is_empty()
                    && part.len() <= 63
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && !part.starts_with("xn--")
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        let tld = name.rsplit('.').next().unwrap_or_default();
        if !valid
            || tld.len() < 2
            || !tld.bytes().all(|b| b.is_ascii_alphabetic())
            || matches!(
                tld,
                "local"
                    | "internal"
                    | "localhost"
                    | "home"
                    | "lan"
                    | "onion"
                    | "arpa"
                    | "invalid"
                    | "test"
            )
        {
            return Err("Say just the website name, like example dot com. Leave out paths, ports and sign-in details.".into());
        }
        Ok(Some(Self {
            url: format!("https://{name}/"),
            label: name.to_owned(),
            review: Some(format!("Open https://{name}/ in your browser?")),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_explicit_site_home_never_hijacks_local_files_or_relative_paths() -> Result<()> {
        for ext in LOCAL_FILE_EXTENSIONS {
            let file = format!("notes.{ext}");
            assert_eq!(Site::home(&file, false)?, None, "{file}");
            let spoken = format!("notes dot {ext}");
            assert_eq!(Site::home(&spoken, false)?, None, "{spoken}");
        }
        for local in [
            "notes.md",
            "Cargo.toml",
            "README.MD",
            "readme dot md",
            "src/lib.rs",
            "./notes.com",
            "../notes.org",
            "docs/guide.pdf",
            "docs/example.com",
            "src\\lib.rs",
            "src slash lib dot rs",
            "the readme.md file",
        ] {
            assert_eq!(Site::home(local, false)?, None, "{local}");
        }
        // Explicit web requests still allow ccTLDs like .rs or .md.
        assert_eq!(
            Site::home("docs.rs", true)?.unwrap().url(),
            "https://docs.rs/"
        );
        assert_eq!(
            Site::home("news.md", true)?.unwrap().url(),
            "https://news.md/"
        );
        // Legitimate domains still work without explicit_web.
        assert_eq!(
            Site::home("example.com", false)?.unwrap().url(),
            "https://example.com/"
        );
        assert_eq!(
            Site::home("example dot org", false)?.unwrap().url(),
            "https://example.org/"
        );
        Ok(())
    }
}
