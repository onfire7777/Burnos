//! System-owned application identities and typed HTTPS visits are separate
//! requests. Neither accepts a shell command or a command-line argument.
use crate::{Result, tools::normal};
use std::sync::atomic::{AtomicBool, Ordering};

mod running;
pub(crate) use running::Running;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod windows;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct App {
    pub label: String,
    pub key: String,
}

pub(crate) enum Request {
    Foreground,
    PrepareClose {
        wanted: String,
        reference: Option<Running>,
    },
    #[allow(dead_code)]
    CloseNamed {
        wanted: String,
        reference: Option<Running>,
    },
    Close(Running),
    Visit(crate::web::Site),
    Open(String),
    Select(App),
    Find(String),
}
pub(crate) enum Outcome {
    Front(Running),
    ReviewClose(Running),
    Closed(String),
    NotRunning(String),
    CloseChoices(Vec<Running>),
    Opened(String, Option<Running>),
    Unconfirmed(String, Option<i32>),
    Choices(Vec<App>),
}
pub(crate) type Launch = fn(Request, &AtomicBool) -> Result<Outcome>;

pub(crate) fn run(request: Request, cancel: &AtomicBool) -> Result<Outcome> {
    let opening = matches!(request, Request::Open(_) | Request::Select(_));
    let outcome = dispatch(request, cancel)?;
    if opening && let Outcome::Opened(label, started) = outcome {
        return running::verify_launch(
            label,
            started,
            cancel,
            || match dispatch(Request::Foreground, cancel) {
                Ok(Outcome::Front(target)) => Some(target),
                _ => None,
            },
            std::thread::sleep,
        );
    }
    Ok(outcome)
}

fn dispatch(request: Request, cancel: &AtomicBool) -> Result<Outcome> {
    #[cfg(target_os = "macos")]
    return mac::run(request, cancel);
    #[cfg(windows)]
    return windows::run(request, cancel);
}

pub(crate) fn name(s: &str) -> String {
    normal(s)
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '.' | '‐' | '‑'))
        .collect()
}

/// Fold unambiguous English spelling equivalences for speech recognition
/// (for example "Groc Bot" <-> "Grok Bot"). Used only for exact full-name
/// phonetic matches when unique across installed apps.
pub(crate) fn phonetic(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        let mapped = match (b, next) {
            (b'c', Some(b'k')) => {
                i += 2;
                b'k'
            }
            (b'p', Some(b'h')) => {
                i += 2;
                b'f'
            }
            (b'c', Some(b'e' | b'i' | b'y')) => {
                i += 1;
                b's'
            }
            (b'c', _) => {
                i += 1;
                b'k'
            }
            (b'q', _) => {
                i += 1;
                b'k'
            }
            _ => {
                i += 1;
                b
            }
        };
        if out.as_bytes().last().copied() != Some(mapped) {
            out.push(mapped as char);
        }
    }
    out
}

pub(super) fn edit_distance_at_most_one(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            if a.len() > b.len() {
                i += 1;
            } else if b.len() > a.len() {
                j += 1;
            } else {
                i += 1;
                j += 1;
            }
        }
    }
    edits + (a.len() - i) + (b.len() - j) <= 1
}

pub(crate) fn canonical_alias(key: &str) -> Option<&'static str> {
    alias(key)
}

pub(crate) fn canonical(key: &str) -> &str {
    alias(key).unwrap_or(key)
}

fn alias(key: &str) -> Option<&'static str> {
    Some(match key {
        "chrome" => "googlechrome",
        "edge" | "msedge" => "microsoftedge",
        "vscode" | "visualcode" | "code" => "visualstudiocode",
        "word" | "winword" => "microsoftword",
        "excel" => "microsoftexcel",
        "powerpoint" | "powerpnt" => "microsoftpowerpoint",
        "teams" | "msteams" => "microsoftteams",
        "zoom" | "zoomworkplace" => "zoomus",
        "outlook" | "olk" => "microsoftoutlook",
        "settingsapp" | "systempreferences" => "systemsettings",
        "applemusic" => "music",
        "texteditor" => "textedit",
        "calc" | "calculatorapp" => "calculator",
        "firefoxbrowser" => "firefox",
        "telegramdesktop" => "telegram",
        "slackdesktop" => "slack",
        "chatgptdesktop" => "chatgpt",
        "brave" => "bravebrowser",
        "iterm" => "iterm2",
        "obs" | "obs64" | "obs32" => "obsstudio",
        "taskmgr" => "taskmanager",
        "mspaint" => "paint",
        "wt" => "windowsterminal",
        "devenv" => "visualstudio",
        "idea64" => "intellijidea",
        "acrobat" | "acrord32" => "adobeacrobat",
        _ => return None,
    })
}

fn safe(label: &str) -> bool {
    let plain = normal(label);
    !plain.is_empty()
        && label.len() <= 110
        && !label.chars().any(char::is_control)
        && !label.contains([
            '/', '\\', ':', '|', ';', '\u{202e}', '\u{202d}', '\u{2066}', '\u{2067}', '\u{2068}',
            '\u{2069}',
        ])
        && !crate::harness::sensitive(label)
        && !plain.split_whitespace().any(|s| {
            matches!(
                s,
                "uninstall" | "uninstaller" | "remove" | "setup" | "installer"
            )
        })
        && !matches!(name(label).as_str(), "burnos" | "burnos2")
}

/// Return an OS-owned target only on an exact name or a new spoken choice.
/// Partial matches are displayed, never opened automatically.
pub(crate) fn resolve<T>(
    request: Request,
    mut list: Vec<(App, T)>,
    cancel: &AtomicBool,
    launch: impl FnOnce(T) -> Result<Option<Running>>,
) -> Result<Outcome> {
    list.retain(|(app, _)| safe(&app.label));
    list.sort_by_cached_key(|(app, _)| (name(&app.label), app.key.clone()));
    list.dedup_by(|a, b| a.0 == b.0);
    let requested = match &request {
        Request::Find(q) | Request::Open(q) => name(q),
        Request::Select(app) => name(&app.label),
        _ => return Err("This request cannot select an app.".into()),
    };
    let mut exact = None;
    if !matches!(request, Request::Find(_)) {
        let lookup = |wanted: &str| -> Result<Option<usize>> {
            let mut found = list
                .iter()
                .enumerate()
                .filter(|(_, (app, _))| match &request {
                    Request::Select(prior) => prior == app,
                    _ => name(&app.label) == wanted,
                });
            let first = found.next().map(|(i, _)| i);
            if found.next().is_some() {
                return Err("Several installed apps share that name. I didn't choose one.".into());
            }
            Ok(first)
        };
        exact = lookup(&requested)?;
        if exact.is_none() && matches!(request, Request::Select(_)) {
            return Err("The application changed. Please ask for it by name again.".into());
        }
        if exact.is_none()
            && let Some(known) = alias(&requested)
        {
            exact = lookup(known)?;
        }
        if exact.is_none() && !matches!(request, Request::Select(_)) {
            let wanted_canon = canonical(&requested);
            let mut canon_matches = list
                .iter()
                .enumerate()
                .filter(|(_, (app, _))| canonical(&name(&app.label)) == wanted_canon);
            if let Some((first, _)) = canon_matches.next()
                && canon_matches.next().is_none()
            {
                exact = Some(first);
            }
        }
        if exact.is_none() && !matches!(request, Request::Select(_)) && requested.len() >= 4 {
            let wanted_sound = phonetic(&requested);
            let mut sound_matches = list
                .iter()
                .enumerate()
                .filter(|(_, (app, _))| phonetic(&name(&app.label)) == wanted_sound);
            if let Some((first, _)) = sound_matches.next()
                && sound_matches.next().is_none()
            {
                exact = Some(first);
            }
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    if let Some(i) = exact {
        let (app, target) = list.swap_remove(i);
        let activated = launch(target)?;
        return Ok(Outcome::Opened(app.label, activated));
    }
    let mut choices = list
        .iter()
        .map(|(app, _)| app)
        .filter(|app| name(&app.label).contains(&requested))
        .cloned()
        .collect::<Vec<_>>();
    if choices.is_empty() && requested.len() >= 5 {
        let wanted_sound = phonetic(&requested);
        choices = list
            .into_iter()
            .map(|(app, _)| app)
            .filter(|app| {
                let candidate = name(&app.label);
                phonetic(&candidate) == wanted_sound
                    || edit_distance_at_most_one(&candidate, &requested)
            })
            .collect();
    }
    if choices.is_empty() {
        return Err("I couldn't find that installed app. Try another name.".into());
    }
    Ok(Outcome::Choices(choices))
}
