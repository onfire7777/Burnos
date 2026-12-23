//! Never aim the test at a user's real window, even if the fixture loses focus.
use super::*;
use crate::platform::win_agent::{
    Action, Adapter, Delivery, Effect, Entry, Failure, Observation, Operation, Report, Scope, View,
};

fn read(agent: &mut Adapter, child: &Fixture, view: View) -> Result<Observation, Failure> {
    assert!(child.frame().is_some());
    let list = agent.windows()?;
    let i = list
        .windows
        .iter()
        .position(|w| w.foreground && w.pid == child.0.id())
        .unwrap();
    agent.inspect(list.id, i + 1, view)
}

#[test]
#[ignore = "requires a disposable interactive Windows desktop"]
fn foreground_agent() {
    let child = Fixture(
        Process::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "platform::win_access::fixture::target_binding",
            ])
            .env(CHILD, "1")
            .spawn()
            .unwrap(),
    );
    eventually(|| child.frame().is_some());
    let mut agent = Adapter::new(Scope::Process(child.0.id()));
    child.message(3);
    assert!(matches!(
        read(&mut agent, &child, View::Fields),
        Err(Failure::Protected)
    ));
    child.message(2);
    let fields = read(&mut agent, &child, View::Fields).unwrap();
    assert_eq!(fields.controls.len(), 2);
    let first = fields.controls.iter().position(|c| !c.focused).unwrap() + 1;
    let review = agent.propose(fields.id, first, Action::Focus).unwrap();
    assert_eq!(agent.perform_reviewed(review), Ok(Effect::FocusVerified));
    child.message(8);
    let fields = read(&mut agent, &child, View::Fields).unwrap();
    assert!(fields.controls[first - 1].focused);
    assert_eq!(
        fields.controls[first - 1].operation,
        Operation::Focus {
            entry: Some(Entry::ReplaceSelection)
        }
    );
    let review = agent
        .propose(fields.id, first, Action::EnterText("🎙é".into()))
        .unwrap();
    assert_eq!(agent.perform_reviewed(review), Ok(Effect::CaretVerified));
    assert_eq!(child.message(7), 1);
    let controls = read(&mut agent, &child, View::Buttons).unwrap();
    let apply = controls
        .controls
        .iter()
        .position(|c| c.label == "Apply")
        .unwrap()
        + 1;
    let stale = agent.propose(controls.id, apply, Action::Invoke).unwrap();
    child.message(4);
    child.message(5);
    let refused = Report::from(agent.perform_reviewed(stale));
    assert_eq!(refused.delivery, Delivery::NotDelivered);
    assert_eq!(child.message(6), 0);
    let controls = read(&mut agent, &child, View::Buttons).unwrap();
    let apply = controls
        .controls
        .iter()
        .position(|c| c.label == "Apply")
        .unwrap()
        + 1;
    let review = agent.propose(controls.id, apply, Action::Invoke).unwrap();
    assert_eq!(agent.perform_reviewed(review), Ok(Effect::Delivered));
    eventually(|| child.message(6) == 1);
    assert_eq!(child.message(10), 5);
}
