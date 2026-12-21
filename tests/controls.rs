//! A disposable accessibility provider. Spoken commands still use the normal
//! local voice chain, harness, views, approval, focus checks and dispatch.
mod common;

use burnos::{
    Result,
    desktop::{Backend, Command, Controls, Desktop, Proposal, Target},
    harness::{Card, Harness, Reply, View},
};
use common::{ProfileDir, approval};
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
struct Window {
    focus: usize,
    secure: bool,
    labels_read: usize,
    presses: Vec<usize>,
    inserted: Vec<String>,
}
struct Fixture(Rc<RefCell<Window>>);
impl Backend for Fixture {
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
    fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
        assert_eq!(self.focus()?, proposal.target);
        let mut w = self.0.borrow_mut();
        assert!(!w.secure);
        match &proposal.command {
            Command::Click(label) => {
                assert_eq!(label, "apply");
                w.presses.push(
                    proposal
                        .selected_index()
                        .expect("choose a specific instance"),
                );
            }
            Command::Type(text) => w.inserted.push(text.clone()),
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
