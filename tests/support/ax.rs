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
    hit_target: Option<u32>,
    browser: bool,
    events: Vec<String>,
}
#[derive(Clone, Default)]
struct Mock(Rc<RefCell<Tree>>, Clock);
#[allow(
    dead_code,
    reason = "Each test target uses a different subset of the synthetic AX fixture."
)]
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
    fn element_at_position(&self, _: &u32, x: f32, y: f32) -> Result<u32, AxStatus> {
        let mut t = self.0.borrow_mut();
        t.events.push(format!("hit:{x:.0},{y:.0}"));
        if let Some(e) = t.fail {
            return Err(e);
        }
        t.hit_target.ok_or(AxStatus::NoValue)
    }
    fn is_known_browser(&self, pid: i32) -> bool {
        pid == PID && self.0.borrow().browser
    }
    fn post_scroll(&self, pid: i32, delta: i32) -> Result<(), AxStatus> {
        let mut t = self.0.borrow_mut();
        t.events.push(format!("scroll:{pid}:{delta}"));
        if let Some(e) = t.reject {
            return Err(e);
        }
        Ok(())
    }
    fn post_key(&self, pid: i32, code: u16, flags: u64) -> Result<(), AxStatus> {
        let mut t = self.0.borrow_mut();
        t.events.push(format!("key:{pid}:{code}:{flags}"));
        if let Some(e) = t.reject {
            return Err(e);
        }
        Ok(())
    }
    fn post_mouse_click(&self, pid: i32, x: i32, y: i32, button: Button) -> Result<(), AxStatus> {
        let mut t = self.0.borrow_mut();
        t.events.push(format!("click:{pid}:{x},{y}:{button:?}"));
        if let Some(e) = t.reject {
            return Err(e);
        }
        Ok(())
    }
}
type Adapter = MacAxAdapter<Mock, Clock>;
