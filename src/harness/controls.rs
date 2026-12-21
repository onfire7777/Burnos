//! Controls come from a single request to the local desktop backend. The
//! display and approval verbs are fixed. A label is always treated as data.
use super::*;
use crate::desktop::{Command, Controls, Resolution};

pub(super) fn display(page: Controls) -> Reply {
    let mut reply = Reply::new(Card::Desktop, page.spoken());
    reply.view = View::Controls(page);
    reply
}

impl Harness {
    pub(super) fn control_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let plain = commands::polite(line);
        if matches!(
            plain,
            "show controls"
                | "show the controls"
                | "show buttons"
                | "list the controls"
                | "list controls"
                | "show numbered controls"
                | "what can i click"
                | "what can i click on"
                | "show screen controls"
                | "number the controls"
                | "number the buttons"
                | "highlight the buttons"
                | "show me what i can click"
                | "label the buttons"
                | "show numbers"
        ) {
            self.stop_chat()?;
            return self.desktop.controls("").map(display).map(Some);
        }
        if let Some(query) = suffix(
            plain,
            &[
                "find controls for ",
                "show controls for ",
                "show buttons for ",
                "find button ",
                "find the button ",
                "find controls called ",
                "show me the button called ",
                "point to the ",
                "point at the ",
                "point to ",
                "highlight the ",
                "highlight ",
                "where is the button called ",
                "show me where to click for ",
            ],
        ) {
            self.stop_chat()?;
            return self.desktop.controls(query).map(display).map(Some);
        }
        if matches!(
            plain,
            "next controls"
                | "more controls"
                | "show more controls"
                | "previous controls"
                | "previous buttons"
                | "next buttons"
                | "more buttons"
        ) {
            return self
                .desktop
                .page(!plain.starts_with("previous"))
                .map(display)
                .map(Some);
        }
        if matches!(
            plain,
            "what is on screen"
                | "whats on screen"
                | "what is on my screen"
                | "whats on my screen"
                | "read the screen"
                | "what app is open"
        ) {
            self.stop_chat()?;
            return Ok(Some(Reply::new(Card::Desktop, self.desktop.describe()?)));
        }
        let proposal = if let Some(request) = suffix(
            plain,
            &[
                "click control ",
                "click on control ",
                "choose control ",
                "click number ",
                "click button number ",
                "choose number ",
                "select control ",
            ],
        ) {
            self.stop_chat()?;
            self.desktop.choose(request.trim_start_matches("number "))?
        } else {
            // A 'type' request must keep the user's literal suffix.
            let cmd = Command::parse(line, raw).or_else(|| {
                plain
                    .starts_with("click ")
                    .then(|| Command::parse(plain, raw))
                    .flatten()
            });
            let Some(cmd) = cmd else { return Ok(None) };
            self.stop_chat()?;
            match self.desktop.resolve(cmd)? {
                Resolution::Choose(choices) => return Ok(Some(display(choices))),
                Resolution::Action(p) => p,
            }
        };
        if self.desktop.preview_only {
            return Ok(Some(Reply::new(
                Card::Desktop,
                format!("Preview only. {}", proposal.summary()),
            )));
        }
        if proposal.needs_review() {
            let msg = proposal.summary();
            return Ok(Some(self.review(Action::Desktop(proposal), msg)));
        }
        Ok(Some(Reply::new(
            Card::Desktop,
            self.desktop.perform(&proposal)?,
        )))
    }
}
