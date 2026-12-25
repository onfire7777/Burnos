//! Keep the target stable from proposal to dispatch. Only this layer can grant input.
use crate::{Result, tools::clip};
pub mod calculator;
mod controls;
pub mod deep_use;
mod grid;
pub(crate) mod shortcut;
pub use controls::{Controls, Resolution};
pub use grid::{Button, Grid, Point};
pub use shortcut::Shortcut;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub pid: i32,
    pub window: String,
    pub focus: String,
    pub editable: bool,
    pub secure: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Shortcut(Shortcut),
    Scroll(i32),
    SwitchTab(bool),
    Zoom(bool),
    Type(String),
    Press(String),
    KeyChord(deep_use::KeyChord),
    Click(String),
    FocusField(String),
    Point(Point),
}
impl Command {
    pub fn parse(s: &str, raw: &str) -> Option<Self> {
        if let Some(shortcut) = Shortcut::parse(s) {
            return Some(Self::Shortcut(shortcut));
        }
        if let Some(field) = field_request(s) {
            return Some(Self::FocusField(field.to_owned()));
        }
        Some(match s {
            "scroll up" => Self::Scroll(5),
            "scroll down" => Self::Scroll(-5),
            "next tab" | "switch to the next tab" => Self::SwitchTab(true),
            "previous tab" => Self::SwitchTab(false),
            "zoom in" => Self::Zoom(true),
            "zoom out" => Self::Zoom(false),
            _ if s.starts_with("click ") => {
                Self::Click(s[6..].trim_start_matches("on ").to_string())
            }
            _ if s.starts_with("type ") => Self::Type(
                raw.to_ascii_lowercase()
                    .find("type ")
                    .map(|i| raw[i + 5..].trim())
                    .unwrap_or(&s[5..])
                    .into(),
            ),
            _ if s.starts_with("press ")
                && matches!(
                    &s[6..],
                    "enter"
                        | "return"
                        | "tab"
                        | "escape"
                        | "up"
                        | "down"
                        | "left"
                        | "right"
                        | "space"
                        | "backspace"
                        | "delete"
                        | "home"
                        | "end"
                        | "page up"
                        | "page down"
                ) =>
            {
                Self::Press(s[6..].into())
            }
            _ => return None,
        })
    }
}
fn field_request(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("focus ")?.trim_start_matches("the ");
    let name = rest
        .strip_prefix("text field ")
        .or_else(|| rest.strip_prefix("field "))
        .map(|s| s.strip_prefix("called ").unwrap_or(s))
        .or_else(|| rest.strip_suffix(" text field"))
        .or_else(|| rest.strip_suffix(" field"))?;
    (!name.trim().is_empty()).then_some(name)
}

#[derive(Debug, Clone)]
pub struct Proposal {
    pub target: Target,
    pub command: Command,
    selected: Option<controls::Selection>,
    pub(crate) observed_labels: Option<Vec<String>>,
    generation: u64,
}
impl Proposal {
    /// Zero-based position in the complete native discovery. This is never
    /// parsed from a model or interpreted as an on-screen coordinate.
    pub fn selected_index(&self) -> Option<usize> {
        self.selected.as_ref().map(|s| s.index)
    }
    pub fn needs_review(&self) -> bool {
        !matches!(
            self.command,
            Command::Scroll(_)
                | Command::SwitchTab(_)
                | Command::Zoom(_)
                | Command::Shortcut(Shortcut::Find | Shortcut::NewTab)
        )
    }
    pub fn summary(&self) -> String {
        let verb = match &self.command {
            Command::Type(t) => format!("Type “{t}”"),
            Command::FocusField(t) => {
                if let Some(s) = &self.selected {
                    format!("Focus field {}, “{}”", s.number, s.label)
                } else {
                    format!("Focus the “{t}” field")
                }
            }
            Command::Click(t) => {
                if let Some(s) = &self.selected {
                    let specific = if s.count > 1 {
                        format!(", match {} of {}", s.occurrence, s.count)
                    } else {
                        String::new()
                    };
                    format!("Click control {}, “{}”{}", s.number, s.label, specific)
                } else {
                    format!("Click “{t}”")
                }
            }
            Command::Shortcut(s) => s.review().to_owned(),
            Command::Press(t) => format!("Press {t}"),
            Command::KeyChord(chord) => format!("Press {}", chord.display_label()),
            Command::Point(p) => format!(
                "{} the center of square {} at {}, {}",
                p.button.verb(),
                p.cell,
                p.x,
                p.y
            ),
            x => format!("{x:?}"),
        };
        format!("{verb} in “{}”?", self.target.window)
    }
}
/// Screen coordinates are for annotations only. Input always targets a native element.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
impl Bounds {
    pub fn checked(x: i32, y: i32, w: i32, h: i32) -> Option<Self> {
        if x.unsigned_abs() > 131072
            || y.unsigned_abs() > 131072
            || !(1..=32768).contains(&w)
            || !(1..=32768).contains(&h)
        {
            return None;
        }
        Some(Self { x, y, w, h })
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Marker {
    pub pid: i32,
    pub number: usize,
    pub bounds: Bounds,
}
pub(crate) const SELECTION_MAX: usize = 2048;
pub(crate) const SELECT_TEXT: &str =
    "Highlight one short passage in the front app, then say read my selection.";
pub trait Backend {
    fn calculator(&mut self, _step: &calculator::Step) -> Result<calculator::Progress> {
        Err("Calculator controls aren’t available here. No input sent.".into())
    }
    fn browser(&self, _pid: i32) -> bool {
        false
    }
    fn selected_text(&mut self, _target: &Target) -> Result<String> {
        Err(SELECT_TEXT.into())
    }
    fn window_bounds(&mut self, _t: &Target) -> Result<Bounds> {
        Err("This window has no grid available.".into())
    }
    fn pin_point(&mut self, _t: &Target, _point: Point) -> Result<()> {
        Err("Cannot confirm that location.".into())
    }
    fn locations(&mut self, _t: &Target, _indices: &[usize]) -> Result<Vec<Option<Bounds>>> {
        Ok(vec![])
    }
    fn focus(&mut self) -> Result<Target>;
    fn labels(&mut self, t: &Target) -> Result<Vec<String>>;
    /// Only public editor labels. A field's value must never be a fallback name.
    fn fields(&mut self, _target: &Target) -> Result<Vec<String>> {
        Err("This app doesn't expose editable fields.".into())
    }
    /// After invalidating prior proposals, sample an entirely new control tree.
    fn refresh(&mut self, target: &Target) -> Result<Vec<String>> {
        self.labels(target)
    }
    // Return a new binding for exactly the retained public field after
    // focus. Backends that can't prove the identity must not insert text.
    fn focus_for_entry(&mut self, _p: &Proposal) -> Result<Target> {
        Err("This app can't verify the field for typing.".into())
    }
    fn dispatch(&mut self, proposal: &Proposal) -> Result<String>;
    /// Dispatch a platform-normalized key chord (including multi-modifier chords)
    /// to the active, non-protected foreground window.
    fn press_key_chord(&mut self, _chord: &deep_use::KeyChord) -> std::result::Result<(), String> {
        Err("Key chords are not supported by this desktop backend.".into())
    }
}
pub struct Desktop {
    backend: Box<dyn Backend>,
    pub preview_only: bool,
    pub(crate) launcher: Option<crate::platform::applications::Launch>,
    dictation: Option<Target>,
    generation: u64,
    listing: Option<controls::Listing>,
    grid: Option<grid::Navigation>,
}
impl Desktop {
    pub fn new(backend: impl Backend + 'static, preview_only: bool) -> Self {
        Self {
            backend: Box::new(backend),
            preview_only,
            launcher: None,
            dictation: None,
            generation: 0,
            listing: None,
            grid: None,
        }
    }
    pub(crate) fn with_launcher(mut self, launch: crate::platform::applications::Launch) -> Self {
        self.launcher = Some(launch);
        self
    }

    #[doc(hidden)]
    pub fn with_simulated_apps(mut self) -> Self {
        use crate::platform::applications::{App, Outcome, Request, Running, resolve};
        use std::sync::atomic::AtomicBool;

        fn simulated(request: Request, stop: &AtomicBool) -> Result<Outcome> {
            let apps = [
                ("Activity Monitor", 101, "/System/Applications/Utilities/Activity Monitor.app"),
                ("Calculator", 102, "/System/Applications/Calculator.app"),
                ("Notes", 103, "/System/Applications/Notes.app"),
                ("Safari", 104, "/System/Applications/Safari.app"),
                ("Slack", 105, "/Applications/Slack.app"),
                ("Visual Studio Code", 106, "/Applications/Visual Studio Code.app"),
            ];
            let mk_running = |label: &str, pid: i32, image: &str| Running {
                label: label.to_owned(),
                pid,
                born: 500 + pid as u64,
                image: image.to_owned(),
                #[cfg(windows)]
                window: pid as usize,
            };
            let find_running = |wanted: &str, reference: Option<&Running>| {
                if let Some(r) = reference {
                    return Some(r.clone());
                }
                let q = crate::tools::normal(wanted);
                apps.iter()
                    .find(|(label, ..)| {
                        let r = mk_running(label, 1, "");
                        r.matches(&q)
                    })
                    .map(|(label, pid, image)| mk_running(label, *pid, image))
            };
            match request {
                Request::Foreground => Ok(Outcome::Front(mk_running(
                    "Safari",
                    104,
                    "/System/Applications/Safari.app",
                ))),
                Request::PrepareClose { wanted, reference } => {
                    match find_running(&wanted, reference.as_ref()) {
                        Some(target) => Ok(Outcome::ReviewClose(target)),
                        None => Ok(Outcome::NotRunning(wanted)),
                    }
                }
                Request::CloseNamed { wanted, reference } => {
                    match find_running(&wanted, reference.as_ref()) {
                        Some(target) => Ok(Outcome::Closed(target.label)),
                        None => Ok(Outcome::NotRunning(wanted)),
                    }
                }
                Request::Close(target) => Ok(Outcome::Closed(target.label)),
                other => {
                    let catalog = apps
                        .iter()
                        .map(|(label, pid, image)| {
                            (
                                App {
                                    label: (*label).to_owned(),
                                    key: format!("sim-{pid}"),
                                },
                                (*label, *pid, *image),
                            )
                        })
                        .collect();
                    resolve(other, catalog, stop, |(label, pid, image)| {
                        Ok(Some(mk_running(label, pid, image)))
                    })
                }
            }
        }
        self.launcher = Some(simulated);
        self
    }
    pub(crate) fn selected_text(&mut self) -> Result<String> {
        self.invalidate_list();
        let target = self.available()?;
        let text = self.backend.selected_text(&target)?;
        if self.available()? != target {
            return Err("The selection changed. Please ask again.".into());
        }
        if text.trim().is_empty()
            || text.encode_utf16().count() > SELECTION_MAX
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
        {
            return Err(SELECT_TEXT.into());
        }
        Ok(text.trim().to_string())
    }
    pub fn describe(&mut self) -> Result<String> {
        self.invalidate_list();
        let t = self.backend.focus()?;
        if t.secure {
            return Err("Protected field. Screen reading is paused.".into());
        }
        let labels = self.backend.labels(&t)?;
        Ok(format!(
            "{}. {}. {}",
            t.window,
            t.focus,
            clip(&labels.join(", "), 1200)
        ))
    }
    pub fn propose(&mut self, command: Command) -> Result<Proposal> {
        match self.resolve(command)? {
            Resolution::Action(proposal) => Ok(proposal),
            Resolution::Choose(_) => {
                Err("There are several matches. Say show controls, then choose a number.".into())
            }
        }
    }
    fn check_shortcut(&self, op: Shortcut, target: &Target) -> Result<()> {
        if op == Shortcut::Undo {
            if !target.editable {
                return Err("Focus an editable field to undo typing.".into());
            }
        } else if !self.backend.browser(target.pid) {
            return Err("Focus a supported browser window first.".into());
        }
        Ok(())
    }
    pub fn perform(&mut self, p: &Proposal) -> Result<String> {
        if self.generation != p.generation {
            return Err("That review is no longer current.".into());
        }
        self.invalidate_list();
        if self.preview_only {
            return Err("Preview only. No input sent.".into());
        }
        if let Command::Point(point) = p.command
            && self.backend.window_bounds(&p.target)? != point.window
        {
            return Err("The window moved. Say show grid.".into());
        }
        if self.backend.focus()? != p.target {
            return Err("Focus changed. No input sent.".into());
        }
        if let Command::Shortcut(op) = p.command {
            self.check_shortcut(op, &p.target)?;
        }
        self.backend.dispatch(p)
    }
    /// Dispatch a validated key chord through the active desktop backend after
    /// enforcing preview-only and protected-field checks.
    pub fn press_key_chord(
        &mut self,
        chord: &deep_use::KeyChord,
    ) -> std::result::Result<(), String> {
        self.invalidate_list();
        if self.preview_only {
            return Err("Preview only. No input sent.".into());
        }
        self.available().map_err(|e| e.to_string())?;
        self.backend.press_key_chord(chord)
    }
    pub(crate) fn fill(&mut self, p: &Proposal, value: String) -> Result<String> {
        if !matches!(p.command, Command::FocusField(_))
            || p.generation != self.generation
            || self.preview_only
            || p.target.secure
            || value.trim().is_empty()
            || value.len() > 1024
            || value.chars().any(char::is_control)
        {
            return Err("I couldn't verify this edit. No text sent.".into());
        }
        self.invalidate_list();
        if self.backend.focus()? != p.target {
            return Err("Focus changed. No text sent.".into());
        }
        let bound = self.backend.focus_for_entry(p)?;
        if !bound.editable
            || bound.secure
            || bound.pid != p.target.pid
            || bound.window != p.target.window
        {
            return Err("The field changed. No text sent.".into());
        }
        let insert = self.propose(Command::Type(value))?;
        if insert.target != bound {
            return Err("Focus moved after selecting the field. No text sent.".into());
        }
        self.perform(&insert)
    }
    pub fn begin_dictation(&mut self) -> Result<()> {
        let p = self.propose(Command::Type(String::new()))?;
        if self.preview_only {
            return Err("Preview mode cannot type.".into());
        }
        self.dictation = Some(p.target);
        Ok(())
    }
    pub fn dictate(&mut self, text: &str) -> Result<()> {
        if text.chars().any(char::is_control) {
            return Err("Control characters are not typed".into());
        }
        let t = self
            .dictation
            .clone()
            .ok_or("Select an editable field and restart dictation.")?;
        self.perform(&Proposal {
            target: t,
            generation: self.generation,
            selected: None,
            observed_labels: None,
            command: Command::Type(format!("{} ", text.trim())),
        })?;
        Ok(())
    }
    pub fn clear(&mut self) {
        self.invalidate_list();
        self.dictation = None
    }
}
/// No ambient desktop access in tests or headless rehearsal.
pub struct Detached;
impl Backend for Detached {
    fn focus(&mut self) -> Result<Target> {
        Err("No desktop is attached".into())
    }
    fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
        Err("No desktop is attached".into())
    }
    fn dispatch(&mut self, _: &Proposal) -> Result<String> {
        Err("No desktop is attached".into())
    }
}
