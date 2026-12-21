//! A disposable accessibility provider. Spoken commands still use the normal
//! local voice chain, harness, views, approval, focus checks and dispatch.
mod common;

use burnos::{
    Result,
    desktop::{Backend, Command, Controls, Desktop, Proposal, Shortcut, Target},
    harness::{Card, Harness, Reply, View},
};
use common::{ProfileDir, approval};
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
struct Window {
    focus: usize,
    secure: bool,
    browser: bool,
    shortcuts: Vec<Shortcut>,
    labels_read: usize,
    fields_read: usize,
    focused: Vec<(String, Option<usize>)>,
    presses: Vec<usize>,
    inserted: Vec<String>,
}
struct Fixture(Rc<RefCell<Window>>);
impl Backend for Fixture {
    fn browser(&self, pid: i32) -> bool {
        pid == 17 && self.0.borrow().browser
    }
    fn focus(&mut self) -> Result<Target> {
        let window = self.0.borrow();
        Ok(Target {
            pid: 17,
            window: "Practice".into(),
            focus: format!("Field {}", window.focus),
            secure: window.secure,
            editable: !window.secure,
        })
    }
    fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
        self.0.borrow_mut().labels_read += 1;
        Ok(["Cancel", "Apply", "Details", "Apply", "Options", "Exit"]
            .map(str::to_owned)
            .to_vec())
    }
    fn fields(&mut self, _: &Target) -> Result<Vec<String>> {
        self.0.borrow_mut().fields_read += 1;
        Ok(["Subject", "Search", "Title", "Search", "Notes"]
            .map(str::to_owned)
            .to_vec())
    }
    fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
        assert_eq!(self.focus()?, proposal.target);
        let mut w = self.0.borrow_mut();
        assert!(!w.secure);
        match &proposal.command {
            Command::FocusField(name) => {
                w.focused.push((name.clone(), proposal.selected_index()));
                w.focus += 1;
            }
            Command::Click(label) => {
                assert_eq!(label, "apply");
                w.presses.push(
                    proposal
                        .selected_index()
                        .expect("choose a specific instance"),
                );
            }
            Command::Type(text) => w.inserted.push(text.clone()),
            Command::Shortcut(op) => w.shortcuts.push(*op),
            _ => panic!("Unexpected action {proposal:?}"),
        }
        Ok("Applied.".into())
    }
}

fn open(dir: &ProfileDir, w: &Rc<RefCell<Window>>) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent"),
        None,
        Desktop::new(Fixture(w.clone()), false),
    )
}
fn list(r: Reply) -> Controls {
    if let View::Controls(page) = r.view {
        page
    } else {
        panic!("Expected controls, got {r:?}")
    }
}
fn exercise(mut say: impl FnMut(&mut Harness, &str) -> Result<Reply>) -> Result<()> {
    let dir = ProfileDir::fresh("choices")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    let mut ask = |text: &str| -> Result<Reply> {
        let result = say(&mut h, text)?;
        eprintln!("{text} → {}", result.text);
        Ok(result)
    };
    let all = list(ask("Show controls.")?);
    assert_eq!(all.first, 1);
    assert_eq!(all.total, 6);
    assert_eq!(all.labels, ["Cancel", "Apply", "Details", "Apply"]);
    assert_eq!(list(ask("More controls.")?).first, 5);
    assert_eq!(list(ask("Previous controls.")?), all);
    assert_eq!(list(ask("Read more.")?).labels, ["Options", "Exit"]);
    assert_eq!(list(ask("Repeat that.")?).first, 5);
    let ambiguous = list(ask("Click apply.")?);
    assert_eq!(ambiguous.labels, ["Apply", "Apply"]);
    assert_eq!(ambiguous, list(ask("Find controls for apply.")?));
    assert!(w.borrow().presses.is_empty());
    let r = ask("Click control two.")?;
    assert!(r.text.contains("match 2 of 2"), "{r:?}");
    assert!(w.borrow().presses.is_empty());
    let words = format!(
        "Confirm {}.",
        approval(&r).strip_prefix("confirm ").unwrap()
    );
    assert_eq!(ask(&words)?.card, Card::Desktop);
    assert_eq!(w.borrow().presses, [3]);
    let _ = ask(&words)?;
    assert_eq!(w.borrow().presses, [3]);
    assert!(!h.has_pending());
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn disambiguates_and_binds_the_original_control() -> Result<()> {
    exercise(|h, s| Ok(h.hear(s)))
}
#[test]
#[ignore = "requires BURNOS_MODELS"]
fn spoken_control_selection() -> Result<()> {
    exercise(common::spoken(Harness::hear)?)
}

#[test]
fn stays_in_scope_and_rejects_a_changed_target() -> Result<()> {
    let dir = ProfileDir::fresh("stale-choices")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    for phrase in [
        "Click control two",
        "Click control too",
        "Select control for",
    ] {
        assert_eq!(h.hear(phrase).card, Card::Error);
    }
    assert_eq!(w.borrow().labels_read, 0);
    list(h.hear("What can I click?"));
    assert_eq!(h.hear("Click control five").card, Card::Error);
    assert_eq!(h.hear("Click control two and exit").card, Card::Error);
    assert_eq!(h.hear("Select control for").card, Card::Approval);
    h.hear("cancel");
    assert_eq!(h.hear("Click control too").card, Card::Error);
    list(h.hear("Show numbered controls"));
    w.borrow_mut().focus += 1;
    assert_eq!(h.hear("Click control two").card, Card::Error);
    list(h.hear("Show buttons"));
    let r = h.hear("Click control too");
    w.borrow_mut().focus += 1;
    assert_eq!(h.hear(&approval(&r)).card, Card::Error);
    assert!(!h.has_pending());
    list(h.hear("Show controls"));
    h.hear("Show settings");
    assert_eq!(h.hear("Click control four").card, Card::Error);
    w.borrow_mut().secure = true;
    let captured = w.borrow().labels_read;
    for phrase in ["What can I click?", "Click apply", "Type something"] {
        assert_eq!(h.hear(phrase).card, Card::Error);
    }
    assert_eq!(w.borrow().labels_read, captured);
    assert!(w.borrow().presses.is_empty() && w.borrow().inserted.is_empty());
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn review_includes_the_literal_end_of_long_text() -> Result<()> {
    let dir = ProfileDir::fresh("literal-type")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    let text = "I am looking at the moon. ".repeat(15) + "A different ending!";
    let mut r = h.hear(&format!("Type {text}"));
    let mut review = String::new();
    for _ in 0..20 {
        assert_eq!(r.card, Card::Approval);
        let (page, hint) = r.text.rsplit_once("\nSay ").unwrap();
        review.push_str(page);
        if hint.starts_with("confirm ") {
            break;
        }
        assert!(hint.starts_with("read more"));
        assert!(w.borrow().inserted.is_empty());
        r = h.hear("Read more");
    }
    assert_eq!(review, format!("Type “{text}” in “Practice”?"));
    assert_eq!(h.hear(&approval(&r)).card, Card::Desktop);
    assert_eq!(w.borrow().inserted, [text]);
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn browser_shortcuts_recheck_the_front_app_and_leave_the_desktop_alone_on_failure() -> Result<()> {
    let dir = ProfileDir::fresh("browser-shortcuts")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    for request in [
        "New tab",
        "Find on this page",
        "Go back",
        "Go forward",
        "Reload this page",
    ] {
        assert_eq!(h.hear(request).card, Card::Error, "{request}");
    }
    assert!(w.borrow().shortcuts.is_empty());
    w.borrow_mut().browser = true;
    assert_eq!(h.hear("Open a new tab").card, Card::Desktop);
    assert_eq!(h.hear("Open the find bar").card, Card::Desktop);
    let r = h.hear("Go back in the browser");
    assert_eq!(r.card, Card::Approval);
    w.borrow_mut().browser = false;
    assert_eq!(h.hear(&approval(&r)).card, Card::Error);
    w.borrow_mut().browser = true;
    let r = h.hear("Reload this page");
    w.borrow_mut().focus += 1;
    assert_eq!(h.hear(&approval(&r)).card, Card::Error);
    let r = h.hear("Go forward");
    assert_eq!(h.hear(&approval(&r)).card, Card::Desktop);
    w.borrow_mut().secure = true;
    assert_eq!(h.hear("Open a new browser tab").card, Card::Error);
    w.borrow_mut().secure = false;
    w.borrow_mut().browser = false;
    let r = h.hear("Undo typing");
    assert_eq!(h.hear(&approval(&r)).card, Card::Desktop);
    assert_eq!(
        w.borrow().shortcuts,
        [
            Shortcut::NewTab,
            Shortcut::Find,
            Shortcut::Forward,
            Shortcut::Undo
        ]
    );
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn agent_shortcut_uses_a_review_even_when_direct_speech_can_run_it() -> Result<()> {
    let dir = ProfileDir::fresh("browser-agent")?;
    let w = Rc::new(RefCell::new(Window {
        browser: true,
        ..Default::default()
    }));
    let mut h = open(&dir, &w)?;
    let r = h.hear("Start an agent to open a new tab");
    assert_eq!(r.card, Card::Task, "{r:?}");
    let prompt = h.poll().expect("local action proposal");
    assert!(prompt.text.contains("new browser tab"), "{prompt:?}");
    assert!(w.borrow().shortcuts.is_empty());
    h.hear(&approval(&prompt));
    assert_eq!(w.borrow().shortcuts, [Shortcut::NewTab]);
    Ok(())
}

#[test]
fn fields_and_buttons_never_borrow_each_others_numbers() -> Result<()> {
    let dir = ProfileDir::fresh("field-choices")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    let c = list(h.hear("Show text fields"));
    assert!(c.fields);
    assert_eq!(c.total, 5);
    assert_eq!(c.labels[1], "Search");
    assert_eq!(h.hear("Click control two").card, Card::Error);
    let c = list(h.hear("Show controls"));
    assert!(!c.fields);
    assert_eq!(h.hear("Focus field two").card, Card::Error);
    let c = list(h.hear("Focus the search field"));
    assert_eq!(c.labels, ["Search", "Search"]);
    assert!(c.fields);
    let r = h.hear("Focus field two");
    assert_eq!(r.card, Card::Approval, "{r:?}");
    assert!(r.text.contains("Focus field 2") && r.text.contains("Search"));
    assert!(w.borrow().focused.is_empty());
    assert_eq!(h.hear(&approval(&r)).card, Card::Desktop);
    assert_eq!(w.borrow().focused, [("search".into(), Some(3))]);
    assert!(w.borrow().inserted.is_empty());
    assert!(w.borrow().presses.is_empty());
    let r = h.hear("Type Orbit");
    assert!(w.borrow().inserted.is_empty());
    assert_eq!(h.hear(&approval(&r)).card, Card::Desktop);
    assert_eq!(w.borrow().inserted, ["Orbit"]);
    assert!(h.profile().history.is_empty());
    Ok(())
}

#[test]
fn fields_recheck_focus_and_protection_and_respect_the_current_page() -> Result<()> {
    let dir = ProfileDir::fresh("field-scope")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    w.borrow_mut().secure = true;
    assert_eq!(h.hear("Where can I type").card, Card::Error);
    assert_eq!(h.hear("Focus the subject field").card, Card::Error);
    assert_eq!(w.borrow().fields_read, 0);
    w.borrow_mut().secure = false;
    list(h.hear("Show fields"));
    assert_eq!(h.hear("Focus field five").card, Card::Error);
    list(h.hear("Show fields"));
    assert_eq!(list(h.hear("More fields")).labels, ["Notes"]);
    let r = h.hear("Focus field number five");
    w.borrow_mut().focus += 1;
    assert_eq!(h.hear(&approval(&r)).card, Card::Error);
    let r = h.hear("Focus the subject field");
    w.borrow_mut().secure = true;
    assert_eq!(h.hear(&approval(&r)).card, Card::Error);
    assert!(w.borrow().focused.is_empty());
    w.borrow_mut().secure = false;
    let r = h.hear("Focus field called Subject");
    assert_eq!(h.hear(&approval(&r)).card, Card::Desktop);
    assert_eq!(w.borrow().focused, [("subject".into(), None)]);
    assert!(w.borrow().inserted.is_empty());
    Ok(())
}

#[test]
fn local_agent_uses_the_same_field_review() -> Result<()> {
    let dir = ProfileDir::fresh("field-agent")?;
    let w = Rc::new(RefCell::new(Window::default()));
    let mut h = open(&dir, &w)?;
    let r = h.hear("Start a local agent to focus the subject field");
    assert_eq!(r.card, Card::Task, "{r:?}");
    let prompt = h.poll().expect("local action proposal");
    assert!(
        prompt.text.contains("subject") && prompt.text.contains("Practice"),
        "{prompt:?}"
    );
    assert!(w.borrow().focused.is_empty());
    h.hear(&approval(&prompt));
    assert_eq!(w.borrow().focused, [("subject".into(), None)]);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS"]
fn spoken_browser_and_field_focus() -> Result<()> {
    let dir = ProfileDir::fresh("field-voice")?;
    let w = Rc::new(RefCell::new(Window {
        browser: true,
        ..Default::default()
    }));
    let mut h = open(&dir, &w)?;
    let mut say = common::spoken(|h, line| {
        let answer = h.hear(line);
        eprintln!("{line} → {}", answer.text);
        answer
    })?;
    assert_eq!(say(&mut h, "Open a new tab.")?.card, Card::Desktop);
    assert_eq!(w.borrow().shortcuts, [Shortcut::NewTab]);
    assert!(list(say(&mut h, "Show text fields.")?).fields);
    let r = say(&mut h, "Focus field two.")?;
    assert_eq!(r.card, Card::Approval);
    assert_eq!(say(&mut h, &approval(&r))?.card, Card::Desktop);
    assert_eq!(w.borrow().focused, [("search".into(), Some(1))]);
    let r = say(&mut h, "Type blue sky.")?;
    assert_eq!(r.card, Card::Approval);
    say(&mut h, &approval(&r))?;
    assert_eq!(w.borrow().inserted.len(), 1);
    assert!(w.borrow().inserted[0].to_lowercase().contains("blue sky"));
    assert!(h.profile().history.is_empty());
    Ok(())
}
