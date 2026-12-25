//! Controls come from a single request to the local desktop backend. The
//! display and approval verbs are fixed. A label is always treated as data.
use super::*;
mod observe;
mod selection;
use crate::desktop::{Command, Controls, Resolution};
pub(super) use observe::{Inspect, Observation, split};

pub(super) fn display(page: Controls) -> Reply {
    let mut reply = Reply::new(Card::Desktop, page.spoken());
    reply.view = View::Controls(page);
    reply
}

impl Harness {
    pub(super) fn control_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let (plain, inspect) = split(commands::polite(line));
        if let Some(reply) = self.selection_command(plain, raw)? {
            return Ok(Some(reply));
        }
        if let Some(r) = self.grid_command(plain, inspect.clone())? {
            return Ok(Some(r));
        }
        if matches!(
            plain,
            "show fields"
                | "show text fields"
                | "show me the text fields"
                | "list fields"
                | "where can i type"
                | "show editable fields"
                | "number the text fields"
        ) {
            self.stop_chat()?;
            return self.desktop.fields("").map(display).map(Some);
        }
        if let Some(query) = suffix(
            plain,
            &[
                "find fields for ",
                "show fields for ",
                "find text fields for ",
            ],
        ) {
            self.stop_chat()?;
            return self.desktop.fields(query).map(display).map(Some);
        }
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
                | "more fields"
                | "next fields"
                | "previous fields"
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
            let cmd = Command::parse(plain, raw)
                .or_else(|| capabilities::parse_deep_key_chord(plain));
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
            return Ok(Some(self.review_desktop(proposal, inspect)));
        }
        self.dispatch_desktop(proposal, inspect).map(Some)
    }
}

fn grid_number(s: &str) -> Result<usize> {
    let n = match s {
        "top left" | "upper left" => 1,
        "top" | "top middle" | "top center" | "too" | "to" => 2,
        "top right" | "upper right" => 3,
        "middle left" | "left" | "for" => 4,
        "center" | "centre" | "middle" => 5,
        "middle right" | "right" => 6,
        "bottom left" | "lower left" => 7,
        "bottom" | "bottom middle" | "bottom center" | "ate" => 8,
        "bottom right" | "lower right" => 9,
        _ => number(s)
            .filter(|n| (1..=9).contains(n))
            .ok_or("Say a square from one to nine.")? as usize,
    };
    Ok(n)
}
impl Harness {
    fn grid_command(&mut self, s: &str, inspect: Option<Inspect>) -> Result<Option<Reply>> {
        use crate::desktop::Button;
        let display = |grid: crate::desktop::Grid| {
            let mut r = Reply::new(
                Card::Desktop,
                if grid.depth == 1 {
                    "Window grid. Say zoom into five, click square two, or hide grid.".to_owned()
                } else {
                    format!(
                        "Level {}. Say zoom into a number, click a square, or grid back.",
                        grid.depth
                    )
                },
            );
            r.view = View::Grid(grid);
            r
        };
        if matches!(
            s,
            "hide grid" | "hide the grid" | "clear grid" | "cancel grid" | "exit grid"
        ) {
            self.desktop.hide_grid();
            return Ok(Some(Reply::silent(Card::Desktop, "Grid closed.")));
        }
        if matches!(
            s,
            "show grid"
                | "show the grid"
                | "mouse grid"
                | "open grid"
                | "show mouse grid"
                | "reset grid"
                | "show the mouse grid"
                | "number the screen"
        ) {
            return self.desktop.show_grid().map(display).map(Some);
        }
        if matches!(
            s,
            "grid back" | "zoom out one level" | "back one grid level"
        ) {
            return self.desktop.navigate_grid(None).map(display).map(Some);
        }
        let active = self.desktop.has_grid();
        if let Some(n) = suffix(
            s,
            &[
                "zoom into square ",
                "zoom in on square ",
                "zoom to square ",
                "grid square ",
                "grid ",
            ],
        )
        .or_else(|| {
            if active {
                suffix(
                    s,
                    &["zoom into ", "zoom in on ", "zoom to ", "square ", "cell "],
                )
                .or_else(|| number(s).map(|_| s))
            } else {
                None
            }
        }) {
            return self
                .desktop
                .navigate_grid(Some(grid_number(n)?))
                .map(display)
                .map(Some);
        }
        for (verb, button) in [
            ("click ", Button::Left),
            ("right click ", Button::Right),
            ("right-click ", Button::Right),
            ("double click ", Button::Double),
            ("double-click ", Button::Double),
        ] {
            if let Some(place) = s.strip_prefix(verb)
                && let Some(square) = suffix(
                    place,
                    &["grid square ", "on square ", "square ", "grid ", "cell "],
                )
                .or_else(|| (active && grid_number(place).is_ok()).then_some(place))
            {
                let proposal = self.desktop.grid_click(grid_number(square)?, button)?;
                let msg = proposal.summary();
                if self.desktop.preview_only {
                    return Ok(Some(Reply::new(
                        Card::Desktop,
                        format!("Preview only. {msg}"),
                    )));
                }
                return Ok(Some(self.review_desktop(proposal, inspect)));
            }
        }
        Ok(None)
    }
}
