#![cfg(target_os = "macos")]
#![forbid(unsafe_code)]
//! Synthetic handles only. No permission prompt, AppKit window, sleeps, or input synthesis.
use burnos::platform::ax::*;

#[test]
fn statuses_preserve_unknown_codes_and_delivery_ambiguity() {
    for code in (-25214..=-25200).chain([0, -999]) {
        assert_eq!(AxStatus::from_raw(code).raw(), code);
    }
    assert!(AxStatus::ApiDisabled.proves_not_delivered());
    assert!(!AxStatus::CannotComplete.proves_not_delivered());
    assert!(!AxStatus::Failure.proves_not_delivered());
    assert_eq!(AxStatus::from_raw(-25211), AxStatus::ApiDisabled);
    assert_eq!(AxStatus::from_raw(-25202), AxStatus::InvalidUiElement);
}

use AxAttr as A;
use AxAttrValue as V;
use AxError as E;
use ReadPolicy::{IncludePublicValue as Values, PublicMetadataOnly as Public};
use TextEntryMode::{ReplaceAll, ReplaceSelection};
use burnos::desktop::{Backend, Bounds, Button, Command, Desktop};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

const SYSTEM: u32 = 0;
const APP: u32 = 1;
const WIN: u32 = 2;
const PID: i32 = 4100;
#[derive(Clone, Default)]
struct Clock(Rc<Cell<Duration>>);
impl AxClock for Clock {
    fn now(&self) -> Duration {
        self.0.get()
    }
}

#[derive(Default)]
struct Tree {
    attrs: HashMap<(u32, A), V<u32>>,
    setters: HashSet<(u32, A)>,
    names: HashMap<u32, Vec<String>>,
    pids: HashMap<u32, i32>,
    reads: Vec<(u32, A)>,
    writes: Vec<(u32, String)>,
    fail: Option<AxStatus>,
    reject: Option<AxStatus>,
    silent: bool,
    revoked: bool,
    hook: Option<(u32, A, u32, A, V<u32>)>,
    tick: Option<(u32, A)>,
    editor: Option<u32>,
}
#[derive(Clone, Default)]
struct Mock(Rc<RefCell<Tree>>, Clock);
impl Mock {
    fn new() -> Self {
        let m = Self::default();
        m.put(SYSTEM, A::FocusedApplication, V::Element(APP));
        m.put(APP, A::Windows, V::Elements(vec![WIN]));
        for a in [A::MainWindow, A::FocusedWindow, A::FocusedUiElement] {
            m.put(APP, a, V::Element(WIN));
        }
        m.node(WIN, APP, "AXWindow", "Inbox");
        m
    }
    fn put(&self, n: u32, a: A, v: V<u32>) {
        self.0.borrow_mut().attrs.insert((n, a), v);
    }
    fn string(&self, n: u32, a: A, s: &str) {
        self.put(n, a, V::String(s.into()));
    }
    fn node(&self, n: u32, parent: u32, role: &str, title: &str) {
        self.string(n, A::Role, role);
        self.string(n, A::Title, title);
        self.put(n, A::Enabled, V::Bool(true));
        self.put(n, A::Parent, V::Element(parent));
        if let V::Elements(v) = self
            .0
            .borrow_mut()
            .attrs
            .entry((parent, A::Children))
            .or_insert_with(|| V::Elements(vec![]))
        {
            v.push(n);
        }
    }
    fn bounds(&self, n: u32, x: f64, y: f64, w: f64, h: f64) {
        self.put(n, A::Position, V::Point { x, y });
        self.put(n, A::Size, V::Size { w, h });
    }
    fn actions(&self, n: u32, a: &[&str]) {
        self.0
            .borrow_mut()
            .names
            .insert(n, a.iter().map(|s| s.to_string()).collect());
    }
    fn button(&self, n: u32, label: &str) {
        self.node(n, WIN, "AXButton", label);
        self.actions(n, &["AXPress"]);
    }
    fn range(&self, n: u32, location: isize, length: isize) {
        self.put(n, A::SelectedTextRange, V::RawRange { location, length });
    }
    fn field(&self, n: u32, title: &str, value: &str) {
        self.node(n, WIN, "AXTextField", title);
        self.string(n, A::Value, value);
        self.range(n, 0, 0);
        self.0
            .borrow_mut()
            .setters
            .extend([A::Focused, A::SelectedText, A::Value].map(|a| (n, a)));
    }
    fn focus(&self, n: u32) {
        self.put(APP, A::FocusedUiElement, V::Element(n));
        self.put(n, A::Focused, V::Bool(true));
    }
    fn value(&self, n: u32) -> String {
        let t = self.0.borrow();
        let V::String(s) = &t.attrs[&(n, A::Value)] else {
            panic!()
        };
        s.clone()
    }
    fn no_writes(&self) {
        assert!(self.0.borrow().writes.is_empty());
    }
    fn writes(&self) -> Vec<(u32, String)> {
        self.0.borrow().writes.clone()
    }
    fn adapter(&self) -> Adapter {
        MacAxAdapter::with_provider_and_clock(self.clone(), self.1.clone(), AxLimits::default())
    }
    fn native(&self) -> Native<Mock, Clock> {
        Native::with_provider_and_clock(self.clone(), self.1.clone())
    }
}
impl AxProvider for Mock {
    type Element = u32;
    fn own_pid(&self) -> i32 {
        1000
    }
    fn is_trusted(&self) -> bool {
        !self.0.borrow().revoked
    }
    fn system_wide(&self) -> Result<u32, AxStatus> {
        assert!(self.is_trusted());
        Ok(SYSTEM)
    }
    fn application(&self, pid: i32) -> Result<u32, AxStatus> {
        assert!(self.is_trusted());
        assert_eq!(pid, PID);
        Ok(APP)
    }
    fn pid(&self, n: &u32) -> Result<i32, AxStatus> {
        assert!(self.is_trusted());
        let t = self.0.borrow();
        if let Some(e) = t.fail {
            return Err(e);
        }
        Ok(*t.pids.get(n).unwrap_or(&PID))
    }
    fn set_messaging_timeout(&self, _: &u32, d: Duration) -> Result<(), AxStatus> {
        assert!(!d.is_zero());
        Ok(())
    }
    fn copy_attribute(&self, &n: &u32, a: A) -> Result<V<u32>, AxStatus> {
        assert!(self.is_trusted());
        let mut t = self.0.borrow_mut();
        t.reads.push((n, a));
        if let Some(e) = t.fail {
            return Err(e);
        }
        if t.tick == Some((n, a)) {
            self.1.0.set(Duration::from_millis(281));
        }
        let result = t
            .attrs
            .get(&(n, a))
            .cloned()
            .ok_or(AxStatus::AttributeUnsupported);
        if t.hook.as_ref().is_some_and(|h| (h.0, h.1) == (n, a)) {
            let (_, _, id, key, v) = t.hook.take().unwrap();
            t.attrs.insert((id, key), v);
        }
        result
    }
    fn is_attribute_settable(&self, &n: &u32, a: A) -> Result<bool, AxStatus> {
        Ok(self.0.borrow().setters.contains(&(n, a)))
    }
    fn copy_action_names(&self, n: &u32) -> Result<Vec<String>, AxStatus> {
        Ok(self.0.borrow().names.get(n).cloned().unwrap_or_default())
    }
    fn perform_action(&self, &n: &u32, a: &str) -> Result<(), AxStatus> {
        let mut t = self.0.borrow_mut();
        t.writes.push((n, a.into()));
        if let Some(e) = t.reject {
            return Err(e);
        }
        if a == "AXPress" {
            t.attrs.insert((n, A::Selected), V::Bool(true));
        }
        Ok(())
    }
    fn set_attribute(&self, &n: &u32, a: A, v: AxWriteValue) -> Result<(), AxStatus> {
        {
            let mut t = self.0.borrow_mut();
            t.writes.push((n, a.as_str().into()));
            if let Some(e) = t.reject {
                return Err(e);
            }
            if t.silent {
                return Ok(());
            }
        }
        match (a, v) {
            (A::Main, AxWriteValue::Bool(true)) => {
                self.put(APP, A::FocusedWindow, V::Element(n));
                self.put(APP, A::MainWindow, V::Element(n));
                self.focus(n);
            }
            (A::Focused, AxWriteValue::Bool(true)) => {
                let e = self.0.borrow().editor.unwrap_or(n);
                self.focus(e);
            }
            (A::Value, AxWriteValue::String(s)) => self.string(n, A::Value, &s),
            (A::SelectedText, AxWriteValue::String(s)) => {
                let V::RawRange { location, length } =
                    self.0.borrow().attrs[&(n, A::SelectedTextRange)]
                else {
                    panic!()
                };
                let mut units: Vec<_> = self.value(n).encode_utf16().collect();
                units.splice(
                    location as usize..(location + length) as usize,
                    s.encode_utf16(),
                );
                self.string(n, A::Value, &String::from_utf16(&units).unwrap());
                self.range(n, location + s.encode_utf16().count() as isize, 0);
            }
            _ => panic!("unexpected write"),
        }
        Ok(())
    }
    fn element_at_position(&self, _: &u32, _: f32, _: f32) -> Result<u32, AxStatus> {
        panic!("unexpected hit test")
    }
    fn post_scroll(&self, _: i32, _: i32) -> Result<(), AxStatus> {
        panic!("unexpected scroll")
    }
    fn post_key(&self, _: i32, _: u16, _: u64) -> Result<(), AxStatus> {
        panic!("unexpected key")
    }
    fn post_mouse_click(&self, _: i32, _: i32, _: i32, _: Button) -> Result<(), AxStatus> {
        panic!("unexpected pointer")
    }
}
type Adapter = MacAxAdapter<Mock, Clock>;
fn window(a: &mut Adapter) -> WindowId {
    a.enumerate_windows(WindowScope::FocusedApplication)
        .unwrap()
        .items[0]
        .id
}

#[test]
fn fix_p01_multi_window_identity_and_state() {
    let m = Mock::new();
    m.node(3, APP, "AXWindow", "Inspector");
    m.node(4, APP, "AXWindow", "Draft");
    m.put(APP, A::Windows, V::Elements(vec![WIN, 3, 4]));
    m.put(4, A::Minimized, V::Bool(true));
    m.bounds(WIN, 100., 80., 900., 600.);
    let v = m
        .adapter()
        .enumerate_windows(WindowScope::ApplicationPid(PID))
        .unwrap()
        .items;
    assert_eq!(
        v.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(),
        ["Inbox", "Inspector", "Draft"]
    );
    assert!(v[0].main && v[0].focused && !v[1].focused && !v[1].main && v[2].minimized);
    assert_eq!(v[0].bounds, Bounds::checked(100, 80, 900, 600));
    m.no_writes();
}
#[test]
fn fix_p02_space_fallback_including_sheet() {
    let m = Mock::new();
    m.node(3, APP, "AXWindow", "Other");
    m.node(4, APP, "AXSheet", "Sheet");
    m.put(APP, A::Windows, V::Elements(vec![]));
    m.put(APP, A::FocusedWindow, V::Element(3));
    m.put(APP, A::Children, V::Elements(vec![]));
    m.put(WIN, A::Window, V::Element(4));
    let v = m
        .adapter()
        .enumerate_windows(WindowScope::FocusedApplication)
        .unwrap()
        .items;
    assert_eq!(
        v.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(),
        ["Inbox", "Other", "Sheet"]
    );
    m.no_writes();
}
#[test]
fn fix_n17_empty_app() {
    let m = Mock::new();
    m.0.borrow_mut().attrs.retain(|(id, _), _| *id != APP);
    assert!(
        m.adapter()
            .enumerate_windows(WindowScope::ApplicationPid(PID))
            .unwrap()
            .items
            .is_empty()
    );
    m.no_writes();
}
#[test]
fn unknown_os_error_is_not_missing_metadata() {
    let m = Mock::new();
    m.0.borrow_mut().fail = Some(AxStatus::Other(-99));
    assert!(matches!(
        m.adapter()
            .enumerate_windows(WindowScope::FocusedApplication),
        Err(E::OsError {
            status: AxStatus::Other(-99),
            ..
        })
    ));
    m.no_writes();
}

fn nodes(a: &mut Adapter) -> Vec<ControlNode> {
    let w = window(a);
    a.enumerate_controls(w, Public).unwrap().items
}
fn first(a: &mut Adapter) -> ElementId {
    nodes(a)[0].state.id
}
fn labels(v: &[ControlNode]) -> Vec<&str> {
    v.iter().filter_map(|n| n.state.label.as_deref()).collect()
}
#[test]
fn fix_p03_nested_bfs() {
    let m = Mock::new();
    for (i, p, r) in [
        (3, WIN, "AXSplitGroup"),
        (4, 3, "AXScrollArea"),
        (5, 4, "AXGroup"),
        (6, 5, "AXToolbar"),
        (7, 5, "AXTabGroup"),
        (8, 5, "AXGroup"),
    ] {
        m.node(i, p, r, "")
    }
    for (i, (p, r, s)) in [
        (6, "AXButton", "Save"),
        (6, "AXMenuButton", "Export"),
        (7, "AXTab", "General"),
        (7, "AXTab", "Security"),
        (8, "AXCheckBox", "Auto-save"),
        (8, "AXRadioButton", "Local"),
        (8, "AXPopUpButton", "Theme"),
        (8, "AXLink", "Docs"),
        (8, "AXDisclosureTriangle", "Advanced"),
    ]
    .into_iter()
    .enumerate()
    {
        m.node(9 + i as u32, p, r, s)
    }
    let v = nodes(&mut m.adapter());
    assert_eq!(
        labels(&v),
        [
            "Save",
            "Export",
            "General",
            "Security",
            "Auto-save",
            "Local",
            "Theme",
            "Docs",
            "Advanced"
        ]
    );
    assert_eq!(v[6].state.depth, 5);
    assert_eq!(v[3].child_ids, [v[6].state.id, v[7].state.id]);
    m.no_writes();
}
#[test]
fn fix_p04_visible_precedence_fallback_and_dedup() {
    let m = Mock::new();
    m.node(3, WIN, "AXGroup", "");
    m.node(4, WIN, "AXGroup", "");
    m.node(5, 3, "AXButton", "Visible1");
    m.node(6, 3, "AXButton", "Offscreen2");
    m.node(7, 4, "AXButton", "Fallback3");
    m.put(3, A::VisibleChildren, V::Elements(vec![5, 5]));
    assert_eq!(labels(&nodes(&mut m.adapter())), ["Visible1", "Fallback3"]);
}
#[test]
fn fix_p05_duplicate_labels_distinct_ids() {
    let m = Mock::new();
    for (i, s) in ["Cancel", "Apply", "Details", "Apply"]
        .into_iter()
        .enumerate()
    {
        m.button(10 + i as u32, s)
    }
    m.field(20, "Search", "");
    m.field(21, "Search", "");
    let v = nodes(&mut m.adapter());
    assert_eq!(
        labels(&v),
        ["Cancel", "Apply", "Details", "Apply", "Search", "Search"]
    );
    assert_ne!(v[1].state.id, v[3].state.id);
    assert_ne!(v[4].state.id, v[5].state.id);
    assert_eq!(v.iter().filter(|n| n.state.editable).count(), 2);
}
#[test]
fn fix_p06_inspect_fresh_state() {
    let m = Mock::new();
    m.node(3, WIN, "AXGroup", "");
    m.node(4, 3, "AXCheckBox", "Dark Mode");
    m.string(4, A::Description, "Toggle dark appearance");
    m.string(4, A::Subrole, "AXSwitch");
    m.put(4, A::Focused, V::Bool(false));
    m.actions(4, &["AXPress", "AXShowMenu"]);
    m.bounds(4, 140., 220., 120., 24.);
    let mut a = m.adapter();
    let v = nodes(&mut a);
    m.string(4, A::Value, "1");
    let s = a.inspect_element(v[1].state.id, Values).unwrap();
    assert_eq!(s.parent_id, Some(v[0].state.id));
    assert_eq!(s.subrole.as_deref(), Some("AXSwitch"));
    assert_eq!(s.description.as_deref(), Some("Toggle dark appearance"));
    assert_eq!(s.focused, Some(false));
    assert_eq!(s.checked, Some(CheckedState::Checked));
    assert_eq!(s.value, Some(AxValueSummary::Text("1".into())));
    assert_eq!(s.actions, ["AXPress", "AXShowMenu"]);
    assert_eq!(s.bounds, Bounds::checked(140, 220, 120, 24));
}
#[test]
fn fix_p07_label_precedence_without_editor_reads() {
    let m = Mock::new();
    for i in 3..7 {
        m.field(i, "", "Private draft")
    }
    m.string(3, A::Title, "Subject");
    m.string(4, A::PlaceholderValue, "Search mail");
    m.string(5, A::Description, "Notes input");
    let mut a = m.adapter();
    let v = nodes(&mut a);
    assert_eq!(
        labels(&v),
        ["Subject", "Search mail", "Notes input", "Text field"]
    );
    assert!(
        !m.0.borrow()
            .reads
            .iter()
            .any(|(_, a)| matches!(a, A::Value | A::SelectedText))
    );
    assert_eq!(
        a.inspect_element(v[0].state.id, Values).unwrap().value,
        Some(AxValueSummary::Text("Private draft".into()))
    );
}
#[test]
fn fix_p08_negative_display_origin() {
    let m = Mock::new();
    m.bounds(WIN, -1440., 40., 1200., 800.);
    m.button(3, "A");
    m.bounds(3, -1380., 110., 96., 28.);
    let mut a = m.adapter();
    assert_eq!(
        a.enumerate_windows(WindowScope::FocusedApplication)
            .unwrap()
            .items[0]
            .bounds,
        Bounds::checked(-1440, 40, 1200, 800)
    );
    assert_eq!(
        nodes(&mut a)[0].state.bounds,
        Bounds::checked(-1380, 110, 96, 28)
    );
}
#[test]
fn fix_p13_actions_exact_order() {
    let m = Mock::new();
    m.node(3, WIN, "AXCustom", "");
    let actions = ["AXPress", "AXShowAlternateUI", "AXScrollToVisible"];
    m.actions(3, &actions);
    let mut a = m.adapter();
    let id = first(&mut a);
    assert_eq!(a.inspect_element(id, Public).unwrap().actions, actions);
}
#[test]
fn fix_n18_hidden_and_empty_windows() {
    let m = Mock::new();
    assert!(nodes(&mut m.adapter()).is_empty());
    m.button(3, "Hidden");
    m.put(WIN, A::Hidden, V::Bool(true));
    assert!(nodes(&mut m.adapter()).is_empty());
    m.no_writes();
}
#[test]
fn fix_n19_self_cross_pid_and_invalid_geometry() {
    let m = Mock::new();
    m.0.borrow_mut().pids.insert(APP, 1000);
    assert!(matches!(
        m.adapter()
            .enumerate_windows(WindowScope::FocusedApplication),
        Err(E::InvalidTarget { .. })
    ));
    m.0.borrow_mut().pids.insert(APP, PID);
    m.button(3, "Other");
    m.0.borrow_mut().pids.insert(3, 9999);
    m.button(4, "Here");
    for (x, w) in [
        (f64::NAN, 10.),
        (0., 0.),
        (200000., 1.),
        (0., f64::INFINITY),
    ] {
        m.bounds(4, x, 0., w, 20.);
        let v = nodes(&mut m.adapter());
        assert_eq!(labels(&v), ["Here"]);
        assert_eq!(v[0].state.bounds, None);
    }
    m.no_writes();
}
#[test]
fn fix_n21_cycle_and_node_budget() {
    let m = Mock::new();
    m.node(3, WIN, "AXGroup", "");
    m.node(4, 3, "AXGroup", "");
    m.put(4, A::Children, V::Elements(vec![3]));
    let mut a = m.adapter();
    let w = window(&mut a);
    assert!(matches!(
        a.enumerate_controls(w, Public),
        Err(E::CycleDetected { .. })
    ));
    m.put(WIN, A::Children, V::Elements(vec![]));
    for n in 10..267 {
        m.button(n, "A")
    }
    assert!(matches!(
        a.enumerate_controls(w, Public),
        Err(E::TreeLimitExceeded { limit: 256, .. })
    ));
    let mut a = MacAxAdapter::with_provider_and_clock(
        m.clone(),
        m.1.clone(),
        AxLimits {
            truncation: TruncationPolicy::Truncate,
            ..Default::default()
        },
    );
    let w = window(&mut a);
    let v = a.enumerate_controls(w, Public).unwrap();
    assert!(v.truncated);
    assert_eq!(v.items.len(), 256);
    m.no_writes();
}
#[test]
fn fix_n22_clock_and_invalid_labels() {
    let m = Mock::new();
    for (n, s) in ["a\nb", "bad\0", "a\n", &"A".repeat(769), &"B".repeat(1025)]
        .into_iter()
        .enumerate()
    {
        m.button(3 + n as u32, s)
    }
    let mut a = m.adapter();
    assert!(labels(&nodes(&mut a)).is_empty());
    let w = window(&mut a);
    m.0.borrow_mut().tick = Some((3, A::Role));
    assert!(matches!(
        a.enumerate_controls(w, Public),
        Err(E::Timeout { .. })
    ));
    m.no_writes();
}

#[test]
fn fix_p09_raise_main_and_verify() {
    let m = Mock::new();
    m.node(3, APP, "AXWindow", "Other");
    m.actions(3, &["AXRaise"]);
    m.0.borrow_mut().setters.insert((3, A::Main));
    let mut a = m.adapter();
    let w = a
        .enumerate_windows(WindowScope::FocusedApplication)
        .unwrap()
        .items[1]
        .id;
    assert!(a.focus_window(w).unwrap().verified);
    assert_eq!(m.writes(), [(3, "AXRaise".into()), (3, "AXMain".into())]);
}
#[test]
fn fix_p10_focus_only_no_value_mutation() {
    let m = Mock::new();
    m.field(3, "Subject", "");
    m.field(4, "Search", "Unlisted value");
    m.focus(3);
    let mut a = m.adapter();
    let id = nodes(&mut a)[1].state.id;
    assert!(a.focus_element(id).unwrap().verified);
    assert_eq!(m.value(4), "Unlisted value");
    assert_eq!(m.writes(), [(4, "AXFocused".into())]);
}
#[test]
fn focus_verifies_inner_editor_not_unrelated_sibling() {
    for parent in [3, WIN] {
        let m = Mock::new();
        m.field(3, "Outer", "");
        m.field(4, "Inner", "");
        m.put(4, A::Parent, V::Element(parent));
        m.0.borrow_mut().editor = Some(4);
        let mut a = m.adapter();
        let id = first(&mut a);
        let r = a.focus_element(id);
        if parent == 3 {
            assert!(r.unwrap().verified)
        } else {
            assert!(matches!(
                r,
                Err(E::FocusFailed {
                    disposition: DeliveryDisposition::Uncertain,
                    ..
                })
            ))
        }
        assert_eq!(m.writes().len(), 1);
    }
}
#[test]
fn fix_p11_press_once_then_consume() {
    let m = Mock::new();
    m.button(10, "Apply");
    m.button(11, "Apply");
    let mut a = m.adapter();
    let id = nodes(&mut a)[1].state.id;
    assert_eq!(
        a.invoke_action(id, AxAction::Default).unwrap().action,
        "AXPress"
    );
    assert!(a.invoke_action(id, AxAction::Default).is_err());
    assert_eq!(m.writes(), [(11, "AXPress".into())]);
    assert!(!m.0.borrow().attrs.contains_key(&(10, A::Selected)));
}
#[test]
fn fix_p12_exact_named_actions() {
    for (role, name) in [
        ("AXIncrementor", "AXIncrement"),
        ("AXIncrementor", "AXDecrement"),
        ("AXMenuButton", "AXShowMenu"),
        ("AXRow", "AXConfirm"),
        ("AXGroup", "AXCancel"),
    ] {
        let m = Mock::new();
        m.node(3, WIN, role, "A");
        m.actions(3, &["AXPress", name]);
        let mut a = m.adapter();
        let id = first(&mut a);
        let r = a.invoke_action(id, AxAction::Named(name.into())).unwrap();
        assert_eq!(r.disposition, DeliveryDisposition::Delivered);
        assert_eq!(m.writes(), [(3, name.into())]);
    }
}
#[test]
fn fix_n03_missing_handle() {
    let m = Mock::new();
    m.button(3, "B");
    let mut a = m.adapter();
    let id = first(&mut a);
    m.0.borrow_mut().fail = Some(AxStatus::InvalidUiElement);
    assert!(matches!(
        a.inspect_element(id, Public),
        Err(E::StaleElement { .. })
    ));
    assert!(matches!(a.focus_element(id), Err(E::StaleElement { .. })));
    assert!(matches!(
        a.invoke_action(id, AxAction::Default),
        Err(E::StaleElement { .. })
    ));
    m.no_writes();
}
#[test]
fn fix_n05_swapped_replaced_or_relabelled() {
    for change in 0..3 {
        let m = Mock::new();
        m.button(10, "Apply");
        m.button(11, "Apply");
        let mut a = m.adapter();
        let id = first(&mut a);
        match change {
            0 => m.put(WIN, A::Children, V::Elements(vec![11, 10])),
            1 => {
                m.button(12, "Apply");
                m.put(WIN, A::Children, V::Elements(vec![12, 11]));
            }
            _ => m.string(10, A::Title, "Changed"),
        };
        assert!(matches!(
            a.invoke_action(id, AxAction::Default),
            Err(E::StaleElement { .. })
        ));
        m.no_writes();
    }
}
#[test]
fn fix_n06_front_changed_during_read_or_before_action() {
    let m = Mock::new();
    m.button(3, "A");
    let mut a = m.adapter();
    let w = window(&mut a);
    m.0.borrow_mut().hook = Some((3, A::Title, APP, A::FocusedWindow, V::Element(4)));
    assert!(matches!(
        a.enumerate_controls(w, Public),
        Err(E::StaleElement { .. })
    ));
    m.put(APP, A::FocusedWindow, V::Element(WIN));
    let id = first(&mut a);
    m.put(SYSTEM, A::FocusedApplication, V::Element(100));
    assert!(matches!(
        a.invoke_action(id, AxAction::Default),
        Err(E::StaleElement { .. })
    ));
    m.no_writes();
}
#[test]
fn fix_n08_unsupported_before_and_at_delivery() {
    for advertised in [false, true] {
        let m = Mock::new();
        m.button(3, "A");
        if advertised {
            m.actions(3, &["AXPress", "AXShowMenu"])
        }
        let mut a = m.adapter();
        let id = first(&mut a);
        m.0.borrow_mut().reject = Some(AxStatus::ActionUnsupported);
        assert!(
            matches!(a.invoke_action(id,AxAction::Named("AXShowMenu".into())),Err(E::UnsupportedAction{action,..}) if action=="AXShowMenu")
        );
        assert_eq!(m.writes().len(), usize::from(advertised));
        assert!(m.writes().iter().all(|(_, n)| n == "AXShowMenu"));
    }
}
#[test]
fn fix_n09_no_default_on_static() {
    let m = Mock::new();
    m.node(3, WIN, "AXStaticText", "Hello");
    let mut a = m.adapter();
    let id = first(&mut a);
    assert!(matches!(
        a.invoke_action(id, AxAction::Default),
        Err(E::UnsupportedAction { .. })
    ));
    m.no_writes();
}
#[test]
fn fix_n10_not_implemented() {
    let m = Mock::new();
    m.button(3, "B");
    m.actions(3, &["AXConfirm"]);
    let mut a = m.adapter();
    let id = first(&mut a);
    m.0.borrow_mut().reject = Some(AxStatus::NotImplemented);
    assert!(matches!(
        a.invoke_action(id, AxAction::Default),
        Err(E::UnsupportedAction { .. })
    ));
    assert_eq!(m.writes(), [(3, "AXConfirm".into())]);
}
#[test]
fn fix_n11_uncertain_press_never_retried() {
    for s in [AxStatus::CannotComplete, AxStatus::Failure] {
        let m = Mock::new();
        m.button(3, "B");
        let mut a = m.adapter();
        let id = first(&mut a);
        m.0.borrow_mut().reject = Some(s);
        let e = a.invoke_action(id, AxAction::Default).unwrap_err();
        assert_eq!(e.disposition(), DeliveryDisposition::Uncertain);
        assert!(matches!(e,E::DeliveryUncertain{status,..} if status==s));
        assert!(a.invoke_action(id, AxAction::Default).is_err());
        assert_eq!(m.writes().len(), 1);
    }
}

fn editor_fixture(value: &str, location: isize, length: isize) -> (Mock, Adapter, ElementId) {
    let m = Mock::new();
    m.field(3, "Body", value);
    m.focus(3);
    m.range(3, location, length);
    let mut a = m.adapter();
    let id = first(&mut a);
    (m, a, id)
}
#[test]
fn fix_p14_ascii_and_accented_insertion() {
    let (m, mut a, id) = editor_fixture("Hello ", 6, 0);
    let out = a.enter_text(id, "Orbit café", ReplaceSelection).unwrap();
    assert_eq!(out.caret_after, TextRange::checked(16, 0));
    assert_eq!(m.value(3), "Hello Orbit café");
    assert_eq!(m.writes(), [(3, "AXSelectedText".into())]);
}
#[test]
fn fix_p15_emoji_replaces_selection() {
    let (m, mut a, id) = editor_fixture("Orbit café", 0, 5);
    let out = a.enter_text(id, "🎙", ReplaceSelection).unwrap();
    assert_eq!(out.caret_after, TextRange::checked(2, 0));
    assert_eq!(m.value(3), "🎙 café");
}
#[test]
fn replace_all_verifies_literal_not_normalized_value() {
    for silent in [false, true] {
        let (m, mut a, id) = editor_fixture("é", 0, 0);
        m.0.borrow_mut().silent = silent;
        let out = a.enter_text(id, "e\u{301}", ReplaceAll);
        if silent {
            assert!(matches!(out, Err(E::TextEntryFailed { .. })))
        } else {
            assert!(out.unwrap().verified);
            assert_eq!(m.value(3), "e\u{301}")
        }
        assert_eq!(m.writes(), [(3, "AXValue".into())]);
    }
}
#[test]
fn fix_p16_stable_double_read() {
    let (m, a, id) = editor_fixture("Orbit café 🎙 note", 0, 13);
    m.string(3, A::Role, "AXTextArea");
    let mut a2 = m.adapter();
    let id2 = first(&mut a2);
    m.string(3, A::SelectedText, "Orbit café 🎙");
    assert_eq!(a2.read_selected_text(id2).unwrap(), "Orbit café 🎙");
    assert_eq!(
        m.0.borrow()
            .reads
            .iter()
            .filter(|(_, a)| *a == A::SelectedText)
            .count(),
        2
    );
    assert!(a.read_selected_text(id).is_err());
    m.0.borrow_mut().hook = Some((
        3,
        A::SelectedText,
        3,
        A::SelectedText,
        V::String("other café 🎙".into()),
    ));
    assert!(a2.read_selected_text(id2).is_err());
    m.no_writes();
}
#[test]
fn fix_n01_denied_preflight_all_paths() {
    let (m, mut a, id) = editor_fixture("", 0, 0);
    let w = a.inspect_element(id, Public).unwrap().window_id.unwrap();
    m.0.borrow_mut().revoked = true;
    m.0.borrow_mut().reads.clear();
    for error in [
        a.inspect_element(id, Values).unwrap_err(),
        a.focus_window(w).unwrap_err(),
        a.focus_element(id).unwrap_err(),
        a.invoke_action(id, AxAction::Default).unwrap_err(),
        a.enter_text(id, "hi", ReplaceSelection).unwrap_err(),
        a.read_selected_text(id).unwrap_err(),
        a.enumerate_controls(w, Public).unwrap_err(),
        a.enumerate_windows(WindowScope::FocusedApplication)
            .unwrap_err(),
    ] {
        assert!(matches!(error, E::PermissionDenied { .. }));
        assert!(error.to_string().contains("Accessibility"));
        assert!(error.to_string().contains("current app"));
    }
    m.no_writes();
    assert!(m.0.borrow().reads.is_empty());
}
#[test]
fn fix_n02_api_disabled_before_and_during_dispatch() {
    let (m, mut a, id) = editor_fixture("", 0, 0);
    m.0.borrow_mut().fail = Some(AxStatus::ApiDisabled);
    assert!(matches!(
        a.enter_text(id, "hi", ReplaceSelection),
        Err(E::PermissionDenied { .. })
    ));
    m.no_writes();
    m.0.borrow_mut().fail = None;
    m.actions(3, &["AXPress"]);
    m.0.borrow_mut().reject = Some(AxStatus::ApiDisabled);
    assert!(matches!(
        a.invoke_action(id, AxAction::Default),
        Err(E::PermissionDenied { .. })
    ));
    assert_eq!(m.writes().len(), 1);
}
#[test]
fn fix_n07_caret_drift() {
    let (m, mut a, id) = editor_fixture("Orbit", 0, 0);
    m.range(3, 0, 5);
    assert!(matches!(
        a.enter_text(id, "Wrong", ReplaceSelection),
        Err(E::StaleElement { .. })
    ));
    m.no_writes();
}
#[test]
fn fix_n11_uncertain_or_silent_write_no_fallback() {
    for status in [
        Some(AxStatus::CannotComplete),
        Some(AxStatus::Failure),
        None,
    ] {
        let (m, mut a, id) = editor_fixture("", 0, 0);
        m.0.borrow_mut().reject = status;
        m.0.borrow_mut().silent = true;
        let e = a.enter_text(id, "abc", ReplaceSelection).unwrap_err();
        assert_eq!(e.disposition(), DeliveryDisposition::Uncertain);
        if status.is_none() {
            assert!(matches!(e, E::TextEntryFailed { .. }))
        }
        assert_eq!(m.writes(), [(3, "AXSelectedText".into())]);
    }
}
#[test]
fn fix_n12_disabled_is_never_editable() {
    let (m, mut a, id) = editor_fixture("", 0, 0);
    m.put(3, A::Enabled, V::Bool(false));
    assert!(matches!(
        a.focus_element(id),
        Err(E::ElementDisabled { .. })
    ));
    assert!(matches!(
        a.enter_text(id, "x", ReplaceSelection),
        Err(E::ElementDisabled { .. })
    ));
    assert!(!nodes(&mut a)[0].state.editable);
    m.no_writes();
}
#[test]
fn fix_n13_read_only_editor_or_static() {
    for kind in 0..3 {
        let (m, mut a, _) = editor_fixture("", 0, 0);
        if kind == 2 {
            m.string(3, A::Role, "AXStaticText")
        } else {
            m.0.borrow_mut().setters.remove(&(
                3,
                if kind == 0 {
                    A::SelectedText
                } else {
                    A::Focused
                },
            ));
        }
        let v = nodes(&mut a);
        assert!(!v[0].state.editable);
        assert!(matches!(
            a.enter_text(v[0].state.id, "x", ReplaceSelection),
            Err(E::NotEditable { .. })
        ));
        m.no_writes();
    }
}
#[test]
fn fix_n14_protected_ancestor_prunes_and_blocks_all_text_reads() {
    for (node, attr, v) in [
        (3, A::Role, V::String("AXSecureTextField".into())),
        (3, A::Subrole, V::String("AXSecureTextField".into())),
        (3, A::Subrole, V::String("Password".into())),
        (4, A::ContainsProtectedContent, V::Bool(true)),
        (WIN, A::ContainsProtectedContent, V::Bool(true)),
    ] {
        let m = Mock::new();
        m.node(4, WIN, "AXGroup", "");
        m.field(3, "Subject", "synthetic");
        m.focus(3);
        m.put(WIN, A::Children, V::Elements(vec![4]));
        m.put(4, A::Children, V::Elements(vec![3]));
        m.put(3, A::Parent, V::Element(4));
        let mut a = m.adapter();
        let id = nodes(&mut a)[1].state.id;
        m.put(node, attr, v);
        m.0.borrow_mut().reads.clear();
        for e in [
            a.inspect_element(id, Values).unwrap_err(),
            a.focus_element(id).unwrap_err(),
            a.enter_text(id, "x", ReplaceSelection).unwrap_err(),
            a.read_selected_text(id).unwrap_err(),
            a.invoke_action(id, AxAction::Default).unwrap_err(),
        ] {
            assert!(matches!(e, E::ProtectedContent { .. }), "{e:?}");
        }
        let w = a
            .enumerate_windows(WindowScope::FocusedApplication)
            .unwrap()
            .items
            .remove(0);
        if node == WIN {
            assert_eq!(w.title, "Protected window");
            assert!(matches!(
                a.enumerate_controls(w.id, Public),
                Err(E::ProtectedContent { .. })
            ))
        } else {
            assert!(
                a.enumerate_controls(w.id, Public)
                    .unwrap()
                    .items
                    .iter()
                    .all(|n| !n.state.editable)
            );
        }
        assert!(!m.0.borrow().reads.iter().any(|(id, a)| (*id == 3
            && matches!(
                a,
                A::Title | A::Value | A::SelectedText | A::SelectedTextRange
            ))
            || (*id == node && *a == A::Children)));
        m.no_writes();
    }
}
#[test]
fn fix_n15_invalid_payload_and_selection_bounds() {
    let (m, mut a, id) = editor_fixture("", 0, 0);
    for s in ["", "a\nb", "a\0b", "\t", "\u{7f}", &"a".repeat(16385)] {
        assert!(matches!(
            a.enter_text(id, s, ReplaceSelection),
            Err(E::InvalidTextInput { .. })
        ));
    }
    m.no_writes();
    for (l, n) in [(-1, 0), (0, -1), (isize::MAX, 1), (isize::MAX, 0)] {
        let (m, mut a, id) = editor_fixture("", l, n);
        assert!(a.enter_text(id, "x", ReplaceSelection).is_err());
        m.no_writes();
    }
    for n in [0, 2049, 2] {
        let (m, a, id) = editor_fixture("x", 0, n);
        m.string(3, A::SelectedText, "x");
        assert!(a.read_selected_text(id).is_err());
        m.no_writes();
    }
}
#[test]
fn fix_n20_unknown_wrong_kind_and_expired_id() {
    let (m, mut a, id) = editor_fixture("", 0, 0);
    let w = a.inspect_element(id, Public).unwrap().window_id.unwrap();
    let _ = nodes(&mut a);
    for bad in [
        id,
        ElementId {
            snapshot: w.snapshot,
            ordinal: w.ordinal,
        },
        ElementId {
            ordinal: 999999,
            ..id
        },
    ] {
        assert!(a.inspect_element(bad, Values).is_err());
        assert!(a.invoke_action(bad, AxAction::Default).is_err());
        assert!(a.enter_text(bad, "x", ReplaceSelection).is_err());
    }
    m.no_writes();
}

#[test]
fn changed_identity_cannot_expose_replacement_value() {
    let (m, a, id) = editor_fixture("initial", 0, 0);
    m.string(3, A::Identifier, "different");
    m.string(3, A::Value, "replacement");
    m.0.borrow_mut().reads.clear();
    assert!(matches!(
        a.inspect_element(id, Values),
        Err(E::StaleElement { .. })
    ));
    assert!(!m.0.borrow().reads.contains(&(3, A::Value)));
    m.no_writes();
}
#[test]
fn mismatched_parent_cannot_expose_protected_subtree() {
    let m = Mock::new();
    m.node(3, WIN, "AXGroup", "");
    m.put(3, A::ContainsProtectedContent, V::Bool(true));
    m.node(4, 3, "AXButton", "Private");
    m.put(WIN, A::Children, V::Elements(vec![3, 4]));
    let mut a = m.adapter();
    let w = window(&mut a);
    if let Ok(v) = a.enumerate_controls(w, Public) {
        assert!(v.items.is_empty())
    }
    assert!(!m.0.borrow().reads.contains(&(4, A::Title)));
    m.no_writes();
}
#[test]
fn expired_deadline_stops_before_label_queries() {
    let m = Mock::new();
    m.button(3, "Save");
    let mut a = m.adapter();
    let w = window(&mut a);
    m.0.borrow_mut().tick = Some((3, A::Role));
    assert!(matches!(
        a.enumerate_controls(w, Public),
        Err(E::Timeout { .. })
    ));
    assert!(!m.0.borrow().reads.contains(&(3, A::Title)));
    m.no_writes();
}
#[test]
fn drift_during_final_focus_check_does_not_type() {
    let (m, mut a, id) = editor_fixture("AB", 0, 0);
    m.0.borrow_mut().hook = Some((
        3,
        A::SelectedTextRange,
        3,
        A::SelectedTextRange,
        V::RawRange {
            location: 1,
            length: 0,
        },
    ));
    assert!(matches!(
        a.enter_text(id, "x", ReplaceSelection),
        Err(E::StaleElement { .. })
    ));
    m.no_writes();
}

// Native integration: always use the same synthetic provider, even through Desktop.
#[test]
fn fix_n04_native_snapshot_rejects_sibling_disabled() {
    let m = Mock::new();
    m.button(10, "Apply");
    m.button(11, "Apply");
    let mut d = Desktop::new(m.native(), false);
    d.controls("").unwrap();
    let p = d.choose("one").unwrap();
    m.put(11, A::Enabled, V::Bool(false));
    let e = d.perform(&p).unwrap_err();
    assert!(matches!(
        e.downcast_ref::<E>(),
        Some(E::StaleElement { .. })
    ));
    m.no_writes();
}
#[test]
fn native_duplicate_approval_targets_only_second_once() {
    let m = Mock::new();
    m.button(10, "Apply");
    m.button(11, "Apply");
    let mut d = Desktop::new(m.native(), false);
    d.controls("").unwrap();
    let p = d.choose("two").unwrap();
    d.perform(&p).unwrap();
    assert!(d.perform(&p).is_err());
    assert_eq!(m.writes(), [(11, "AXPress".into())]);
}
#[test]
fn native_do_not_retarget_unique_approval() {
    let m = Mock::new();
    m.button(10, "Save");
    let mut d = Desktop::new(m.native(), false);
    let p = d.propose(Command::Click("save".into())).unwrap();
    m.button(11, "Save");
    m.put(WIN, A::Children, V::Elements(vec![11]));
    assert!(d.perform(&p).is_err());
    m.no_writes();
}
#[test]
fn fix_n16_native_field_picker_never_uses_values() {
    let m = Mock::new();
    m.field(3, "", "Hidden draft");
    m.field(4, "Locked", "");
    m.put(4, A::Enabled, V::Bool(false));
    m.field(5, "Read only", "");
    m.0.borrow_mut().setters.remove(&(5, A::SelectedText));
    m.button(6, "Text field");
    let mut d = Desktop::new(m.native(), false);
    assert_eq!(d.fields("").unwrap().labels, ["Text field"]);
    assert!(d.choose("one").is_err());
    assert!(d.choose("bad:id").is_err());
    assert!(
        !m.0.borrow()
            .reads
            .iter()
            .any(|(_, a)| matches!(a, A::Value | A::SelectedText))
    );
    m.no_writes();
}
#[test]
fn native_focus_dictation_and_selected_text() {
    let m = Mock::new();
    m.field(3, "Subject", "");
    let mut d = Desktop::new(m.native(), false);
    let p = d.propose(Command::FocusField("subject".into())).unwrap();
    d.perform(&p).unwrap();
    d.begin_dictation().unwrap();
    d.dictate("🎙").unwrap();
    d.dictate("two").unwrap();
    assert_eq!(m.value(3), "🎙 two ");
    m.range(3, 0, 2);
    m.string(3, A::SelectedText, "🎙");
    let mut n = m.native();
    let t = n.focus().unwrap();
    assert_eq!(n.selected_text(&t).unwrap(), "🎙");
    assert_eq!(m.writes().len(), 3);
}
#[test]
fn native_no_window_and_protected_focus() {
    let m = Mock::new();
    m.field(3, "Subject", "");
    m.focus(3);
    m.put(3, A::ContainsProtectedContent, V::Bool(true));
    let mut n = m.native();
    let t = n.focus().unwrap();
    assert!(t.secure && !t.editable);
    assert_eq!(t.window, "Protected window");
    assert!(
        !m.0.borrow()
            .reads
            .iter()
            .any(|(_, a)| matches!(a, A::SelectedTextRange | A::Value | A::SelectedText))
    );
    m.0.borrow_mut().attrs.remove(&(APP, A::FocusedWindow));
    assert!(n.focus().is_err());
    m.no_writes();
}
#[test]
fn native_only_static_or_disabled_returns_no_labels() {
    let m = Mock::new();
    m.node(3, WIN, "AXStaticText", "Text");
    m.button(4, "Off");
    m.put(4, A::Enabled, V::Bool(false));
    m.node(5, WIN, "AXImage", "Image");
    let mut n = m.native();
    let t = n.focus().unwrap();
    assert!(n.labels(&t).unwrap().is_empty());
    m.no_writes();
}

#[allow(dead_code)]
mod common;
/// A mock AX provider, real local intent weights, and the current approval
/// path. The proposed field and the editor that receives input must agree.
#[test]
#[ignore = "requires the packaged intent model"]
fn spoken_fill_uses_the_same_editor_after_review() -> burnos::Result<()> {
    use burnos::harness::{Card, Harness};
    for redirect in [false, true] {
        let dir = common::ProfileDir::fresh("mac-field-approval")?;
        let m = Mock::new();
        m.field(3, "Subject", "");
        m.field(4, "Body", "");
        if redirect {
            m.0.borrow_mut().editor = Some(4);
        }
        let root = std::path::PathBuf::from(std::env::var("BURNOS_MODELS")?);
        let mut h = Harness::open(
            &dir.0,
            root.join("absent"),
            None,
            Desktop::new(m.native(), false),
        )?;
        let review = h.hear("Put Blue Sky in the Subject field.");
        assert!(
            review.card == Card::Approval && review.text.contains("Blue Sky"),
            "{review:?}"
        );
        m.no_writes();
        let token = common::approval(&review);
        let result = h.hear(&token);
        if redirect {
            assert_eq!(result.card, Card::Error, "{result:?}");
            assert_eq!(m.value(3), "");
        } else {
            assert_eq!(result.card, Card::Desktop, "{result:?}");
            assert_eq!(m.value(3), "Blue Sky");
        }
        assert_eq!(m.value(4), "");
        let effects = m.writes();
        h.hear(&token);
        assert_eq!(m.writes(), effects);
        assert!(h.profile().jobs.is_empty());
    }
    Ok(())
}
