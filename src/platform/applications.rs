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

fn name(s: &str) -> String {
    normal(s)
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '.' | '‐' | '‑'))
        .collect()
}

fn alias(key: &str) -> Option<&'static str> {
    Some(match key {
        "chrome" => "googlechrome",
        "edge" => "microsoftedge",
        "vscode" | "visualcode" => "visualstudiocode",
        "word" => "microsoftword",
        "excel" => "microsoftexcel",
        "powerpoint" => "microsoftpowerpoint",
        "teams" => "microsoftteams",
        "zoom" => "zoomus",
        "outlook" => "microsoftoutlook",
        "settingsapp" => "systemsettings",
        "firefoxbrowser" => "firefox",
        "telegramdesktop" => "telegram",
        "slackdesktop" => "slack",
        "chatgptdesktop" => "chatgpt",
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
    }
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    if let Some(i) = exact {
        let (app, target) = list.swap_remove(i);
        let activated = launch(target)?;
        return Ok(Outcome::Opened(app.label, activated));
    }
    let choices = list
        .into_iter()
        .map(|(app, _)| app)
        .filter(|app| name(&app.label).contains(&requested))
        .collect::<Vec<_>>();
    if choices.is_empty() {
        return Err("I couldn't find that installed app. Try another name.".into());
    }
    Ok(Outcome::Choices(choices))
}
