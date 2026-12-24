//! Explicitly named input stays bound to one foreground application.
//! A destination is never part of the text, nor a reason to switch focus.
use super::{Action, Card, Harness, Reply};
use crate::{
    Result, commands,
    desktop::{Command, Proposal},
    platform::applications::{Outcome, Request, Running},
    tools::normal,
};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Editor {
    TextEdit,
    Notepad,
}
impl Editor {
    fn label(self) -> &'static str {
        match self {
            Self::TextEdit => "TextEdit",
            Self::Notepad => "Notepad",
        }
    }
    fn matches(self, app: &Running) -> bool {
        if app.pid <= 1 || app.born == 0 {
            return false;
        }
        match self {
            Self::TextEdit => app.image == "/System/Applications/TextEdit.app",
            Self::Notepad => {
                let image = app.image.to_ascii_lowercase();
                image.ends_with(r"\windows\system32\notepad.exe")
                    || (image.contains(r"\windowsapps\microsoft.windowsnotepad_")
                        && image.ends_with(r"\notepad\notepad.exe"))
            }
        }
    }
}

fn destination(line: &str, raw: &str) -> Option<(Editor, String)> {
    let plain = commands::lead(line);
    let body = plain
        .strip_prefix("type ")
        .or_else(|| plain.strip_prefix("enter "))?;
    let (text, app_raw) = body
        .rsplit_once(" into ")
        .or_else(|| body.rsplit_once(" in "))?;
    let mut app = app_raw;
    loop {
        if let Some(trimmed) = app
            .strip_suffix(" for me")
            .or_else(|| app.strip_suffix(" please"))
            .or_else(|| app.strip_suffix(" now"))
        {
            app = trimmed;
        } else {
            break;
        }
    }
    let editor = match app {
        "textedit" | "text edit" => Editor::TextEdit,
        "notepad" | "note pad" => Editor::Notepad,
        _ => return None,
    };
    let content = text
        .strip_prefix("the word ")
        .or_else(|| text.strip_prefix("the words "))
        .unwrap_or(text);
    // Match the exact span in the original request. Never lowercase a
    // payload or accidentally type the name prefix / destination.
    let suffix_words = body[text.len()..].split_whitespace().count();
    let mut before = raw.trim_end();
    for _ in 0..suffix_words {
        before = before.rsplit_once(char::is_whitespace)?.0.trim_end();
    }
    // Strip an ASR pause comma right before "in <App>" (e.g. "Type the word test, in TextEdit.").
    let before = before.strip_suffix(',').map_or(before, str::trim_end);
    // Find the shortest whitespace-aligned suffix of `before` whose normalized
    // text matches `content`. This preserves internal punctuation like
    // "hello,world" (1 raw token, 2 normalized words) without losing text.
    let mut starts = vec![0usize];
    for (idx, ch) in before.char_indices() {
        if ch.is_whitespace() {
            let next = idx + ch.len_utf8();
            if next < before.len() && !before[next..].starts_with(char::is_whitespace) {
                starts.push(next);
            }
        }
    }
    let found = starts.into_iter().rev().find_map(|s| {
        let candidate = before[s..].trim();
        (normal(&format!("{candidate} in")).strip_suffix(" in") == Some(content))
            .then_some(candidate)
    });
    let Some(literal) = found else {
        return Some((editor, String::new()));
    };
    let literal = literal
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| literal.strip_prefix('“').and_then(|v| v.strip_suffix('”')))
        .unwrap_or(literal);
    Some((editor, literal.to_string()))
}

impl Harness {
    pub(super) fn input_application(&self) -> Result<Running> {
        let launcher = self
            .desktop
            .launcher
            .ok_or("I couldn't verify the active app. No input sent.")?;
        match launcher(Request::Foreground, &AtomicBool::new(false))? {
            Outcome::Front(app) if app.pid > 1 && app.born != 0 && !app.image.is_empty() => Ok(app),
            _ => Err("I couldn't verify the active app. No input sent.".into()),
        }
    }

    pub(super) fn named_entry(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let Some((editor, value)) = destination(line, raw) else {
            return Ok(None);
        };
        if value.is_empty() || raw.chars().any(char::is_control) {
            return Err("Say the exact text to type and the app name again.".into());
        }
        self.check_agent_text(&value)?;
        if self.desktop.preview_only {
            return Ok(Some(Reply::new(
                Card::Desktop,
                format!("Preview only. Type “{value}” in {}.", editor.label()),
            )));
        }
        let front = self.input_application()?;
        if !editor.matches(&front) {
            return Err(format!(
                "Focus an editable field in {} first. No input sent.",
                editor.label()
            )
            .into());
        }
        let proposal = self.desktop.propose(Command::Type(value))?;
        if proposal.target.pid != front.pid || self.input_application()? != front {
            return Err("The app changed. No input sent.".into());
        }
        let review = format!("{} · {}", editor.label(), proposal.summary());
        Ok(Some(
            self.review(Action::NamedEntry(front, proposal), review),
        ))
    }

    pub(super) fn perform_named_entry(
        &mut self,
        front: Running,
        proposal: Proposal,
    ) -> Result<Reply> {
        if self.input_application()? != front || front.pid != proposal.target.pid {
            return Err("The app changed. No input sent.".into());
        }
        self.dispatch_desktop(proposal, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_exact_named_payload_without_destination() {
        for (spoken, expected) in [
            ("Hey BurnOS, type the word test in TextEdit.", "test"),
            ("Hey Burn OS. Type the word test in text edit.", "test"),
            (
                "Please type the words Alpha BETA into Text Edit please.",
                "Alpha BETA",
            ),
            ("Type \"Hey, World!\" into Notepad.", "Hey, World!"),
            ("Could you enter Hi there in Note Pad?", "Hi there"),
            ("Type Hello! into TextEdit.", "Hello!"),
            ("Type where are you? in TextEdit.", "where are you?"),
            ("Type the word test in TextEdit for me.", "test"),
            ("Type the word test in TextEdit now.", "test"),
            ("Type the word test, in TextEdit.", "test"),
            ("Type hello,world in TextEdit.", "hello,world"),
        ] {
            let normalized = normal(spoken);
            let line = commands::address(&normalized, None).unwrap_or(&normalized);
            assert_eq!(destination(line, spoken).unwrap().1, expected, "{spoken}");
        }
        for s in [
            "dont type test in textedit",
            "how do i type test into notepad",
            "i use textedit",
        ] {
            assert!(destination(s, s).is_none());
        }
    }
}
