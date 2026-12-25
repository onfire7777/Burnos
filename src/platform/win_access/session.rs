//! Apartment-local UIA objects. Identify controls with CompareElements. A
//! caption, class, PID or normalized spoken label alone never grants input.
#![expect(
    non_upper_case_globals,
    reason = "Match patterns use Microsoft's UIA constants with their original SDK names."
)]
use super::{
    policy::{Ticket, adjacent, text_units, unique},
    win32::{Edit, Foreground},
};
use crate::{
    Result,
    desktop::{Command, Proposal, Shortcut, Target},
    tools::normal,
};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Variant::VT_BOOL,
        },
        UI::Accessibility::*,
    },
    core::BSTR,
};

mod agent;
mod calculator;
mod grid;
type Node = IUIAutomationElement;
const CHANGED: &str = "Focus changed or protected. No input sent.";
const STALE: &str = "The control changed. Ask again to use the new control.";
const UNKNOWN: &str = "The app did not confirm the action. Check its state before retrying.";
const EXPIRED: &str = "The app took too long. No input sent.";
const LIMIT: &str = "Too many controls. Narrow the view first.";
const MAX_NODES: usize = 512;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Editor {
    None,
    Native,
    Value,
}

struct Binding {
    os: Foreground,
    window: Node,
    focus: Node,
    native_focus: bool,
    selection: Option<(u32, u32)>,
    editor: Editor,
    role: UIA_CONTROLTYPE_ID,
    target: Target,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Focus,
    Invoke,
    Select,
    Toggle(ToggleState),
    Expand,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Buttons,
    Browser,
    Fields,
}

struct Control {
    node: Node,
    label: String,
    role: UIA_CONTROLTYPE_ID,
    action: Action,
}

pub(super) struct Session {
    ui: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
    all: IUIAutomationCondition,
    cache: IUIAutomationCacheRequest,
    bound: Option<Binding>,
    controls: Option<Vec<Control>>,
    pinned: Option<grid::Hit>,
    entry: Option<(Node, Node)>,
    pad: Option<calculator::Pad>,
}

impl Session {
    pub fn new() -> Result<Self> {
        // SAFETY: the worker initialized COM in MTA mode. These references
        // remain on that thread until they are released before CoUninitialize.
        unsafe {
            let ui: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            ui.SetAutoSetFocus(false)?;
            ui.SetConnectionTimeout(350)?;
            ui.SetTransactionTimeout(500)?;
            let cache = ui.CreateCacheRequest()?;
            cache.SetTreeScope(TreeScope_Element)?;
            cache.SetTreeFilter(&ui.RawViewCondition()?)?;
            // Never prefetch names, values, help text or document contents.
            for property in [
                UIA_ControlTypePropertyId,
                UIA_ProcessIdPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsInvokePatternAvailablePropertyId,
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_IsSelectionItemPatternAvailablePropertyId,
                UIA_IsExpandCollapsePatternAvailablePropertyId,
            ] {
                cache.AddProperty(property)?;
            }
            Ok(Self {
                walker: ui.RawViewWalker()?,
                all: ui.CreateTrueCondition()?,
                ui,
                cache,
                bound: None,
                controls: None,
                pinned: None,
                entry: None,
                pad: None,
            })
        }
    }

    pub fn clear(&mut self) {
        self.pad = None;
        self.entry = None;
        self.pinned = None;
        self.controls = None;
        self.bound = None;
    }

    fn same(&self, a: &Node, b: &Node) -> Result<bool> {
        // SAFETY: both elements belong to this worker's UIA instance.
        Ok(unsafe { self.ui.CompareElements(a, b)? }.as_bool())
    }

    /// Walk up instead of accepting any automation element in the same PID.
    /// Privacy and ownership checks cover every ancestor including the root.
    fn path(
        &self,
        first: &Node,
        root: &Node,
        pid: i32,
        ticket: &Ticket,
    ) -> Result<(Vec<Node>, bool)> {
        let mut node = first.clone();
        let mut path = Vec::new();
        let mut secure = false;
        for _ in 0..48 {
            if !ticket.pending() {
                return Err(EXPIRED.into());
            }
            // SAFETY: live UIA references, on their owning worker.
            unsafe {
                if node.CurrentProcessId()? != pid {
                    return Err(CHANGED.into());
                }
                secure |= node.CurrentIsPassword()?.as_bool();
                path.push(node.clone());
                if self.same(&node, root)? {
                    return Ok((path, secure));
                }
                node = self.walker.GetParentElement(&node)?;
            }
        }
        Err(CHANGED.into())
    }

    fn probe(&self, ticket: &Ticket) -> Result<Binding> {
        let os = Foreground::current()?;
        // SAFETY: HWNDs are borrowed from the foreground thread. UIA checks
        // validity again and returns owned references or a failing HRESULT.
        unsafe {
            let window = self.ui.ElementFromHandle(HWND(os.window))?;
            let focus = self.ui.GetFocusedElement()?;
            if !focus.CurrentHasKeyboardFocus()?.as_bool() || !focus.CurrentIsEnabled()?.as_bool() {
                return Err(CHANGED.into());
            }
            let (_, mut secure) = self.path(&focus, &window, os.pid, ticket)?;
            let native = os.edit()?;
            secure |= native == Edit::Protected;
            let role = focus.CurrentControlType()?;
            let native_focus = focus.CurrentNativeWindowHandle()?.0 == os.focus
                && self.same(&focus, &self.ui.ElementFromHandle(HWND(os.focus))?)?;
            let mut editor = Editor::None;
            let mut selection = None;
            if !secure && !focus.CurrentIsOffscreen()?.as_bool() {
                if native_focus
                    && native == Edit::Writable
                    && matches!(role, UIA_EditControlTypeId | UIA_DocumentControlTypeId)
                {
                    selection = os.selection();
                    if selection.is_some() {
                        editor = Editor::Native;
                    }
                } else if native == Edit::Other && role == UIA_EditControlTypeId {
                    // A windowless editor must positively identify itself as
                    // non-secret. A missing property can otherwise default false.
                    secure = !public_edit(&focus);
                    if !secure && writable_value(&focus).is_ok() {
                        editor = Editor::Value;
                    }
                }
            }
            let title = if secure {
                "Protected window".into()
            } else {
                os.title()
            };
            let same = if let Some(old) = &self.bound {
                old.os == os
                    && old.role == role
                    && old.editor == editor
                    && old.native_focus == native_focus
                    && old.selection == selection
                    && old.target.secure == secure
                    && old.target.window == title
                    && self.same(&old.window, &window)?
                    && self.same(&old.focus, &focus)?
            } else {
                false
            };
            let description = if same {
                self.bound.as_ref().unwrap().target.focus.clone()
            } else {
                let kind = match role {
                    UIA_ButtonControlTypeId => "Button",
                    UIA_EditControlTypeId => "Text field",
                    UIA_DocumentControlTypeId => "Document",
                    UIA_TabItemControlTypeId => "Tab",
                    UIA_HyperlinkControlTypeId => "Link",
                    UIA_CheckBoxControlTypeId => "Checkbox",
                    _ => "Control",
                };
                format!("{kind} {}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
            };
            if !ticket.pending()
                || !self.same(&focus, &self.ui.GetFocusedElement()?)?
                || Foreground::current()? != os
            {
                return Err(CHANGED.into());
            }
            let target = Target {
                pid: os.pid,
                window: title,
                focus: description,
                secure,
                editable: editor != Editor::None,
            };
            Ok(Binding {
                os,
                window,
                focus,
                native_focus,
                selection,
                role,
                editor,
                target,
            })
        }
    }

    pub fn focus(&mut self, ticket: &Ticket) -> Result<Target> {
        let next = self.probe(ticket)?;
        if self
            .bound
            .as_ref()
            .is_none_or(|old| old.target != next.target)
        {
            self.controls = None;
            self.pinned = None;
        }
        let target = next.target.clone();
        self.bound = Some(next);
        Ok(target)
    }

    fn bound(&self, t: &Target) -> Result<&Binding> {
        self.bound
            .as_ref()
            .filter(|b| !t.secure && b.target == *t)
            .ok_or_else(|| CHANGED.into())
    }

    fn verify(&self, t: &Target, ticket: &Ticket) -> Result<()> {
        let bound = self.bound(t)?;
        if self.probe(ticket)?.target != *t {
            return Err(CHANGED.into());
        }
        bound.os.check()
    }

    fn tree(&self, b: &Binding, ticket: &Ticket) -> Result<Vec<Control>> {
        self.scan(b, ticket, Scan::Buttons)
    }

    fn scan(&self, b: &Binding, ticket: &Ticket, scan: Scan) -> Result<Vec<Control>> {
        let mut parents = VecDeque::from([b.window.clone()]);
        let mut remaining = MAX_NODES;
        let mut controls = vec![];
        while let Some(parent) = parents.pop_front() {
            if !ticket.pending() {
                return Err(EXPIRED.into());
            }
            // SAFETY: read one sibling group at a time on our COM worker.
            // A successful null result becomes Error::empty in windows-rs.
            unsafe {
                let children =
                    match parent.FindAllBuildCache(TreeScope_Children, &self.all, &self.cache) {
                        Ok(nodes) => nodes,
                        Err(e) if e.code().is_ok() => continue,
                        Err(e) => return Err(e.into()),
                    };
                let count = children.Length()?;
                remaining = remaining
                    .checked_sub(usize::try_from(count)?)
                    .ok_or(LIMIT)?;
                for index in 0..count {
                    if !ticket.pending() {
                        return Err(EXPIRED.into());
                    }
                    let node = children.GetElement(index)?;
                    if node.CachedProcessId()? != b.os.pid
                        || node.CachedIsPassword()?.as_bool()
                        || !node.CachedIsEnabled()?.as_bool()
                    {
                        continue;
                    }
                    let role = node.CachedControlType()?;
                    if scan == Scan::Browser && role == UIA_DocumentControlTypeId {
                        // Never use a web page's own button as the browser toolbar.
                        continue;
                    }
                    if scan == Scan::Fields {
                        if role == UIA_EditControlTypeId
                            && !node.CachedIsOffscreen()?.as_bool()
                            && let Some(label) = self.field_label(&node, b, ticket)?
                        {
                            controls.push(Control {
                                node: node.clone(),
                                label,
                                role,
                                action: Action::Focus,
                            });
                        }
                    } else if !node.CachedIsOffscreen()?.as_bool()
                        && let Some(action) = action_for(&node, role)?
                        && let Some(label) = label(&node, b.os.pid)?
                    {
                        controls.push(Control {
                            node: node.clone(),
                            label,
                            role,
                            action,
                        });
                    }
                    if !matches!(
                        role,
                        UIA_EditControlTypeId
                            | UIA_TextControlTypeId
                            | UIA_ImageControlTypeId
                            | UIA_SeparatorControlTypeId
                            | UIA_ScrollBarControlTypeId
                            | UIA_ProgressBarControlTypeId
                    ) {
                        parents.push_back(node);
                    }
                }
            }
        }
        Ok(controls)
    }

    fn field_label(&self, node: &Node, b: &Binding, ticket: &Ticket) -> Result<Option<String>> {
        // SAFETY: no Value, selection, name or help text is requested on the
        // Edit itself. A missing password property is insufficient evidence.
        unsafe {
            if !public_edit(node)
                || node.CurrentProcessId()? != b.os.pid
                || !node.CurrentIsEnabled()?.as_bool()
                || node.CurrentIsOffscreen()?.as_bool()
                || !node.CurrentIsKeyboardFocusable()?.as_bool()
                || writable_value(node).is_err()
                || self.path(node, &b.window, b.os.pid, ticket)?.1
            {
                return Ok(None);
            }
            if let Ok(caption) = node.CurrentLabeledBy()
                && caption.CurrentControlType()? == UIA_TextControlTypeId
                && !self.path(&caption, &b.window, b.os.pid, ticket)?.1
                && let Some(name) = label(&caption, b.os.pid)?
            {
                return Ok(Some(name));
            }
        }
        Ok(Some("Text field".into()))
    }

    fn same_control(&self, old: &Control, new: &Control) -> Result<bool> {
        Ok(old.role == new.role
            && old.label == new.label
            && old.action == new.action
            && self.same(&old.node, &new.node)?)
    }

    pub fn selected_text(&mut self, ticket: &Ticket, target: &Target) -> Result<String> {
        use crate::desktop::{SELECT_TEXT, SELECTION_MAX};
        self.verify(target, ticket)?;
        let b = self.bound(target)?;
        // SAFETY: this apartment owns the UIA references. Inspect one
        // non-empty range on the verified focused element, never the full
        // document. Recheck after the cross-process text read.
        unsafe {
            let element = &b.focus;
            if b.target.secure
                || !matches!(
                    b.role,
                    UIA_EditControlTypeId | UIA_DocumentControlTypeId | UIA_TextControlTypeId
                )
                || element.CurrentIsOffscreen()?.as_bool()
                || element.CurrentIsPassword()?.as_bool()
                || (b.role == UIA_EditControlTypeId && !b.native_focus && !public_edit(element))
            {
                return Err(SELECT_TEXT.into());
            }
            let pattern = element
                .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .map_err(|_| SELECT_TEXT)?;
            let current = || -> Result<IUIAutomationTextRange> {
                let selection = pattern.GetSelection()?;
                if selection.Length()? != 1 {
                    return Err(SELECT_TEXT.into());
                }
                Ok(selection.GetElement(0)?)
            };
            let prior = current()?;
            let value = prior.GetText((SELECTION_MAX + 1) as i32)?;
            if value.is_empty() || value.len() > SELECTION_MAX {
                return Err(SELECT_TEXT.into());
            }
            self.verify(target, ticket)?;
            let after = current()?;
            if !after.Compare(&prior)?.as_bool()
                || after.GetText((SELECTION_MAX + 1) as i32)? != value
            {
                return Err(SELECT_TEXT.into());
            }
            self.verify(target, ticket)?;
            Ok(String::from_utf16(&value)?)
        }
    }
    pub fn refresh(&mut self, ticket: &Ticket, target: &Target) -> Result<Vec<String>> {
        self.controls = None;
        self.labels(ticket, target)
    }
    pub fn fields(&mut self, ticket: &Ticket, target: &Target) -> Result<Vec<String>> {
        // A fresh field discovery starts a new desktop generation.
        self.controls = None;
        self.verify(target, ticket)?;
        let fields = self.scan(self.bound(target)?, ticket, Scan::Fields)?;
        self.verify(target, ticket)?;
        let labels = fields.iter().map(|c| c.label.clone()).collect();
        self.controls = Some(fields);
        Ok(labels)
    }
    pub fn labels(&mut self, ticket: &Ticket, target: &Target) -> Result<Vec<String>> {
        self.verify(target, ticket)?;
        let controls = self.tree(self.bound(target)?, ticket)?;
        if self
            .controls
            .as_ref()
            .is_some_and(|c| c.iter().all(|n| n.action == Action::Focus))
        {
            self.controls = None;
        }
        // A later description must not silently retarget an outstanding
        // approval to a replacement with an identical spoken label.
        if let Some(previous) = &self.controls {
            if previous.len() != controls.len() {
                return Err(STALE.into());
            }
            for (old, new) in previous.iter().zip(&controls) {
                if !self.same_control(old, new)? {
                    return Err(STALE.into());
                }
            }
        }
        self.verify(target, ticket)?;
        let labels = controls.iter().map(|c| c.label.clone()).collect();
        self.controls = Some(controls);
        Ok(labels)
    }

    pub fn locations(
        &self,
        ticket: &Ticket,
        target: &Target,
        indexes: &[usize],
    ) -> Result<Vec<Option<crate::desktop::Bounds>>> {
        if target.secure || indexes.len() > 4 {
            return Ok(vec![]);
        }
        self.verify(target, ticket)?;
        let controls = self.controls.as_ref().ok_or(STALE)?;
        let locations = indexes
            .iter()
            .map(|index| {
                if !ticket.pending() {
                    return None;
                }
                let control = controls.get(*index)?;
                // SAFETY: UIA returns a screen-space RECT by value for the node
                // retained by this same apartment.
                let r = unsafe { control.node.CurrentBoundingRectangle().ok()? };
                crate::desktop::Bounds::checked(
                    r.left,
                    r.top,
                    r.right.checked_sub(r.left)?,
                    r.bottom.checked_sub(r.top)?,
                )
            })
            .collect();
        self.verify(target, ticket)?;
        Ok(locations)
    }
    pub fn begin_entry(&mut self, ticket: &Ticket, proposal: &Proposal) -> Result<()> {
        self.entry = None;
        let Command::FocusField(name) = &proposal.command else {
            return Err(STALE.into());
        };
        let previous = self.controls.as_deref().ok_or(STALE)?;
        let field = if let Some(i) = proposal.selected_index() {
            previous.get(i).ok_or(STALE)?
        } else {
            named(previous, name)?
        };
        if field.action != Action::Focus {
            return Err(STALE.into());
        }
        let expected = (
            self.bound(&proposal.target)?.window.clone(),
            field.node.clone(),
        );
        self.dispatch(ticket, proposal)?;
        self.entry = Some(expected);
        Ok(())
    }
    pub fn entry_target(&mut self, ticket: &Ticket) -> Result<Target> {
        let (window, field) = self.entry.take().ok_or(STALE)?;
        let target = self.focus(ticket)?;
        let actual = self.bound(&target)?;
        if !target.editable
            || !self.same(&window, &actual.window)?
            || !self.same(&field, &actual.focus)?
        {
            return Err(CHANGED.into());
        }
        Ok(target)
    }
    fn checked_control(
        &self,
        controls: &[Control],
        index: usize,
        ticket: &Ticket,
    ) -> Result<&Control> {
        let previous = self.controls.as_deref().ok_or(STALE)?;
        if previous.len() != controls.len() {
            return Err(STALE.into());
        }
        for (old, new) in previous.iter().zip(controls) {
            if !ticket.pending() || !self.same_control(old, new)? {
                return Err(STALE.into());
            }
        }
        previous.get(index).ok_or_else(|| STALE.into())
    }

    fn enter(&mut self, t: &Target, text: &str, ticket: &Ticket) -> Result<String> {
        let b = self.bound(t)?;
        let units = text_units(text).ok_or("Use a short, single-line text insertion.")?;
        match b.editor {
            Editor::None => Err("Choose an editable text field first.".into()),
            Editor::Native => {
                self.verify(t, ticket)?;
                let caret = b.os.replace(units, b.selection.ok_or(CHANGED)?, ticket)?;
                // Continue dictation only at the newly acknowledged caret.
                self.bound.as_mut().ok_or(UNKNOWN)?.selection = Some((caret, caret));
                Ok("Inserted text.".into())
            }
            Editor::Value => self.append(b, units, ticket),
        }
    }

    pub fn dispatch(&mut self, ticket: &Ticket, proposal: &Proposal) -> Result<String> {
        let t = &proposal.target;
        let b = self.bound(t)?;
        let answer = match &proposal.command {
            Command::Shortcut(Shortcut::NewTab) => self.new_tab(b, ticket)?,
            Command::Shortcut(op) => {
                if *op == Shortcut::Undo && b.editor != Editor::Native {
                    return Err("Undo requires a focused native text field.".into());
                }
                self.verify(t, ticket)?;
                b.os.shortcut(*op, ticket)?
            }
            Command::Point(p) => self.click_at(t, *p, ticket)?,
            Command::Click(name) | Command::FocusField(name) => {
                let previous = self.controls.as_deref().ok_or(STALE)?;
                let scan = if matches!(proposal.command, Command::FocusField(_)) {
                    Scan::Fields
                } else {
                    Scan::Buttons
                };
                let controls = self.scan(b, ticket, scan)?;
                let old = if let Some(index) = proposal.selected_index() {
                    let old = self.checked_control(&controls, index, ticket)?;
                    if normal(&old.label) != *name {
                        return Err(STALE.into());
                    }
                    old
                } else {
                    let old = named(previous, name)?;
                    let new = named(&controls, name)?;
                    if !self.same_control(old, new)? {
                        return Err(STALE.into());
                    }
                    old
                };
                // Dispatch to the originally retained element. The new match
                // serves only as evidence that this same action still exists.
                self.act(b, old, ticket)?
            }
            Command::Type(text) => self.enter(t, text, ticket)?,
            Command::Press(key) if b.native_focus => {
                self.verify(t, ticket)?;
                b.os.press(key, ticket)?
            }
            Command::Press(key) if matches!(key.as_str(), "enter" | "return" | "space") => {
                let controls = self.tree(b, ticket)?;
                let mut selected = None;
                for control in &controls {
                    if self.same(&control.node, &b.focus)? && selected.replace(control).is_some() {
                        return Err(STALE.into());
                    }
                }
                self.act(
                    b,
                    selected.ok_or("This app does not expose that key directly.")?,
                    ticket,
                )?
            }
            Command::Press(_) => return Err("That key needs a focused native control.".into()),
            Command::Scroll(delta) if matches!(*delta, 5 | -5) => {
                self.move_view(b, *delta, false, ticket)?
            }
            Command::Scroll(_) => return Err("Unknown scroll amount.".into()),
            Command::Zoom(inside) => {
                self.move_view(b, if *inside { 1 } else { -1 }, true, ticket)?
            }
            Command::SwitchTab(forward) => self.switch_tab(b, *forward, ticket)?,
            Command::KeyChord(chord) => {
                self.press_key_chord(ticket, chord)?;
                format!("Sent {}.", chord.display_label())
            }
        };
        if !matches!(proposal.command, Command::Type(_)) {
            self.clear();
        }
        Ok(answer)
    }

    pub fn press_key_chord(
        &mut self,
        ticket: &Ticket,
        chord: &crate::desktop::deep_use::KeyChord,
    ) -> Result<()> {
        let b = self.probe(ticket)?;
        if b.target.secure {
            return Err("Protected field. No input sent.".into());
        }
        b.os.press_key_chord(chord, ticket)?;
        self.clear();
        Ok(())
    }

    fn new_tab(&self, b: &Binding, ticket: &Ticket) -> Result<String> {
        if !super::win32::browser(b.os.pid) {
            return Err(CHANGED.into());
        }
        let missing = "I couldn't identify one new-tab button in the browser toolbar.";
        let controls = self.scan(b, ticket, Scan::Browser)?;
        let mut matched = None;
        for control in &controls {
            if control.role != UIA_ButtonControlTypeId
                || control.action != Action::Invoke
                || !matches!(
                    normal(&control.label).as_str(),
                    "new tab" | "open a new tab" | "new tab (ctrl+t)" | "open new tab"
                )
            {
                continue;
            }
            let (path, protected) = self.path(&control.node, &b.window, b.os.pid, ticket)?;
            if protected {
                continue;
            }
            let mut toolbar = false;
            for element in path {
                // SAFETY: same-apartment checked ancestor of the retained button.
                let role = unsafe { element.CurrentControlType()? };
                if role == UIA_DocumentControlTypeId {
                    return Err(CHANGED.into());
                }
                toolbar |= matches!(
                    role,
                    UIA_ToolBarControlTypeId | UIA_TabControlTypeId | UIA_TitleBarControlTypeId
                );
            }
            if toolbar && matched.replace(control).is_some() {
                return Err(missing.into());
            }
        }
        self.act(b, matched.ok_or(missing)?, ticket)
    }

    fn act(&self, b: &Binding, control: &Control, ticket: &Ticket) -> Result<String> {
        let node = &control.node;
        let start = || -> Result<()> {
            if self.path(node, &b.window, b.os.pid, ticket)?.1 {
                return Err(CHANGED.into());
            }
            self.verify(&b.target, ticket)?;
            // SAFETY: use the retained element itself, never a new hit by name.
            if unsafe { node.CurrentControlType()? } != control.role {
                return Err(STALE.into());
            }
            let current_label = if control.action == Action::Focus {
                self.field_label(node, b, ticket)?
            } else {
                label(node, b.os.pid)?
            };
            if current_label.as_deref() != Some(&control.label) {
                return Err(STALE.into());
            }
            b.os.check()?;
            if !ticket.start() {
                return Err(EXPIRED.into());
            }
            Ok(())
        };
        // SAFETY: each typed pattern is acquired on the same retained element.
        // Exactly one method is dispatched. An error may mean the action already
        // ran, so it never triggers another pattern or a coordinate click.
        unsafe {
            match control.action {
                Action::Focus => {
                    start()?;
                    node.SetFocus().map_err(|_| UNKNOWN)?;
                    let current = self.ui.GetFocusedElement().map_err(|_| UNKNOWN)?;
                    let os = Foreground::current().map_err(|_| UNKNOWN)?;
                    if os.pid != b.os.pid
                        || os.window != b.os.window
                        || !self.same(node, &current)?
                        || !public_edit(&current)
                        || !current.CurrentHasKeyboardFocus()?.as_bool()
                        || os.edit()? == Edit::Protected
                    {
                        return Err(
                            "I couldn't verify focus. Check the field before typing.".into()
                        );
                    }
                    Ok("Field focused. Say type, then the text.".into())
                }
                Action::Invoke => {
                    let p = node
                        .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?;
                    start()?;
                    p.Invoke().map_err(|_| UNKNOWN)?;
                    Ok(format!("Sent a press to {}.", control.label))
                }
                Action::Toggle(before) => {
                    let p = node
                        .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)?;
                    if p.CurrentToggleState()? != before {
                        return Err(STALE.into());
                    }
                    start()?;
                    p.Toggle().map_err(|_| UNKNOWN)?;
                    if p.CurrentToggleState().map_err(|_| UNKNOWN)? == before {
                        return Err(UNKNOWN.into());
                    }
                    Ok(format!("Toggled {}.", control.label))
                }
                Action::Select => {
                    let p = selection(node)?;
                    start()?;
                    p.Select().map_err(|_| UNKNOWN)?;
                    if !p.CurrentIsSelected().map_err(|_| UNKNOWN)?.as_bool() {
                        return Err(UNKNOWN.into());
                    }
                    Ok(format!("Selected {}.", control.label))
                }
                Action::Expand => {
                    let p = node.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )?;
                    if p.CurrentExpandCollapseState()? != ExpandCollapseState_Collapsed {
                        return Err("That control is already open or cannot expand.".into());
                    }
                    start()?;
                    p.Expand().map_err(|_| UNKNOWN)?;
                    if p.CurrentExpandCollapseState().map_err(|_| UNKNOWN)?
                        != ExpandCollapseState_Expanded
                    {
                        return Err(UNKNOWN.into());
                    }
                    Ok(format!("Expanded {}.", control.label))
                }
            }
        }
    }

    fn switch_tab(&self, b: &Binding, forward: bool, ticket: &Ticket) -> Result<String> {
        let controls = self.tree(b, ticket)?;
        let tabs: Vec<_> = controls
            .iter()
            .filter(|c| c.role == UIA_TabItemControlTypeId)
            .collect();
        let mut group = None;
        let mut states = vec![];
        for tab in &tabs {
            if tab.action != Action::Select {
                return Err("This app does not expose selectable tabs.".into());
            }
            let item = selection(&tab.node)?;
            // SAFETY: select only within one verified tab container.
            unsafe {
                let container = item.CurrentSelectionContainer()?;
                if container.CurrentControlType()? != UIA_TabControlTypeId {
                    return Err("This app does not expose a tab group.".into());
                }
                if let Some(previous) = &group
                    && !self.same(previous, &container)?
                {
                    return Err("Multiple tab groups. Ask to click a tab by name.".into());
                }
                group = Some(container);
                states.push(item.CurrentIsSelected()?.as_bool());
            }
        }
        let i = adjacent(&states, forward).ok_or("No single active tab group is available.")?;
        self.act(b, tabs[i], ticket)
    }

    fn move_view(&self, b: &Binding, delta: i32, zoom: bool, ticket: &Ticket) -> Result<String> {
        let (path, protected) = self.path(&b.focus, &b.window, b.os.pid, ticket)?;
        if protected {
            return Err(CHANGED.into());
        }
        // SAFETY: only current focus or its checked ancestors. This never
        // selects a scrollable control from a different pane by position.
        unsafe {
            for node in path {
                if !ticket.pending() {
                    return Err(EXPIRED.into());
                }
                if zoom {
                    if let Ok(p) = node.GetCurrentPatternAs::<IUIAutomationTransformPattern2>(
                        UIA_TransformPattern2Id,
                    ) && p.CurrentCanZoom()?.as_bool()
                    {
                        let unit = if delta > 0 {
                            ZoomUnit_SmallIncrement
                        } else {
                            ZoomUnit_SmallDecrement
                        };
                        self.verify(&b.target, ticket)?;
                        if !ticket.start() {
                            return Err(EXPIRED.into());
                        }
                        p.ZoomByUnit(unit).map_err(|_| UNKNOWN)?;
                        return Ok("Sent zoom.".into());
                    }
                } else if let Ok(p) =
                    node.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                    && p.CurrentVerticallyScrollable()?.as_bool()
                {
                    let amount = if delta > 0 {
                        ScrollAmount_LargeDecrement
                    } else {
                        ScrollAmount_LargeIncrement
                    };
                    self.verify(&b.target, ticket)?;
                    if !ticket.start() {
                        return Err(EXPIRED.into());
                    }
                    p.Scroll(ScrollAmount_NoAmount, amount)
                        .map_err(|_| UNKNOWN)?;
                    return Ok("Sent scroll.".into());
                }
            }
            let r = b.focus.CurrentBoundingRectangle()?;
            if r.right <= r.left || r.bottom <= r.top || b.focus.CurrentIsOffscreen()?.as_bool() {
                return Err("This app has no visible scroll or zoom target.".into());
            }
            let point = (r.left.midpoint(r.right), r.top.midpoint(r.bottom));
            if !b.native_focus
                && !self.same(
                    &b.focus,
                    &self.ui.ElementFromPoint(POINT {
                        x: point.0,
                        y: point.1,
                    })?,
                )?
            {
                return Err("The focused control does not own this scroll or zoom point.".into());
            }
            self.verify(&b.target, ticket)?;
            b.os.wheel(point, delta, zoom, ticket)
        }
    }

    fn append(&self, b: &Binding, units: Vec<u16>, ticket: &Ticket) -> Result<String> {
        self.verify(&b.target, ticket)?;
        let field = writable_value(&b.focus)?;
        // UIA Value has no replace-selection primitive. Restrict it to a
        // bounded single-line Edit, empty or with a verified caret at the end.
        // Never reconstruct a rich document from its plain-text projection.
        let current = appendable(&b.focus, &field)?;
        let mut next = current.to_vec();
        next.extend(units);
        let next = BSTR::from_wide(&next);
        self.verify(&b.target, ticket)?;
        if appendable(&b.focus, &field)? != current {
            return Err("The text changed. No input sent.".into());
        }
        b.os.check()?;
        if !ticket.start() {
            return Err(EXPIRED.into());
        }
        // SAFETY: validated writable, non-secret Edit on this worker. The
        // BSTR is retained through the call. Read back only while still safe.
        unsafe {
            field.SetValue(&next).map_err(|_| UNKNOWN)?;
            if !public_edit(&b.focus)
                || !b.focus.CurrentHasKeyboardFocus().is_ok_and(|v| v.as_bool())
                || field.CurrentValue().map_err(|_| UNKNOWN)? != next
            {
                return Err(UNKNOWN.into());
            }
        }
        Ok("Inserted text.".into())
    }
}

fn named<'a>(controls: &'a [Control], name: &str) -> Result<&'a Control> {
    if name.is_empty() {
        return Err(STALE.into());
    }
    unique(controls.iter().filter(|c| normal(&c.label) == name)).ok_or_else(|| STALE.into())
}

fn label(node: &Node, pid: i32) -> Result<Option<String>> {
    // SAFETY: metadata only. Never read the name of an edit or secret node.
    unsafe {
        if node.CurrentProcessId()? != pid
            || node.CurrentIsPassword()?.as_bool()
            || !node.CurrentIsEnabled()?.as_bool()
            || node.CurrentIsOffscreen()?.as_bool()
        {
            return Ok(None);
        }
        let value = node.CurrentName()?;
        if value.is_empty() || value.len() > 190 {
            return Ok(None);
        }
        let text = String::from_utf16(&value)?;
        let text = text.trim();
        Ok((!text.is_empty() && !text.chars().any(char::is_control)).then(|| text.to_owned()))
    }
}

fn action_for(node: &Node, role: UIA_CONTROLTYPE_ID) -> Result<Option<Action>> {
    if !matches!(
        role,
        UIA_ButtonControlTypeId
            | UIA_CheckBoxControlTypeId
            | UIA_HyperlinkControlTypeId
            | UIA_ListItemControlTypeId
            | UIA_MenuItemControlTypeId
            | UIA_RadioButtonControlTypeId
            | UIA_SplitButtonControlTypeId
            | UIA_TabItemControlTypeId
            | UIA_TreeItemControlTypeId
    ) {
        return Ok(None);
    }
    let has = |property| -> Result<bool> {
        // SAFETY: query only the availability bits requested by our cache.
        let value = unsafe { node.GetCachedPropertyValue(property)? };
        Ok(value.vt() == VT_BOOL && bool::try_from(&value)?)
    };
    Ok(if has(UIA_IsTogglePatternAvailablePropertyId)? {
        // SAFETY: the provider advertised Toggle on this checked control.
        let state = unsafe {
            node.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)?
                .CurrentToggleState()?
        };
        Some(Action::Toggle(state))
    } else if has(UIA_IsSelectionItemPatternAvailablePropertyId)? {
        Some(Action::Select)
    } else if has(UIA_IsInvokePatternAvailablePropertyId)? {
        Some(Action::Invoke)
    } else if has(UIA_IsExpandCollapsePatternAvailablePropertyId)? {
        Some(Action::Expand)
    } else {
        None
    })
}

fn selection(node: &Node) -> Result<IUIAutomationSelectionItemPattern> {
    // SAFETY: typed UIA pattern query on this worker.
    Ok(unsafe { node.GetCurrentPatternAs(UIA_SelectionItemPatternId)? })
}

fn public_edit(node: &Node) -> bool {
    // SAFETY: explicitly ignore the provider default. VT_UNKNOWN and failures
    // are insufficient evidence to allow reading or writing a windowless Edit.
    unsafe {
        node.CurrentControlType()
            .is_ok_and(|t| t == UIA_EditControlTypeId)
            && node
                .GetCurrentPropertyValueEx(UIA_IsPasswordPropertyId, true)
                .is_ok_and(|v| v.vt() == VT_BOOL && bool::try_from(&v) == Ok(false))
    }
}

fn writable_value(node: &Node) -> Result<IUIAutomationValuePattern> {
    // SAFETY: no value is read by this capability check.
    unsafe {
        let pattern = node.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)?;
        if pattern.CurrentIsReadOnly()?.as_bool() {
            return Err("That text field is read-only.".into());
        }
        Ok(pattern)
    }
}

fn appendable(node: &Node, field: &IUIAutomationValuePattern) -> Result<BSTR> {
    const MOVE_CARET: &str = "Place the caret at the end of a short, plain text field first.";
    // SAFETY: this exact focus and its ancestors were just checked. Never read
    // a document, a password, or a control other than that writable editor.
    unsafe {
        if !public_edit(node)
            || !node.CurrentHasKeyboardFocus()?.as_bool()
            || field.CurrentIsReadOnly()?.as_bool()
        {
            return Err(CHANGED.into());
        }
        let value = field.CurrentValue()?;
        if !value.is_empty() {
            if value.len() > 8192 || String::from_utf16(&value)?.chars().any(char::is_control) {
                return Err(MOVE_CARET.into());
            }
            let text = node
                .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .map_err(|_| MOVE_CARET)?;
            let ranges = text.GetSelection()?;
            if ranges.Length()? != 1 {
                return Err(MOVE_CARET.into());
            }
            let caret = ranges.GetElement(0)?;
            let doc = text.DocumentRange()?;
            let end = TextPatternRangeEndpoint_End;
            if caret.CompareEndpoints(TextPatternRangeEndpoint_Start, &caret, end)? != 0
                || caret.CompareEndpoints(end, &doc, end)? != 0
                || doc.GetText(8193)? != value
            {
                return Err(MOVE_CARET.into());
            }
        }
        Ok(value)
    }
}
