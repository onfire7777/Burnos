//! Windows task tools use the Windows computer-use adapter. The existing
//! approval card still has to accept the proposal before `perform_reviewed`.
//! macOS keeps the accessibility desktop path. Labels stay on this computer.
use super::*;
use crate::desktop::Controls;
use crate::platform::win_agent::{Adapter, Failure, Report, Scope, View};

fn message(error: Failure) -> String {
    match error {
        Failure::Stale => "That window list is no longer current. Show the controls again.",
        Failure::NotForeground => "That window is not in front. Bring it forward, then show the controls again.",
        Failure::Protected => "Protected field. Screen reading is paused.",
        Failure::Limit => "That window has too many controls to list.",
        Failure::Unavailable => "Windows computer use is unavailable.",
        Failure::Cancelled => "The Windows action was stopped.",
        Failure::Unsupported => "That control cannot do this action.",
        Failure::Uncertain => "Input may have reached the app. Do not repeat it. Show the controls again.",
        Failure::InvalidText => "Use short text without credentials or control characters.",
    }
    .into()
}

impl Harness {
    fn windows_adapter(&mut self) -> &mut Adapter {
        self.windows_agent
            .get_or_insert_with(|| Adapter::new(Scope::Desktop))
    }

    pub(super) fn propose_windows_capture(&mut self) -> Result<(Action, String)> {
        let adapter = self.windows_adapter();
        let list = adapter.windows().map_err(message)?;
        let number = list
            .windows
            .iter()
            .position(|window| window.foreground)
            .map(|index| index + 1)
            .ok_or("No front window is available.")?;
        let title = list.windows[number - 1].title();
        self.windows_list = Some((list.id, number));
        Ok((
            Action::WindowsCapture,
            format!(
                "Show the accessible controls in “{}” locally?",
                clip(&title, 96)
            ),
        ))
    }

    pub(super) fn propose_windows_click(&mut self, element: usize) -> Result<(Action, String)> {
        let snapshot = self
            .windows_snapshot
            .ok_or("Show the controls before choosing a number.")?;
        let review = self
            .windows_adapter()
            .propose(snapshot, element, crate::platform::win_agent::Action::Invoke)
            .map_err(message)?;
        let summary = format!(
            "Click control {} “{}” in “{}”?",
            review.number(),
            clip(&review.control().label(), 48),
            clip(&review.window().title(), 96)
        );
        self.windows_review = Some(review);
        self.windows_snapshot = None;
        Ok((Action::WindowsReviewed, summary))
    }

    pub(super) fn propose_windows_type(&mut self, text: String) -> Result<(Action, String)> {
        let adapter = self.windows_adapter();
        let list = adapter.windows().map_err(message)?;
        let number = list
            .windows
            .iter()
            .position(|window| window.foreground)
            .map(|index| index + 1)
            .ok_or("No front window is available.")?;
        let observation = adapter
            .inspect(list.id, number, View::Fields)
            .map_err(message)?;
        let field = observation
            .controls
            .iter()
            .position(|control| control.focused)
            .map(|index| index + 1)
            .ok_or("Focus a text field before typing.")?;
        let review = adapter
            .propose(
                observation.id,
                field,
                crate::platform::win_agent::Action::EnterText(text.clone()),
            )
            .map_err(message)?;
        let summary = format!(
            "Type “{}” into “{}”?",
            clip(&text, 48),
            clip(&review.control().label(), 48)
        );
        self.windows_review = Some(review);
        self.windows_snapshot = None;
        Ok((Action::WindowsReviewed, summary))
    }

    pub(super) fn capture_windows_controls(&mut self) -> Result<Reply> {
        let (inventory, number) = self
            .windows_list
            .take()
            .ok_or("The window list expired. Show the controls again.")?;
        let observation = self
            .windows_adapter()
            .inspect(inventory, number, View::Buttons)
            .map_err(message)?;
        self.windows_snapshot = Some(observation.id);
        let labels = observation
            .controls
            .iter()
            .map(|control| control.label())
            .collect::<Vec<_>>();
        let page = Controls {
            fields: false,
            window: observation.window.title(),
            first: 1,
            total: labels.len(),
            labels,
        };
        Ok(controls::display(page))
    }

    pub(super) fn perform_windows_review(&mut self) -> Result<Reply> {
        let review = self
            .windows_review
            .take()
            .ok_or("That Windows review is no longer waiting.")?;
        let outcome = self.windows_adapter().perform_reviewed(review);
        let report = Report::from(outcome);
        Ok(Reply::new(Card::Desktop, report.next))
    }

    pub(super) fn clear_windows_agent(&mut self) {
        self.windows_review = None;
        self.windows_snapshot = None;
        self.windows_list = None;
        if let Some(adapter) = self.windows_agent.as_mut() {
            adapter.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_capture_calls_the_windows_adapter() {
        let dir = crate::store::fixture();
        let mut harness = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            crate::desktop::Desktop::new(crate::desktop::Detached, true),
        )
        .unwrap();
        let error = harness.propose_windows_capture().unwrap_err().to_string();
        assert!(
            harness.windows_agent.is_some(),
            "capture should construct the Windows adapter"
        );
        #[cfg(not(windows))]
        assert_eq!(error, "Windows computer use is unavailable.");
        let click = harness.propose_windows_click(1).unwrap_err().to_string();
        assert_eq!(click, "Show the controls before choosing a number.");
        let typed = harness
            .propose_windows_type("hello".into())
            .unwrap_err()
            .to_string();
        #[cfg(not(windows))]
        assert_eq!(typed, "Windows computer use is unavailable.");
        let _ = std::fs::remove_dir_all(dir);
    }
}
