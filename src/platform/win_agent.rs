//! Local, Windows-only computer-use observations. Never use a model-provided
//! HWND or a voice-list index as a capability.

#[cfg(test)]
mod tests;
#[cfg(windows)]
use super::win_access::{CAPTION, Ticket};
#[cfg(not(windows))]
use super::win_access_policy::{CAPTION, Ticket};
use serde::{Serialize, Serializer};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const MAX_WINDOWS: usize = 32;

/// The desktop owner, not a tool request, fixes this scope for the session.
#[derive(Clone, Copy)]
pub enum Scope {
    Process(u32),
    Desktop,
}
impl Scope {
    pub(super) fn allows(self, pid: u32) -> bool {
        pid != 0
            && pid != std::process::id()
            && match self {
                Self::Process(expected) => expected == pid,
                Self::Desktop => true,
            }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Window {
    pub pid: u32,
    #[serde(skip)]
    pub(super) handle: usize,
    #[serde(skip)]
    pub(super) created: u64,
    /// Exact caption, for identity only. Everyone else reads `title()`.
    #[serde(serialize_with = "readable")]
    pub(super) title: String,
    pub foreground: bool,
    pub minimized: bool,
    pub enabled: bool,
    pub dpi: u32,
}

impl Window {
    pub fn title(&self) -> String {
        shown(&self.title)
    }
}

#[derive(Clone, Default, Serialize)]
pub struct Inventory {
    pub id: u64,
    pub windows: Vec<Window>,
    /// In-scope windows whose captions look private, are too long or have
    /// nothing to read.
    pub withheld: usize,
    pub truncated: bool,
}

/// Marks nobody can see. They can hide or reorder what a review displays, or
/// spell instructions that only a model reads. Unicode calls these "default
/// ignorable"; the three annotation marks from U+FFF9 are added.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}'
        | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e0fff}')
}

/// What a person would read. Edge puts U+200B in every caption, so dropping
/// such text would hide the browser. Identity checks keep the original.
fn shown(s: &str) -> String {
    let text: String = s.chars().filter(|&c| !invisible(c)).collect();
    text.trim().into()
}

fn readable<S: Serializer>(s: &str, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(&shown(s))
}

/// U+2028 and U+2029 end a line like `\n`, but are not control characters.
fn safe(s: &str, bytes: usize) -> bool {
    s.len() <= bytes
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        && !private(s)
}

/// Each mark doubles the ways to read a text. A page writes its own labels, so
/// both one text and one view are limited.
const MAX_MARKS: usize = 9;
const MAX_READINGS: usize = 8 << MAX_MARKS;

/// Cut the text at each hidden mark that could matter. Beside a space, both
/// readings are alike. Every credential rule is written in ASCII, so a mark
/// between two other letters changes nothing either.
fn cut(s: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    for part in s.split(invisible).filter(|p| !p.is_empty()) {
        let last = parts.len() - 1;
        let sides = [parts[last].chars().next_back(), part.chars().next()];
        if sides.iter().flatten().any(char::is_ascii)
            && sides.iter().all(|c| c.is_some_and(|c| !c.is_whitespace()))
        {
            parts.push(part.into());
        } else {
            parts[last].push_str(part);
        }
    }
    parts
}

/// A hidden mark can split a credential, blur where it starts or ends, or stand
/// in for one of its spaces. So read each mark both ways, as nothing and as a
/// space, and refuse the text if any reading looks private.
fn private(s: &str) -> bool {
    let parts = cut(s);
    let marks = parts.len() - 1;
    marks > MAX_MARKS
        || (0..1usize << marks).any(|spaces| {
            let mut text = parts[0].clone();
            for (i, part) in parts[1..].iter().enumerate() {
                if spaces >> i & 1 == 1 {
                    text.push(' ');
                }
                text.push_str(part);
            }
            crate::privacy::sensitive(&text)
        })
}

/// Text to enter must be exactly what the reviewer sees. U+FE0F only asks for
/// the color form of an emoji, as in a typed heart.
fn literal(s: &str, bytes: usize) -> bool {
    safe(s, bytes) && !shown(s).is_empty() && !s.chars().any(|c| invisible(c) && c != '\u{fe0f}')
}

impl Inventory {
    /// Read on past a full list until one more window fits the scope, so
    /// `truncated` always reports a window that exists.
    pub(super) fn fill(
        &mut self,
        scope: Scope,
        rows: impl Iterator<Item = Result<Option<Window>, Failure>>,
    ) -> Result<(), Failure> {
        for row in rows {
            if let Some(row) = row? {
                self.push(scope, row);
            }
            if self.truncated && self.windows.len() == MAX_WINDOWS {
                break;
            }
        }
        Ok(())
    }

    fn push(&mut self, scope: Scope, row: Window) {
        if !scope.allows(row.pid) {
            return;
        }
        if !safe(&row.title, CAPTION) || row.title().is_empty() {
            self.withheld += 1;
        } else if self.windows.len() == MAX_WINDOWS {
            self.truncated = true;
        } else {
            self.windows.push(row);
        }
    }
}

pub(super) const MAX_CONTROLS: usize = 64;
const FRESH: Duration = Duration::from_secs(45);

/// How long an observation of this age can still be used.
fn left(age: Duration) -> Option<Duration> {
    FRESH.checked_sub(age).filter(|time| !time.is_zero())
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Buttons,
    Fields,
}

/// The single semantic operation chosen by BurnOS for this control. State is
/// evidence from the observation, not a request to set a particular value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Invoke,
    Toggle {
        #[serde(serialize_with = "checked")]
        state: i32,
    },
    Select {
        selected: bool,
    },
    Expand {
        collapsed: bool,
    },
    // Only an already focused editor offers an entry method.
    Focus {
        entry: Option<Entry>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    Insert,
    ReplaceSelection,
    Append,
}

fn checked<S: Serializer>(state: &i32, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(match state {
        0 => "unchecked",
        1 => "checked",
        2 => "mixed",
        _ => "unknown",
    })
}

fn role_name<S: Serializer>(id: &i32, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(match id {
        50000 => "button",
        50002 => "checkbox",
        50004 => "text_field",
        50005 => "link",
        50007 => "list_item",
        50011 => "menu_item",
        50013 => "radio_button",
        50019 => "tab",
        50024 => "tree_item",
        50031 => "split_button",
        _ => "control",
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ControlState {
    /// Exact accessible name, for identity only. Everyone else reads `label()`.
    #[serde(serialize_with = "readable")]
    pub(super) label: String,
    /// Windows UIA control type ID, not an element handle. Agents get a name.
    #[serde(serialize_with = "role_name")]
    pub role: i32,
    pub focused: bool,
    pub operation: Operation,
}

impl ControlState {
    pub fn label(&self) -> String {
        shown(&self.label)
    }
}

#[derive(Clone, Serialize)]
pub struct Observation {
    pub id: u64,
    pub window: Window,
    pub view: View,
    pub controls: Vec<ControlState>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Stale,
    NotForeground,
    Protected,
    Limit,
    Unavailable,
    Cancelled,
    Unsupported,
    /// A dispatch crossed the native boundary: inspect; never automatically retry.
    Uncertain,
    InvalidText,
}

pub(super) trait Provider {
    fn commit(&mut self, plan: Plan, ticket: Ticket) -> Result<Effect, Failure>;
    fn inventory(&mut self, scope: Scope, pinned: Option<u64>) -> Result<Inventory, Failure>;
    fn capture(&mut self, window: &Window, view: View) -> Result<Vec<ControlState>, Failure>;
}

/// Keep a single, private, expiring observation; callers only receive copies.
pub struct Adapter {
    scope: Scope,
    // Once observed, a PID grant cannot silently follow a different process.
    process_start: Option<u64>,
    provider: Box<dyn Provider>,
    list: Option<(Instant, Inventory)>,
    current: Option<(Instant, Observation)>,
    pending: Option<Ticket>,
}

impl Adapter {
    #[cfg(windows)]
    pub fn new(scope: Scope) -> Self {
        Self::with_provider(scope, super::win_access::Native::default())
    }
    /// Mac tests compile the task connection, but this host has no Windows worker.
    #[cfg(all(test, not(windows)))]
    pub fn new(scope: Scope) -> Self {
        Self::with_provider(scope, NoWindows)
    }
    fn with_provider(scope: Scope, provider: impl Provider + 'static) -> Self {
        Self {
            scope,
            process_start: None,
            provider: Box::new(provider),
            list: None,
            current: None,
            pending: None,
        }
    }
    pub fn clear(&mut self) {
        self.list = None;
        self.current = None;
        if let Some(ticket) = self.pending.take() {
            ticket.cancel();
        }
    }
    pub fn windows(&mut self) -> Result<Inventory, Failure> {
        self.clear();
        let one_process = match self.scope {
            Scope::Process(pid) if !self.scope.allows(pid) => return Err(Failure::Protected),
            Scope::Process(_) => true,
            Scope::Desktop => false,
        };
        let mut result = self.provider.inventory(self.scope, self.process_start)?;
        let mut pinned = self.process_start;
        for window in &result.windows {
            if !self.scope.allows(window.pid)
                || (one_process && *pinned.get_or_insert(window.created) != window.created)
            {
                return Err(Failure::Stale);
            }
        }
        // Pin only after the whole list passed. A refused one proves nothing.
        self.process_start = pinned;
        result.id = next_id();
        self.list = Some((Instant::now(), result.clone()));
        Ok(result)
    }
    /// Numbers index one inventory, starting at one. Never switch windows.
    pub fn inspect(
        &mut self,
        inventory: u64,
        number: usize,
        view: View,
    ) -> Result<Observation, Failure> {
        let list = self.list.take();
        self.clear();
        let (_, list) = list
            .filter(|(at, l)| left(at.elapsed()).is_some() && l.id == inventory)
            .ok_or(Failure::Stale)?;
        let window = list
            .windows
            .get(number.checked_sub(1).ok_or(Failure::Stale)?)
            .ok_or(Failure::Stale)?
            .clone();
        if !window.foreground
            || !window.enabled
            || window.minimized
            || !self.scope.allows(window.pid)
        {
            return Err(Failure::NotForeground);
        }
        let mut controls = self.provider.capture(&window, view)?;
        let truncated = controls.len() > MAX_CONTROLS;
        controls.truncate(MAX_CONTROLS);
        let readings = |c: &ControlState| 1 << (cut(&c.label).len() - 1).min(MAX_MARKS);
        if controls.iter().map(readings).sum::<usize>() > MAX_READINGS {
            return Err(Failure::Limit);
        }
        // Do not filter individual rows here: skipping a row could silently
        // shift a reviewed index relative to the retained native order.
        if controls.iter().any(|c| !safe(&c.label, 768)) {
            return Err(Failure::Protected);
        }
        let result = Observation {
            id: next_id(),
            window,
            view,
            controls,
            truncated,
        };
        self.current = Some((Instant::now(), result.clone()));
        Ok(result)
    }
}

const CONFIRM: Duration = Duration::from_secs(30);

/// A proposal is not authorization. There is deliberately no wire form of Review.
pub enum Action {
    Invoke,
    Focus,
    EnterText(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// The provider accepted Invoke. This says nothing about the app's outcome.
    Delivered,
    FocusVerified,
    CaretVerified,
    ValueVerified,
    StateVerified,
}

pub(super) struct Plan {
    pub window: Window,
    pub index: usize,
    pub control: ControlState,
    pub action: Action,
}

impl Plan {
    /// Classify only successful returns from the existing checked primitives.
    pub(super) fn effect(&self) -> Effect {
        match (&self.action, self.control.operation) {
            (Action::Focus, _) => Effect::FocusVerified,
            (
                Action::EnterText(_),
                Operation::Focus {
                    entry: Some(Entry::Append),
                },
            ) => Effect::ValueVerified,
            (Action::EnterText(_), _) => Effect::CaretVerified,
            (Action::Invoke, Operation::Invoke) => Effect::Delivered,
            (Action::Invoke, _) => Effect::StateVerified,
        }
    }
}

/// Held only by the desktop owner across the local confirmation challenge.
/// No Clone, Debug or serde: in particular, never record a typing preview.
pub struct Review {
    plan: Plan,
    ticket: Ticket,
}
/// A stop can win even inside the native recheck, up to the one OS call.
#[derive(Clone)]
pub struct Stop(Ticket);
impl Stop {
    pub fn cancel(&self) -> bool {
        self.0.cancel()
    }
}
impl Review {
    pub fn stop_handle(&self) -> Stop {
        Stop(self.ticket.clone())
    }
    pub fn number(&self) -> usize {
        self.plan.index + 1
    }
    pub fn window(&self) -> &Window {
        &self.plan.window
    }
    pub fn control(&self) -> &ControlState {
        &self.plan.control
    }
    pub fn action(&self) -> &Action {
        &self.plan.action
    }
}

impl Adapter {
    pub fn propose(
        &mut self,
        snapshot: u64,
        number: usize,
        action: Action,
    ) -> Result<Review, Failure> {
        let current = self.current.take();
        self.clear();
        let (at, obs) = current
            .filter(|(_, obs)| obs.id == snapshot)
            .ok_or(Failure::Stale)?;
        let index = number.checked_sub(1).ok_or(Failure::Stale)?;
        let control = obs.controls.get(index).ok_or(Failure::Stale)?.clone();
        if control.label().is_empty() {
            return Err(Failure::Unsupported); // Nobody could review this target.
        }
        match (obs.view, control.operation, &action) {
            (
                View::Buttons,
                Operation::Invoke
                | Operation::Toggle { .. }
                | Operation::Select { selected: false }
                | Operation::Expand { collapsed: true },
                Action::Invoke,
            )
            | (View::Fields, Operation::Focus { .. }, Action::Focus) => (),
            (View::Fields, Operation::Focus { entry: Some(_) }, Action::EnterText(text))
                if control.focused =>
            {
                if !literal(text, 1024) {
                    return Err(Failure::InvalidText);
                }
            }
            _ => return Err(Failure::Unsupported),
        }
        let remaining = left(at.elapsed()).ok_or(Failure::Stale)?;
        let ticket = Ticket::new(remaining.min(CONFIRM));
        self.pending = Some(ticket.clone());
        Ok(Review {
            plan: Plan {
                window: obs.window,
                index,
                control,
                action,
            },
            ticket,
        })
    }

    /// Owner only: call after central approval of this exact Review. Consume
    /// before contacting the worker, even when the operation errors out.
    pub fn perform_reviewed(&mut self, review: Review) -> Result<Effect, Failure> {
        let ticket = self
            .pending
            .take()
            .filter(|t| t.same_gate(&review.ticket))
            .ok_or(Failure::Stale)?;
        if !ticket.pending() {
            return Err(Failure::Cancelled);
        }
        let outcome = self.provider.commit(review.plan, ticket.clone());
        // Close the gate even if the transport disconnected while pending.
        ticket.cancel();
        match (ticket.started(), outcome) {
            (true, Err(_)) => Err(Failure::Uncertain),
            (false, Ok(_)) => Err(Failure::Unavailable),
            (_, result) => result,
        }
    }
}

/// Whether input reached the app. Same terms as the Mac adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    NotDelivered,
    Delivered,
    /// Never repeat the action. Look at the app first.
    Uncertain,
}

/// Everything an agent learns about one attempt. Fixed words only: no caption,
/// label, typed text or provider message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub delivery: Delivery,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<Effect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    pub next: &'static str,
}

impl From<Result<Effect, Failure>> for Report {
    fn from(outcome: Result<Effect, Failure>) -> Self {
        let (delivery, next) = match outcome {
            Ok(Effect::Delivered) => (
                Delivery::Delivered,
                "The app accepted the press. Its result is not verified. List windows and inspect.",
            ),
            Ok(_) => (
                Delivery::Delivered,
                "Verified. List windows and inspect before the next action.",
            ),
            Err(Failure::Uncertain) => (
                Delivery::Uncertain,
                "Input may have reached the app. Do not repeat it. List windows and inspect.",
            ),
            Err(error) => (Delivery::NotDelivered, error.advice()),
        };
        Self {
            delivery,
            effect: outcome.ok(),
            error: outcome.err(),
            next,
        }
    }
}

impl Failure {
    fn advice(self) -> &'static str {
        match self {
            Self::Stale => "The window or control changed. List windows and inspect again.",
            Self::NotForeground => {
                "Ask the user to bring that window to the front, then list windows again."
            }
            Self::Protected => "This view is protected. Do not read or type here.",
            Self::Limit => "Too many controls. Ask the user to narrow the view, then inspect.",
            Self::Unavailable => {
                "Windows could not check this app. Make sure it is responding, then list windows."
            }
            Self::Cancelled => "Stopped or expired before input. Ask before trying again.",
            Self::Unsupported => "Inspect again and choose an operation the control offers.",
            Self::InvalidText => {
                "Use one short visible line with no secrets. Inspect again before typing."
            }
            Self::Uncertain => "Do not repeat it. List windows and inspect.",
        }
    }
}

#[cfg(all(test, not(windows)))]
struct NoWindows;

#[cfg(all(test, not(windows)))]
impl Provider for NoWindows {
    fn commit(&mut self, _: Plan, _: Ticket) -> Result<Effect, Failure> {
        Err(Failure::Unavailable)
    }
    fn inventory(&mut self, _: Scope, _: Option<u64>) -> Result<Inventory, Failure> {
        Err(Failure::Unavailable)
    }
    fn capture(&mut self, _: &Window, _: View) -> Result<Vec<ControlState>, Failure> {
        Err(Failure::Unavailable)
    }
}
