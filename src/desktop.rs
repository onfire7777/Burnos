//! Keep the target stable from proposal to dispatch. Only this layer can grant input.
use crate::{Result, tools::clip};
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
    Scroll(i32),
    SwitchTab(bool),
    Zoom(bool),
    Type(String),
    Press(String),
    Click(String),
}
impl Command {
    pub fn parse(s: &str, raw: &str) -> Option<Self> {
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
                ) =>
            {
                Self::Press(s[6..].into())
            }
            _ => return None,
        })
    }
}
#[derive(Debug, Clone)]
pub struct Proposal {
    pub target: Target,
    pub command: Command,
}
impl Proposal {
    pub fn needs_review(&self) -> bool {
        !matches!(
            self.command,
            Command::Scroll(_) | Command::SwitchTab(_) | Command::Zoom(_)
        )
    }
    pub fn summary(&self) -> String {
        let verb = match &self.command {
            Command::Type(t) => format!("Type {}", clip(t, 100)),
            Command::Click(t) => format!("Click {t}"),
            Command::Press(t) => format!("Press {t}"),
            x => format!("{x:?}"),
        };
        format!("{verb} in {}?", clip(&self.target.window, 80))
    }
}
pub trait Backend {
    fn focus(&mut self) -> Result<Target>;
    fn labels(&mut self, t: &Target) -> Result<Vec<String>>;
    fn dispatch(&mut self, proposal: &Proposal) -> Result<String>;
}
pub struct Desktop {
    backend: Box<dyn Backend>,
    pub preview_only: bool,
    dictation: Option<Target>,
}
impl Desktop {
    pub fn new(backend: impl Backend + 'static, preview_only: bool) -> Self {
        Self {
            backend: Box::new(backend),
            preview_only,
            dictation: None,
        }
    }
    pub fn describe(&mut self) -> Result<String> {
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
        let target = self.backend.focus()?;
        if target.secure {
            return Err("This is a protected field.".into());
        }
        if matches!(command, Command::Type(_)) && !target.editable {
            return Err("Choose an editable text field first.".into());
        }
        if let Command::Type(text) = &command {
            if text.chars().any(char::is_control) {
                return Err("Control characters are not typed".into());
            }
        }
        if let Command::Click(ref text) = command {
            let count = self
                .backend
                .labels(&target)?
                .iter()
                .filter(|s| s.to_lowercase() == *text)
                .count();
            match count {
                1 => {}
                0 => return Err("I couldn't find that control.".into()),
                _ => return Err("More than one control has that name.".into()),
            }
        }
        Ok(Proposal { target, command })
    }
    pub fn perform(&mut self, p: &Proposal) -> Result<String> {
        if self.preview_only {
            return Err("Preview only. No input sent.".into());
        }
        if self.backend.focus()? != p.target {
            return Err("Focus changed. No input sent.".into());
        }
        self.backend.dispatch(p)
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
            command: Command::Type(format!("{} ", text.trim())),
        })?;
        Ok(())
    }
    pub fn clear(&mut self) {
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
