//! Snapshot-scoped capabilities. Only handles, public identity and selection offsets
//! survive an observation. All validation and read-back use fresh provider calls.
#![forbid(unsafe_code)]
use super::{AxAttr as A, AxAttrValue as V, AxError as E, *};
use crate::desktop::Bounds;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

mod calculator;
type Resolved<'a, H> = (&'a Binding<H>, &'a Window<H>);

// Unique across adapters too: an ID from a different client must not alias slot zero.
fn generation() -> SnapshotId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    SnapshotId(NEXT.fetch_add(1, Ordering::Relaxed))
}
#[derive(Clone)]
pub(super) struct Window<H> {
    pub app: H,
    pub node: H,
    pub pid: i32,
    pub info: WindowInfo,
}
#[derive(Clone)]
pub(super) struct Binding<H> {
    pub node: H,
    pub identity: ElementIdentity,
    pub window: WindowId,
    pub parent: Option<ElementId>,
    pub depth: usize,
    slot: usize,
    pub range: Option<TextRange>,
}

pub struct MacAxAdapter<P: AxProvider, C: AxClock = SystemClock> {
    pub(super) provider: P,
    pub(super) clock: C,
    pub(super) limits: AxLimits,
    windows: HashMap<WindowId, Window<P::Element>>,
    calculator: Option<calculator::Pad<P::Element>>,
    pub(super) elements: HashMap<ElementId, Binding<P::Element>>,
}
fn optional<T>(op: &str, r: std::result::Result<T, AxStatus>) -> AxResult<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(s) if s.is_permanent_read_miss() => Ok(None),
        Err(s) => Err(E::read(op, s)),
    }
}
fn clean(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty() && s.len() <= 1024 && t.len() <= 768 && !s.chars().any(char::is_control))
        .then(|| t.into())
}
// One node, one read pass. Never prefetch text, selection, or even labels
// before checking the role and protection attributes.
struct ReadCache<H>(HashMap<A, V<H>>);
impl<H> ReadCache<H> {
    fn text(&self, a: A) -> Option<String> {
        match self.0.get(&a) {
            Some(V::String(s)) => clean(s),
            _ => None,
        }
    }
    fn flag(&self, a: A) -> AxResult<Option<bool>> {
        match self.0.get(&a) {
            Some(V::Bool(b)) => Ok(Some(*b)),
            None => Ok(None),
            _ => Err(E::stale()),
        }
    }
    fn bounds(&self) -> Option<Bounds> {
        let (V::Point { x, y }, V::Size { w, h }) =
            (self.0.get(&A::Position)?, self.0.get(&A::Size)?)
        else {
            return None;
        };
        if ![x, y, w, h].iter().all(|n| n.is_finite())
            || x.abs() > 131072.
            || y.abs() > 131072.
            || !(1.0..=32768.0).contains(w)
            || !(1.0..=32768.0).contains(h)
        {
            return None;
        }
        Bounds::checked(
            x.round() as i32,
            y.round() as i32,
            w.round() as i32,
            h.round() as i32,
        )
    }
}
struct Guard {
    role: String,
    subrole: Option<String>,
    protected: bool,
    hidden: bool,
}
impl<P: AxProvider, C: AxClock> MacAxAdapter<P, C> {
    pub fn with_provider_and_clock(provider: P, clock: C, mut limits: AxLimits) -> Self {
        limits.max_nodes = limits.max_nodes.min(4096);
        limits.max_depth = limits.max_depth.min(128);
        limits.max_ancestor_hops = limits.max_ancestor_hops.min(128);
        Self {
            provider,
            clock,
            limits,
            windows: HashMap::new(),
            calculator: None,
            elements: HashMap::new(),
        }
    }
    pub fn provider(&self) -> &P {
        &self.provider
    }
    pub fn provider_mut(&mut self) -> &mut P {
        &mut self.provider
    }
    pub fn check_trusted(&self) -> AxResult<()> {
        if self.provider.is_trusted() {
            Ok(())
        } else {
            Err(E::read("trust", AxStatus::ApiDisabled))
        }
    }
    pub(super) fn timeout(&self, n: &P::Element, d: Duration) -> AxResult<()> {
        self.provider
            .set_messaging_timeout(n, d)
            .map_err(|s| E::read("timeout", s))
    }
    pub(super) fn pid(&self, n: &P::Element) -> AxResult<i32> {
        self.provider.pid(n).map_err(|s| E::read("pid", s))
    }
    fn read(&self, n: &P::Element, a: A) -> AxResult<Option<V<P::Element>>> {
        self.timeout(n, self.limits.read_timeout)?;
        optional(a.as_str(), self.provider.copy_attribute(n, a))
    }
    fn batch(&self, n: &P::Element, attrs: &[A]) -> AxResult<ReadCache<P::Element>> {
        self.timeout(n, self.limits.read_timeout)?;
        let values = self
            .provider
            .copy_multiple_attributes(n, attrs)
            .map_err(|s| E::read("attributes", s))?;
        if values.len() != attrs.len() {
            return Err(E::stale());
        }
        let mut cache = HashMap::new();
        for ((a, v), expected) in values.into_iter().zip(attrs) {
            if a != *expected {
                return Err(E::stale());
            }
            if let Some(value) = optional(a.as_str(), v)? {
                cache.insert(a, value);
            }
        }
        Ok(ReadCache(cache))
    }
    fn element(&self, n: &P::Element, a: A) -> AxResult<Option<P::Element>> {
        match self.read(n, a)? {
            Some(V::Element(e)) => Ok(Some(e)),
            None => Ok(None),
            _ => Err(E::stale()),
        }
    }
    fn list(&self, n: &P::Element, a: A) -> AxResult<Option<Vec<P::Element>>> {
        match self.read(n, a)? {
            Some(V::Elements(v)) => Ok(Some(v)),
            None => Ok(None),
            _ => Err(E::stale()),
        }
    }
    fn guard(&self, n: &P::Element) -> AxResult<Guard> {
        let c = self.batch(
            n,
            &[A::Role, A::Subrole, A::ContainsProtectedContent, A::Hidden],
        )?;
        let role = c.text(A::Role).ok_or_else(E::stale)?;
        let subrole = c.text(A::Subrole);
        if c.0.contains_key(&A::Subrole) && subrole.is_none() {
            return Err(E::stale());
        }
        let protected = super::protected(&role, subrole.as_deref().unwrap_or_default())
            || c.flag(A::ContainsProtectedContent)?.unwrap_or(false);
        Ok(Guard {
            role,
            subrole,
            protected,
            hidden: c.flag(A::Hidden)?.unwrap_or(false),
        })
    }
    fn valid_pid(&self, pid: i32) -> AxResult<()> {
        if pid <= 0 || pid == self.provider.own_pid() {
            Err(E::invalid())
        } else {
            Ok(())
        }
    }
    fn front_app(&self) -> AxResult<P::Element> {
        let system = self
            .provider
            .system_wide()
            .map_err(|s| E::read("system", s))?;
        self.element(&system, A::FocusedApplication)?
            .ok_or(E::NoFocusedApplication)
    }
    fn deadline(&self, start: Duration) -> AxResult<()> {
        let elapsed = self.clock.now().saturating_sub(start);
        if elapsed >= self.limits.deadline {
            Err(E::Timeout {
                operation: "enumeration".into(),
                elapsed_ms: elapsed.as_millis() as u64,
            })
        } else {
            Ok(())
        }
    }
    fn window_info(
        &self,
        node: &P::Element,
        id: WindowId,
        pid: i32,
        g: Guard,
    ) -> AxResult<WindowInfo> {
        let c = self.batch(
            node,
            &[A::Minimized, A::Position, A::Size, A::Focused, A::Main],
        )?;
        let title = if g.protected {
            "Protected window".into()
        } else {
            self.batch(node, &[A::Title])?
                .text(A::Title)
                .unwrap_or_else(|| format!("App {pid}"))
        };
        Ok(WindowInfo {
            id,
            pid,
            role: g.role,
            subrole: g.subrole,
            title,
            bounds: c.bounds(),
            focused: c.flag(A::Focused)?.unwrap_or(false),
            main: c.flag(A::Main)?.unwrap_or(false),
            minimized: c.flag(A::Minimized)?.unwrap_or(false),
            hidden: g.hidden,
            protected: g.protected,
        })
    }
    pub fn enumerate_windows(
        &mut self,
        scope: WindowScope,
    ) -> AxResult<EnumerationResult<WindowInfo>> {
        self.windows.clear();
        self.elements.clear();
        self.check_trusted()?;
        let start = self.clock.now();
        let snapshot = generation();
        let app = match scope {
            WindowScope::FocusedApplication => self.front_app()?,
            WindowScope::ApplicationPid(pid) => {
                self.valid_pid(pid)?;
                self.provider
                    .application(pid)
                    .map_err(|s| E::read("application", s))?
            }
        };
        let pid = self.pid(&app)?;
        self.valid_pid(pid)?;
        if let WindowScope::ApplicationPid(expected) = scope
            && expected != pid
        {
            return Err(E::stale());
        }
        let mut nodes = self.list(&app, A::Windows)?.unwrap_or_default();
        let main = self.element(&app, A::MainWindow)?;
        let focused = self.element(&app, A::FocusedWindow)?;
        nodes.extend(main.clone());
        nodes.extend(focused.clone());
        if let Some(e) = self.element(&app, A::FocusedUiElement)?
            && self.pid(&e)? == pid
        {
            nodes.extend(self.element(&e, A::Window)?);
        }
        nodes.extend(self.list(&app, A::Children)?.unwrap_or_default());
        let mut seen = HashSet::new();
        let mut entries = HashMap::new();
        let mut items = vec![];
        let mut reason = None;
        for node in nodes {
            if node == app || !seen.insert(node.clone()) {
                continue;
            }
            if seen.len() > self.limits.max_nodes {
                reason = Some(TruncationReason::MaxNodes);
                break;
            }
            if self.deadline(start).is_err() {
                reason = Some(TruncationReason::Deadline);
                break;
            }
            if self.pid(&node)? != pid {
                continue;
            }
            let g = self.guard(&node)?;
            if !matches!(g.role.as_str(), "AXWindow" | "AXSheet") {
                continue;
            }
            let id = WindowId {
                snapshot,
                ordinal: items.len() as u32,
            };
            let mut info = self.window_info(&node, id, pid, g)?;
            if main.is_some() {
                info.main = main.as_ref() == Some(&node)
            }
            if focused.is_some() {
                info.focused = focused.as_ref() == Some(&node)
            }
            entries.insert(
                id,
                Window {
                    app: app.clone(),
                    node,
                    pid,
                    info: info.clone(),
                },
            );
            items.push(info);
        }
        let result = self.finish(snapshot, items, seen.len(), start, reason)?;
        self.windows = entries;
        Ok(result)
    }
    fn finish<T>(
        &self,
        snapshot: SnapshotId,
        items: Vec<T>,
        visited_nodes: usize,
        start: Duration,
        mut reason: Option<TruncationReason>,
    ) -> AxResult<EnumerationResult<T>> {
        if let Err(e) = self.deadline(start) {
            if self.limits.truncation == TruncationPolicy::Error {
                return Err(e);
            }
            reason = Some(TruncationReason::Deadline);
        }
        if let Some(r) = reason
            && self.limits.truncation == TruncationPolicy::Error
        {
            return Err(E::TreeLimitExceeded {
                visited: visited_nodes,
                limit: if r == TruncationReason::MaxDepth {
                    self.limits.max_depth
                } else {
                    self.limits.max_nodes
                },
            });
        }
        Ok(EnumerationResult {
            snapshot,
            items,
            visited_nodes,
            truncated: reason.is_some(),
            truncation_reason: reason,
        })
    }
}

fn editor(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXSearchField" | "AXTextArea" | "AXComboBox" | "AXWebArea"
    )
}
impl ElementState {
    pub(super) fn identity(&self) -> ElementIdentity {
        ElementIdentity {
            pid: self.pid,
            role: self.role.clone(),
            subrole: self.subrole.clone(),
            label: self.label.clone(),
            identifier: self.identifier.clone(),
        }
    }
}
impl<P: AxProvider, C: AxClock> MacAxAdapter<P, C> {
    fn settable(&self, n: &P::Element, a: A) -> AxResult<bool> {
        self.timeout(n, self.limits.read_timeout)?;
        Ok(optional(a.as_str(), self.provider.is_attribute_settable(n, a))?.unwrap_or(false))
    }
    fn actions(&self, n: &P::Element) -> AxResult<Vec<String>> {
        self.timeout(n, self.limits.read_timeout)?;
        Ok(optional("actions", self.provider.copy_action_names(n))?.unwrap_or_default())
    }
    fn range(&self, n: &P::Element) -> AxResult<Option<TextRange>> {
        Ok(match self.read(n, A::SelectedTextRange)? {
            Some(V::RawRange { location, length }) => TextRange::checked(location, length),
            _ => None,
        })
    }
    pub(super) fn bounds(&self, n: &P::Element) -> AxResult<Option<Bounds>> {
        Ok(self.batch(n, &[A::Position, A::Size])?.bounds())
    }
    fn children(&self, n: &P::Element, role: &str) -> AxResult<Vec<P::Element>> {
        if let Some(v) = self.list(n, A::VisibleChildren)? {
            return Ok(v);
        }
        if matches!(role, "AXTable" | "AXList" | "AXOutline")
            && let Some(v) = self.list(n, A::Rows)?
        {
            return Ok(v);
        }
        if let Some(v) = self.list(n, A::Children)? {
            return Ok(v);
        }
        Ok(self.list(n, A::Contents)?.unwrap_or_default())
    }
    fn current_window(&self, id: WindowId) -> AxResult<&Window<P::Element>> {
        let w = self
            .windows
            .get(&id)
            .ok_or(E::WindowNotFound { window_id: id })?;
        if self.pid(&w.node)? != w.pid || self.pid(&w.app)? != w.pid {
            return Err(E::stale());
        }
        let g = self.guard(&w.node)?;
        if g.protected || w.info.protected {
            return Err(E::protected());
        }
        if g.role != w.info.role || g.subrole != w.info.subrole || g.hidden != w.info.hidden {
            return Err(E::stale());
        }
        let title = self
            .batch(&w.node, &[A::Title])?
            .text(A::Title)
            .unwrap_or_else(|| format!("App {}", w.pid));
        if title != w.info.title {
            return Err(E::stale());
        }
        Ok(w)
    }
    fn front(&self, w: &Window<P::Element>) -> AxResult<()> {
        self.check_trusted()?;
        if self.front_app()? != w.app
            || self.element(&w.app, A::FocusedWindow)?.as_ref() != Some(&w.node)
        {
            return Err(E::stale());
        }
        Ok(())
    }
    // AXWindow by itself is not enough: a protected intermediate group must
    // stop the read. Walk actual parents, not just the enumerated child list.
    pub(super) fn ancestry(
        &self,
        node: &P::Element,
        window: &P::Element,
        pid: i32,
    ) -> AxResult<Vec<P::Element>> {
        let mut seen = HashSet::new();
        let mut path = vec![];
        let mut n = node.clone();
        for depth in 0..=self.limits.max_ancestor_hops {
            if !seen.insert(n.clone()) {
                return Err(E::CycleDetected { depth });
            }
            if self.pid(&n)? != pid {
                return Err(E::stale());
            }
            let guard = self.guard(&n)?;
            if guard.protected {
                return Err(E::protected());
            }
            if guard.hidden {
                return Err(E::stale());
            }
            path.push(n.clone());
            if &n == window {
                return Ok(path);
            }
            n = self.element(&n, A::Parent)?.ok_or_else(E::stale)?;
        }
        Err(E::TreeLimitExceeded {
            visited: path.len(),
            limit: self.limits.max_ancestor_hops,
        })
    }
    fn state(
        &self,
        n: &P::Element,
        mut state: ElementState,
        policy: ReadPolicy,
        voice: bool,
    ) -> AxResult<ElementState> {
        let c = self.batch(
            n,
            &[
                A::Title,
                A::Description,
                A::Help,
                A::PlaceholderValue,
                A::Identifier,
                A::Enabled,
                A::Focused,
            ],
        )?;
        state.title = c.text(A::Title);
        state.description = c.text(A::Description);
        state.help = c.text(A::Help);
        state.placeholder = c.text(A::PlaceholderValue);
        state.identifier = c.text(A::Identifier);
        state.enabled = c.flag(A::Enabled)?;
        state.focused = c.flag(A::Focused)?;
        let field = editor(&state.role);
        state.label = if field {
            state
                .title
                .clone()
                .or_else(|| state.placeholder.clone())
                .or_else(|| state.description.clone())
                .or_else(|| Some("Text field".into()))
        } else {
            state
                .title
                .clone()
                .or_else(|| state.description.clone())
                .or_else(|| state.help.clone())
        };
        // An explicit value read must not cross a live identity change.
        // During discovery the new snapshot has no entries yet.
        if let Some(bound) = self.elements.get(&state.id)
            && bound.identity != state.identity()
        {
            return Err(E::stale());
        }
        if field || !voice {
            state.settable.focused = self.settable(n, A::Focused)?;
            state.settable.selected_text = self.settable(n, A::SelectedText)?;
        }
        state.editable = field
            && state.enabled != Some(false)
            && state.settable.focused
            && state.settable.selected_text;
        if voice {
            return Ok(state);
        }
        let other = self.batch(
            n,
            &[
                A::RoleDescription,
                A::Position,
                A::Size,
                A::Selected,
                A::Expanded,
            ],
        )?;
        state.bounds = other.bounds();
        state.role_description = other.text(A::RoleDescription);
        state.selected = other.flag(A::Selected)?;
        state.expanded = other.flag(A::Expanded)?;
        state.settable.value = self.settable(n, A::Value)?;
        state.settable.selected_text_range = self.settable(n, A::SelectedTextRange)?;
        state.settable.main = self.settable(n, A::Main)?;
        state.settable.minimized = self.settable(n, A::Minimized)?;
        state.actions = self.actions(n)?;
        let with_value = policy == ReadPolicy::IncludePublicValue;
        if field || with_value {
            let w = self.current_window(state.window_id.ok_or_else(E::invalid)?)?;
            self.ancestry(n, &w.node, w.pid)?;
            if field {
                state.selected_range = self.range(n)?;
            }
            if with_value {
                use AxValueSummary as S;
                state.value = match self.read(n, A::Value)? {
                    Some(V::String(s)) if s.len() <= 16384 => Some(S::Text(s)),
                    Some(V::Int(i)) => Some(S::Int(i)),
                    Some(V::Float(f)) if f.is_finite() => Some(S::Float(f)),
                    Some(V::Bool(b)) => Some(S::Bool(b)),
                    _ => None,
                };
                if matches!(
                    state.role.as_str(),
                    "AXCheckBox" | "AXRadioButton" | "AXSwitch" | "AXTab"
                ) {
                    let code = match &state.value {
                        Some(S::Text(s)) => s.parse::<i64>().ok(),
                        Some(S::Bool(b)) => Some(i64::from(*b)),
                        Some(S::Int(i)) => Some(*i),
                        Some(S::Float(f)) if f.fract() == 0. => Some(*f as i64),
                        _ => None,
                    };
                    state.checked = match code {
                        Some(0) => Some(CheckedState::Unchecked),
                        Some(1) => Some(CheckedState::Checked),
                        Some(2) => Some(CheckedState::Mixed),
                        _ => None,
                    };
                }
            }
        }
        Ok(state)
    }
    pub fn enumerate_controls(
        &mut self,
        window: WindowId,
        policy: ReadPolicy,
    ) -> AxResult<EnumerationResult<ControlNode>> {
        self.walk(window, policy, false)
    }
    pub(super) fn walk(
        &mut self,
        window: WindowId,
        policy: ReadPolicy,
        voice: bool,
    ) -> AxResult<EnumerationResult<ControlNode>> {
        self.elements.clear();
        self.check_trusted()?;
        let start = self.clock.now();
        let snapshot = generation();
        let w = self.current_window(window)?;
        let mut items: Vec<ControlNode> = vec![];
        let mut bindings = HashMap::new();
        if w.info.hidden {
            return self.finish(snapshot, items, 0, start, None);
        }
        let focused = self.element(&w.app, A::FocusedWindow)?;
        let front = self.front_app()?;
        let mut queue = VecDeque::new();
        let mut seen = HashSet::from([w.node.clone()]);
        let mut reason = None;
        let mut visited = 0;
        let mut pending = Some((w.node.clone(), w.info.role.clone(), None, 0usize));
        loop {
            if self.deadline(start).is_err() {
                reason = Some(TruncationReason::Deadline);
                break;
            }
            if let Some((parent, role, id, depth)) = pending.take() {
                for (slot, child) in self.children(&parent, &role)?.into_iter().enumerate() {
                    if !seen.insert(child.clone()) {
                        if child == w.node {
                            return Err(E::CycleDetected { depth });
                        }
                        let mut cursor: Option<ElementId> = id;
                        while let Some(p) = cursor {
                            let b: &Binding<P::Element> = &bindings[&p];
                            if b.node == child {
                                return Err(E::CycleDetected { depth });
                            }
                            cursor = b.parent;
                        }
                        continue;
                    }
                    if depth >= self.limits.max_depth {
                        reason = Some(TruncationReason::MaxDepth);
                        break;
                    }
                    if seen.len() - 1 > self.limits.max_nodes {
                        reason = Some(TruncationReason::MaxNodes);
                        break;
                    }
                    queue.push_back((child, id, depth + 1, slot));
                }
                if reason.is_some() && self.limits.truncation == TruncationPolicy::Error {
                    break;
                }
            }
            let Some((node, parent, depth, slot)) = queue.pop_front() else {
                break;
            };
            visited += 1;
            if self.pid(&node)? != w.pid {
                continue;
            }
            let g = self.guard(&node)?;
            if g.protected || g.hidden {
                continue;
            }
            if self.deadline(start).is_err() {
                reason = Some(TruncationReason::Deadline);
                break;
            }
            // A stale visible-children list can flatten a protected subtree.
            // Never ask for labels if the advertised parent disagrees.
            let expected_parent = parent.map_or(&w.node, |p| &bindings[&p].node);
            if self.element(&node, A::Parent)?.as_ref() != Some(expected_parent) {
                continue;
            }
            let id = ElementId {
                snapshot,
                ordinal: items.len() as u32,
            };
            let state = self.state(
                &node,
                g.blank(id, w.pid, window, parent, depth),
                policy,
                voice,
            )?;
            if !matches!(
                state.role.as_str(),
                "AXTextField"
                    | "AXSearchField"
                    | "AXTextArea"
                    | "AXComboBox"
                    | "AXStaticText"
                    | "AXImage"
            ) && reason != Some(TruncationReason::MaxNodes)
            {
                pending = Some((node.clone(), state.role.clone(), Some(id), depth));
            }
            if let Some(p) = parent {
                items[p.ordinal as usize].child_ids.push(id)
            }
            bindings.insert(
                id,
                Binding {
                    node,
                    slot,
                    identity: state.identity(),
                    window,
                    parent,
                    depth,
                    range: state.selected_range,
                },
            );
            items.push(ControlNode {
                state,
                child_ids: vec![],
            });
        }
        if front != self.front_app()? || focused != self.element(&w.app, A::FocusedWindow)? {
            return Err(E::stale());
        }
        self.current_window(window)?;
        let result = self.finish(snapshot, items, visited, start, reason)?;
        self.elements = bindings;
        Ok(result)
    }
    fn resolve(&self, id: ElementId) -> AxResult<Resolved<'_, P::Element>> {
        self.check_trusted()?;
        let b = self.elements.get(&id).ok_or_else(E::stale)?;
        let w = self.current_window(b.window)?;
        let path = self.ancestry(&b.node, &w.node, w.pid)?;
        if let Some(parent) = b.parent
            && path.get(1) != self.elements.get(&parent).map(|p| &p.node)
        {
            return Err(E::stale());
        }
        Ok((b, w))
    }
    pub fn inspect_element(&self, id: ElementId, policy: ReadPolicy) -> AxResult<ElementState> {
        let (b, w) = self.resolve(id)?;
        let g = self.guard(&b.node)?;
        if g.protected {
            return Err(E::protected());
        }
        let s = self.state(
            &b.node,
            g.blank(id, w.pid, b.window, b.parent, b.depth),
            policy,
            false,
        )?;
        if b.identity != s.identity() {
            return Err(E::stale());
        }
        Ok(s)
    }
}
impl Guard {
    fn blank(
        self,
        id: ElementId,
        pid: i32,
        window: WindowId,
        parent_id: Option<ElementId>,
        depth: usize,
    ) -> ElementState {
        ElementState {
            id,
            pid,
            window_id: Some(window),
            parent_id,
            depth,
            role: self.role,
            subrole: self.subrole,
            role_description: None,
            identifier: None,
            title: None,
            description: None,
            placeholder: None,
            help: None,
            label: None,
            enabled: None,
            focused: None,
            hidden: Some(self.hidden),
            selected: None,
            expanded: None,
            checked: None,
            protected: self.protected,
            editable: false,
            settable: Default::default(),
            value: None,
            bounds: None,
            actions: vec![],
            selected_range: None,
        }
    }
}
pub(super) fn focus_failure(sent: bool) -> E {
    E::FocusFailed {
        reason: "Focus not verified".into(),
        disposition: if sent {
            DeliveryDisposition::Uncertain
        } else {
            DeliveryDisposition::NotDelivered
        },
    }
}
fn uncertain(operation: &str, status: AxStatus) -> E {
    E::DeliveryUncertain {
        operation: operation.into(),
        status,
        reason: "Inspect the target before retrying".into(),
    }
}
fn focus_status(status: AxStatus) -> E {
    if !status.proves_not_delivered() {
        uncertain("focus", status)
    } else if matches!(
        status,
        AxStatus::ApiDisabled | AxStatus::InvalidUiElement | AxStatus::IllegalArgument
    ) {
        E::read("focus", status)
    } else {
        focus_failure(false)
    }
}
impl<P: AxProvider, C: AxClock> MacAxAdapter<P, C> {
    fn prepare(&self, n: &P::Element) -> AxResult<()> {
        self.check_trusted()?;
        self.timeout(n, self.limits.mutation_timeout)
    }
    fn validate(&self, id: ElementId) -> AxResult<ElementState> {
        let (b, w) = self.resolve(id)?;
        self.front(w)?;
        // Check the original slot too: identical names must not allow a moved
        // handle (or an orphan still reporting the old parent) to be invoked.
        let mut next = Some(b);
        while let Some(item) = next {
            let parent = item.parent.and_then(|p| self.elements.get(&p));
            let (n, role) = parent.map_or((&w.node, &w.info.role), |p| (&p.node, &p.identity.role));
            if self.children(n, role)?.get(item.slot) != Some(&item.node) {
                return Err(E::stale());
            }
            next = parent;
        }
        let g = self.guard(&b.node)?;
        if g.protected {
            return Err(E::protected());
        }
        let s = self.state(
            &b.node,
            g.blank(id, w.pid, b.window, b.parent, b.depth),
            ReadPolicy::PublicMetadataOnly,
            true,
        )?;
        if s.identity() != b.identity || s.hidden == Some(true) {
            return Err(E::stale());
        }
        if s.enabled == Some(false) {
            return Err(E::ElementDisabled { id });
        }
        Ok(s)
    }
    /// Consumes the active control snapshot on any attempted action. A successful
    /// AX result acknowledges dispatch, not an application-specific side effect.
    pub fn invoke_action(&mut self, id: ElementId, action: AxAction) -> AxResult<ActionOutcome> {
        self.validate(id)?;
        let (b, w) = self.resolve(id)?;
        let n = b.node.clone();
        let available = self.actions(&n)?;
        let action = match action {
            AxAction::Named(s) => s,
            AxAction::Default => ["AXPress", "AXConfirm", "AXPick"]
                .into_iter()
                .find(|s| available.iter().any(|a| a == s))
                .unwrap_or("AXPress")
                .into(),
        };
        let unsupported = || E::UnsupportedAction {
            id,
            action: action.clone(),
            available: available.clone(),
        };
        if !available.contains(&action) || clean(&action).as_ref() != Some(&action) {
            return Err(unsupported());
        }
        self.front(w)?;
        self.prepare(&n)?;
        self.elements.clear();
        self.provider
            .perform_action(&n, &action)
            .map_err(|s| match s {
                AxStatus::NotImplemented | AxStatus::ActionUnsupported => unsupported(),
                _ if !s.proves_not_delivered() => uncertain("action", s),
                _ => E::read("action", s),
            })?;
        Ok(ActionOutcome {
            element_id: id,
            action,
            disposition: DeliveryDisposition::Delivered,
        })
    }
    pub fn focus_window(&mut self, id: WindowId) -> AxResult<FocusOutcome> {
        self.check_trusted()?;
        let w = self.current_window(id)?.clone();
        if w.info.hidden || self.batch(&w.node, &[A::Minimized])?.flag(A::Minimized)? == Some(true)
        {
            return Err(focus_failure(false));
        }
        let raise = self.actions(&w.node)?.iter().any(|a| a == "AXRaise");
        let attr = if self.settable(&w.node, A::Main)? {
            Some(A::Main)
        } else if self.settable(&w.node, A::Focused)? {
            Some(A::Focused)
        } else {
            None
        };
        if !raise && attr.is_none() {
            return Err(focus_failure(false));
        }
        self.elements.clear();
        if raise {
            self.prepare(&w.node)?;
            self.provider
                .perform_action(&w.node, "AXRaise")
                .map_err(focus_status)?;
        }
        if let Some(a) = attr {
            let set = || {
                self.current_window(id)?;
                if !self.settable(&w.node, a)? {
                    return Err(focus_failure(false));
                }
                self.prepare(&w.node)?;
                self.provider
                    .set_attribute(&w.node, a, AxWriteValue::Bool(true))
                    .map_err(focus_status)
            };
            set().map_err(|e| if raise { focus_failure(true) } else { e })?;
        }
        self.front(&w)
            .and_then(|_| self.current_window(id))
            .map_err(|_| focus_failure(true))?;
        Ok(FocusOutcome {
            pid: w.pid,
            verified: true,
            focused_role: Some(w.info.role),
        })
    }
    pub fn focus_element(&mut self, id: ElementId) -> AxResult<FocusOutcome> {
        self.focus_with_handle(id).map(|(outcome, _)| outcome)
    }

    // Preserve the verified native editor (including a nested field editor).
    // A second foreground lookup alone could select an unrelated sibling.
    pub(super) fn focus_with_handle(
        &mut self,
        id: ElementId,
    ) -> AxResult<(FocusOutcome, P::Element)> {
        let state = self.validate(id)?;
        let field = editor(&state.role);
        if field && !state.editable {
            return Err(E::NotEditable {
                id: Some(id),
                reason: "Read-only editor".into(),
            });
        }
        let (b, w) = self.resolve(id)?;
        let w = w.clone();
        let n = b.node.clone();
        if !self.settable(&n, A::Focused)? {
            return Err(focus_failure(false));
        }
        self.front(&w)?;
        self.prepare(&n)?;
        self.elements.clear();
        self.provider
            .set_attribute(&n, A::Focused, AxWriteValue::Bool(true))
            .map_err(focus_status)?;
        let verify = || {
            self.front(&w)?;
            let active = self
                .element(&w.app, A::FocusedUiElement)?
                .ok_or_else(E::stale)?;
            let path = self.ancestry(&active, &w.node, w.pid)?;
            if !path
                .iter()
                .take(self.limits.max_focus_child_depth.saturating_add(1))
                .any(|p| p == &n)
            {
                return Err(E::stale());
            }
            let g = self.guard(&active)?;
            if g.protected
                || (field
                    && (!editor(&g.role)
                        || self.batch(&active, &[A::Enabled])?.flag(A::Enabled)? == Some(false)
                        || !self.settable(&active, A::SelectedText)?
                        || self.range(&active)?.is_none()))
            {
                return Err(E::stale());
            }
            Ok((
                FocusOutcome {
                    pid: w.pid,
                    verified: true,
                    focused_role: Some(g.role),
                },
                active,
            ))
        };
        verify().map_err(|_| focus_failure(true))
    }
}

fn readonly(id: Option<ElementId>) -> E {
    E::NotEditable {
        id,
        reason: "No writable insertion point".into(),
    }
}
fn failed_text(id: Option<ElementId>, disposition: DeliveryDisposition) -> E {
    E::TextEntryFailed {
        id,
        reason: "Write or verification failed".into(),
        disposition,
    }
}
impl<P: AxProvider, C: AxClock> MacAxAdapter<P, C> {
    fn focused(&self, w: &Window<P::Element>, node: &P::Element) -> AxResult<Guard> {
        self.front(w)?;
        if self.element(&w.app, A::FocusedUiElement)?.as_ref() != Some(node) {
            return Err(E::stale());
        }
        self.ancestry(node, &w.node, w.pid)?;
        let g = self.guard(node)?;
        if g.protected {
            return Err(E::protected());
        }
        Ok(g)
    }
    pub fn read_selected_text(&self, id: ElementId) -> AxResult<String> {
        let (b, w) = self.resolve(id)?;
        let s = self.inspect_element(id, ReadPolicy::PublicMetadataOnly)?;
        if b.range != s.selected_range {
            return Err(E::stale());
        }
        self.selection_text(w, &b.node, b.range)
    }
    pub(super) fn selection_text(
        &self,
        w: &Window<P::Element>,
        node: &P::Element,
        expected: Option<TextRange>,
    ) -> AxResult<String> {
        let sample = || {
            let g = self.focused(w, node)?;
            if !editor(&g.role) && g.role != "AXStaticText" {
                return Err(readonly(None));
            }
            let r = self
                .range(node)?
                .filter(|r| (1..=crate::desktop::SELECTION_MAX).contains(&r.length))
                .ok_or_else(|| readonly(None))?;
            if expected.is_some_and(|old| old != r) {
                return Err(E::stale());
            }
            let Some(V::String(text)) = self.read(node, A::SelectedText)? else {
                return Err(E::stale());
            };
            if text.encode_utf16().count() != r.length {
                return Err(E::stale());
            }
            Ok((r, text))
        };
        let one = sample()?;
        if one != sample()? {
            return Err(E::stale());
        }
        self.focused(w, node)?;
        Ok(one.1)
    }
    pub fn enter_text(
        &mut self,
        id: ElementId,
        text: &str,
        mode: TextEntryMode,
    ) -> AxResult<TextEntryOutcome> {
        self.check_trusted()?;
        Self::valid_text(text)?;
        let s = self.validate(id)?;
        if !editor(&s.role) || (mode == TextEntryMode::ReplaceSelection && !s.editable) {
            return Err(readonly(Some(id)));
        }
        let (b, w) = self.resolve(id)?;
        let b = b.clone();
        let w = w.clone();
        let caret_after = self.write_text(&w, &b.node, b.range, Some(id), text, mode)?;
        Ok(TextEntryOutcome {
            element_id: id,
            mode,
            utf16_units_written: text.encode_utf16().count(),
            caret_after,
            verified: true,
        })
    }
    fn valid_text(text: &str) -> AxResult<()> {
        if text.is_empty() || text.len() > 16384 || text.chars().any(char::is_control) {
            return Err(E::InvalidTextInput {
                reason: "Empty, overlong or control text".into(),
            });
        }
        Ok(())
    }
    pub(super) fn write_text(
        &mut self,
        w: &Window<P::Element>,
        node: &P::Element,
        prior: Option<TextRange>,
        id: Option<ElementId>,
        text: &str,
        mode: TextEntryMode,
    ) -> AxResult<Option<TextRange>> {
        Self::valid_text(text)?;
        let attr = match mode {
            TextEntryMode::ReplaceSelection => A::SelectedText,
            TextEntryMode::ReplaceAll => A::Value,
        };
        let g = self.focused(w, node)?;
        if !editor(&g.role)
            || self.batch(node, &[A::Enabled])?.flag(A::Enabled)? == Some(false)
            || !self.settable(node, attr)?
        {
            return Err(readonly(id));
        }
        let range = self.range(node)?;
        if prior != range {
            return Err(E::stale());
        }
        let expected = if mode == TextEntryMode::ReplaceSelection {
            Some(
                range
                    .and_then(|r| r.end_after(text))
                    .ok_or_else(|| readonly(id))?,
            )
        } else {
            None
        };
        self.focused(w, node)?;
        if self.range(node)? != range {
            return Err(E::stale());
        }
        self.prepare(node)?;
        self.elements.clear();
        self.provider
            .set_attribute(node, attr, AxWriteValue::String(text.into()))
            .map_err(|s| match s {
                AxStatus::ApiDisabled | AxStatus::InvalidUiElement | AxStatus::IllegalArgument => {
                    E::read("text", s)
                }
                _ if !s.proves_not_delivered() => uncertain("text", s),
                _ => failed_text(id, DeliveryDisposition::NotDelivered),
            })?;
        // A failed postcondition is not permission to repeat a write, even
        // if the error on the subsequent read is normally a permanent miss.
        let verify = || {
            let post = self.focused(w, node)?;
            if g.role != post.role || g.subrole != post.subrole {
                return Err(E::stale());
            }
            if let Some(caret) = expected {
                if self.range(node)? != Some(caret) {
                    return Err(E::stale());
                }
            } else if !matches!(self.read(node, A::Value)?, Some(V::String(s)) if s == text) {
                return Err(E::stale());
            }
            self.front(w)?;
            Ok(expected)
        };
        verify().map_err(|_| failed_text(id, DeliveryDisposition::Uncertain))
    }
}

#[derive(Clone)]
pub(super) struct Active<H> {
    pub window: Window<H>,
    pub field: H,
    pub role: String,
    pub subrole: Option<String>,
    pub secure: bool,
    pub range: Option<TextRange>,
}
impl<P: AxProvider, C: AxClock> MacAxAdapter<P, C> {
    // No tree enumeration for a focus check or a dictation turn.
    pub(super) fn active(&self) -> AxResult<Active<P::Element>> {
        self.check_trusted()?;
        let app = self.front_app()?;
        let pid = self.pid(&app)?;
        self.valid_pid(pid)?;
        let node = self
            .element(&app, A::FocusedWindow)?
            .ok_or(E::NoFocusedWindow)?;
        if node == app || self.pid(&node)? != pid {
            return Err(E::NoFocusedWindow);
        }
        let field = self
            .element(&app, A::FocusedUiElement)?
            .ok_or_else(E::invalid)?;
        if field == app || self.pid(&field)? != pid {
            return Err(E::stale());
        }
        let mut g = self.guard(&node)?;
        if g.hidden || !matches!(g.role.as_str(), "AXWindow" | "AXSheet") {
            return Err(E::NoFocusedWindow);
        }
        let f = self.guard(&field)?;
        if !g.protected && !f.protected {
            match self.ancestry(&field, &node, pid) {
                Ok(_) => (),
                Err(E::ProtectedContent { .. }) => g.protected = true,
                Err(e) => return Err(e),
            }
        }
        let secure = g.protected || f.protected;
        g.protected = secure;
        let id = WindowId {
            snapshot: generation(),
            ordinal: 0,
        };
        let info = self.window_info(&node, id, pid, g)?;
        let window = Window {
            pid,
            app,
            node,
            info,
        };
        let enabled = self.batch(&field, &[A::Enabled])?.flag(A::Enabled)?;
        let range = if !secure
            && editor(&f.role)
            && enabled != Some(false)
            && self.settable(&field, A::SelectedText)?
        {
            self.range(&field)?
        } else {
            None
        };
        self.front(&window)?;
        if self.element(&window.app, A::FocusedUiElement)?.as_ref() != Some(&field) {
            return Err(E::stale());
        }
        Ok(Active {
            window,
            field,
            role: f.role,
            subrole: f.subrole,
            secure,
            range,
        })
    }
    pub(super) fn is_focus_within(
        &self,
        focused: &P::Element,
        target: &P::Element,
        w: &Window<P::Element>,
    ) -> bool {
        let Ok(path) = self.ancestry(focused, &w.node, w.pid) else {
            return false;
        };
        path.iter()
            .take(self.limits.max_focus_child_depth.saturating_add(1))
            .any(|node| node == target)
    }
    pub(super) fn bind_window(&mut self, w: Window<P::Element>) -> WindowId {
        let id = w.info.id;
        self.windows.clear();
        self.windows.insert(id, w);
        id
    }
    pub(super) fn hit_identity(
        &self,
        n: &P::Element,
        w: &Window<P::Element>,
    ) -> AxResult<(String, Option<String>)> {
        self.ancestry(n, &w.node, w.pid)?;
        let g = self.guard(n)?;
        if g.protected || n == &w.node {
            return Err(E::protected());
        }
        let c = self.batch(n, &[A::Enabled, A::Title, A::Description])?;
        if c.flag(A::Enabled)? == Some(false) {
            return Err(E::stale());
        }
        Ok((g.role, c.text(A::Title).or_else(|| c.text(A::Description))))
    }
}
