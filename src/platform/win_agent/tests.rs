use super::*;

fn fixture_window(pid: u32) -> Window {
    Window {
        pid,
        handle: 91,
        created: 72,
        title: "Fictional form".into(),
        foreground: true,
        minimized: false,
        enabled: true,
        dpi: 144,
    }
}

#[test]
fn inventory_is_scoped_capped_and_does_not_export_handles_or_secrets() {
    let mut rows = Inventory::default();
    let scope = Scope::Process(73);
    rows.push(scope, fixture_window(74));
    rows.push(
        scope,
        Window {
            title: "password=fictional".into(),
            ..fixture_window(73)
        },
    );
    assert!(rows.windows.is_empty());
    for i in 0..=MAX_WINDOWS {
        rows.push(
            scope,
            Window {
                handle: i + 1,
                ..fixture_window(73)
            },
        );
    }
    assert_eq!(rows.windows.len(), MAX_WINDOWS);
    assert!(rows.truncated);
    let wire = serde_json::to_string(&rows).unwrap();
    assert!(!wire.contains("handle") && !wire.contains("created"));
    assert!(wire.contains("Fictional form"));
}
use std::sync::{Arc, Mutex, atomic::AtomicUsize};

fn button() -> ControlState {
    ControlState {
        label: "Apply".into(),
        role: 50000,
        focused: false,
        operation: Operation::Invoke,
    }
}

#[derive(Default)]
struct Fixture {
    controls: Mutex<Vec<ControlState>>,
    calls: AtomicUsize,
    fail_after_start: std::sync::atomic::AtomicBool,
    recycled: std::sync::atomic::AtomicBool,
    // Returned as is, to check what the adapter refuses from a faulty provider.
    raw: Mutex<Option<Vec<Window>>>,
}
impl Provider for Arc<Fixture> {
    fn inventory(&mut self, scope: Scope, _: Option<u64>) -> Result<Inventory, Failure> {
        let mut list = Inventory::default();
        if let Some(windows) = self.raw.lock().unwrap().take() {
            list.windows = windows;
            return Ok(list);
        }
        list.push(scope, fixture_window(73));
        list.push(
            scope,
            Window {
                foreground: false,
                handle: 11,
                ..fixture_window(73)
            },
        );
        if self.recycled.load(Ordering::Relaxed) {
            for row in &mut list.windows {
                row.created += 1;
            }
        }
        Ok(list)
    }
    fn capture(&mut self, _: &Window, _: View) -> Result<Vec<ControlState>, Failure> {
        Ok(self.controls.lock().unwrap().clone())
    }
    fn commit(&mut self, plan: Plan, ticket: Ticket) -> Result<Effect, Failure> {
        let controls = self.controls.lock().unwrap();
        if controls.get(plan.index) != Some(&plan.control) {
            return Err(Failure::Stale);
        }
        if !ticket.start() {
            return Err(Failure::Cancelled);
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_after_start.load(Ordering::Relaxed) {
            return Err(Failure::Unavailable);
        }
        if let Action::EnterText(text) = &plan.action {
            assert_eq!(text, "Orbit café 🎙");
        }
        Ok(plan.effect())
    }
}

#[test]
fn capture_requires_current_foreground_inventory_and_bounds_serialized_state() {
    let provider = Arc::new(Fixture::default());
    *provider.controls.lock().unwrap() = vec![button(); MAX_CONTROLS + 1];
    let mut adapter = Adapter::with_provider(Scope::Desktop, provider);
    let first = adapter.windows().unwrap();
    assert!(matches!(
        adapter.inspect(first.id, 2, View::Buttons),
        Err(Failure::NotForeground)
    ));
    let next = adapter.windows().unwrap();
    assert!(matches!(
        adapter.inspect(first.id, 1, View::Buttons),
        Err(Failure::Stale)
    ));
    let last = adapter.windows().unwrap();
    assert_ne!(next.id, last.id);
    let view = adapter.inspect(last.id, 1, View::Buttons).unwrap();
    assert_eq!(view.controls.len(), MAX_CONTROLS);
    assert!(view.truncated);
    assert_eq!(
        serde_json::to_value(&view).unwrap()["controls"][1]["operation"],
        "invoke"
    );
    assert!(matches!(
        adapter.inspect(last.id, 1, View::Buttons),
        Err(Failure::Stale)
    ));
}
fn inspect_fixture(rows: Vec<ControlState>, view: View) -> (Adapter, Arc<Fixture>, Observation) {
    let p = Arc::new(Fixture::default());
    *p.controls.lock().unwrap() = rows;
    let mut a = Adapter::with_provider(Scope::Process(73), p.clone());
    let list = a.windows().unwrap();
    let snapshot = a.inspect(list.id, 1, view).unwrap();
    (a, p, snapshot)
}

#[test]
fn process_scope_cannot_follow_recycled_pid_across_inventory_refresh() {
    let (mut a, p, _) = inspect_fixture(vec![button()], View::Buttons);
    a.clear();
    p.recycled.store(true, Ordering::Relaxed);
    assert!(matches!(a.windows(), Err(Failure::Stale)));
    assert!(a.list.is_none());
}

#[test]
fn duplicate_labels_use_exact_slot_and_a_local_single_use_review() {
    let (mut a, p, mut obs) = inspect_fixture(vec![button(), button()], View::Buttons);
    obs.controls[1].label = "not approved".into();
    let review = a.propose(obs.id, 2, Action::Invoke).unwrap();
    assert_eq!(review.control().label, "Apply");
    assert_eq!(review.number(), 2);
    assert_eq!(review.window().pid, 73);
    assert_eq!(p.calls.load(Ordering::Relaxed), 0);
    assert_eq!(a.perform_reviewed(review), Ok(Effect::Delivered));
    assert_eq!(p.calls.load(Ordering::Relaxed), 1);
    assert!(matches!(
        a.propose(obs.id, 2, Action::Invoke),
        Err(Failure::Stale)
    ));
}
#[test]
fn provider_failure_after_native_start_is_unknown_and_never_replayed() {
    let (mut a, p, obs) = inspect_fixture(vec![button()], View::Buttons);
    p.fail_after_start.store(true, Ordering::Relaxed);
    let r = a.propose(obs.id, 1, Action::Invoke).unwrap();
    assert_eq!(a.perform_reviewed(r), Err(Failure::Uncertain));
    assert_eq!(p.calls.load(Ordering::Relaxed), 1);
    assert!(matches!(
        a.propose(obs.id, 1, Action::Invoke),
        Err(Failure::Stale)
    ));
}
#[test]
fn stop_handle_expiration_and_reinspection_revoke_reviews() {
    let (mut a, p, obs) = inspect_fixture(vec![button()], View::Buttons);
    let r = a.propose(obs.id, 1, Action::Invoke).unwrap();
    let stop = r.stop_handle();
    assert!(stop.cancel());
    assert_eq!(a.perform_reviewed(r), Err(Failure::Cancelled));
    let list = a.windows().unwrap();
    let v = a.inspect(list.id, 1, View::Buttons).unwrap();
    let r = a.propose(v.id, 1, Action::Invoke).unwrap();
    a.windows().unwrap();
    assert_eq!(a.perform_reviewed(r), Err(Failure::Stale));
    let list = a.windows().unwrap();
    let v = a.inspect(list.id, 1, View::Buttons).unwrap();
    a.current.as_mut().unwrap().0 -= FRESH;
    assert!(matches!(
        a.propose(v.id, 1, Action::Invoke),
        Err(Failure::Stale)
    ));
    assert_eq!(p.calls.load(Ordering::Relaxed), 0);
}
#[test]
fn failed_inspection_returns_only_a_typed_failure_and_no_partial_targets() {
    let p = Arc::new(Fixture::default());
    let mut a = Adapter::with_provider(Scope::Process(73), p.clone());
    *p.controls.lock().unwrap() = vec![
        button(),
        ControlState {
            label: "password=fictional".into(),
            ..button()
        },
    ];
    let list = a.windows().unwrap();
    assert!(matches!(
        a.inspect(list.id, 1, View::Buttons),
        Err(Failure::Protected)
    ));
    assert!(a.current.is_none());
    for code in [Failure::Limit, Failure::Uncertain, Failure::Protected] {
        assert!(serde_json::to_value(code).unwrap().is_string());
    }
}

#[test]
fn invisible_direction_marks_cannot_hide_or_reorder_a_review() {
    for text in [
        "near\u{200f}by",
        "near\u{061c}by",
        "\u{200b}",
        "text\u{feff}",
    ] {
        let (mut a, _, v) = inspect_fixture(vec![field(true)], View::Fields);
        assert!(matches!(
            a.propose(v.id, 1, Action::EnterText(text.into())),
            Err(Failure::InvalidText)
        ));
    }
}

fn field(focused: bool) -> ControlState {
    ControlState {
        label: "Text field".into(),
        role: 50004,
        focused,
        operation: Operation::Focus {
            entry: focused.then_some(Entry::Insert),
        },
    }
}

#[test]
fn focus_and_unicode_entry_need_distinct_observations_and_approvals() {
    let (mut a, p, obs) = inspect_fixture(vec![field(false)], View::Fields);
    let r = a.propose(obs.id, 1, Action::Focus).unwrap();
    assert_eq!(a.perform_reviewed(r), Ok(Effect::FocusVerified));
    let enter = || Action::EnterText("Orbit café 🎙".into());
    assert!(matches!(a.propose(obs.id, 1, enter()), Err(Failure::Stale)));
    *p.controls.lock().unwrap() = vec![field(true)];
    let list = a.windows().unwrap();
    let v = a.inspect(list.id, 1, View::Fields).unwrap();
    let r = a.propose(v.id, 1, enter()).unwrap();
    assert!(matches!(r.action(),Action::EnterText(text) if text=="Orbit café 🎙"));
    let effect = a.perform_reviewed(r).unwrap();
    assert_eq!(effect, Effect::CaretVerified);
    assert!(!serde_json::to_string(&effect).unwrap().contains("Orbit"));
    assert_eq!(p.calls.load(Ordering::Relaxed), 2);
}
#[test]
fn review_distinguishes_selection_replacement_from_value_append() {
    for entry in [Entry::ReplaceSelection, Entry::Append] {
        let row = ControlState {
            operation: Operation::Focus { entry: Some(entry) },
            ..field(true)
        };
        let (mut a, _, v) = inspect_fixture(vec![row], View::Fields);
        let r = a
            .propose(v.id, 1, Action::EnterText("Orbit café 🎙".into()))
            .unwrap();
        assert_eq!(
            r.control().operation,
            Operation::Focus { entry: Some(entry) }
        );
        let expected = if entry == Entry::Append {
            Effect::ValueVerified
        } else {
            Effect::CaretVerified
        };
        assert_eq!(a.perform_reviewed(r), Ok(expected));
    }
}
#[test]
fn typing_must_be_short_literal_and_safe_in_an_already_focused_editor() {
    for text in [
        "".into(),
        "x".repeat(1025),
        "two\nlines".into(),
        "x\0y".into(),
        "api key is fictional".into(),
        "\u{202E}hidden".into(),
        "\u{fe0f} \u{fe0f}".into(),
    ] {
        let (mut a, p, obs) = inspect_fixture(vec![field(true)], View::Fields);
        assert!(matches!(
            a.propose(obs.id, 1, Action::EnterText(text)),
            Err(Failure::InvalidText)
        ));
        assert_eq!(p.calls.load(Ordering::Relaxed), 0);
    }
    let (mut a, _, obs) = inspect_fixture(vec![field(false)], View::Fields);
    assert!(matches!(
        a.propose(obs.id, 1, Action::EnterText("sample".into())),
        Err(Failure::Unsupported)
    ));
}
#[test]
fn activation_revalidates_state_and_refuses_a_second_expand() {
    for operation in [
        Operation::Toggle { state: 0 },
        Operation::Select { selected: false },
        Operation::Expand { collapsed: true },
    ] {
        let (mut a, p, obs) = inspect_fixture(
            vec![ControlState {
                operation,
                ..button()
            }],
            View::Buttons,
        );
        let r = a.propose(obs.id, 1, Action::Invoke).unwrap();
        assert_eq!(r.control().operation, operation);
        p.controls.lock().unwrap()[0].operation = Operation::Invoke;
        assert_eq!(a.perform_reviewed(r), Err(Failure::Stale));
        assert_eq!(p.calls.load(Ordering::Relaxed), 0);
    }
    let (mut a, _, obs) = inspect_fixture(
        vec![ControlState {
            operation: Operation::Expand { collapsed: false },
            ..button()
        }],
        View::Buttons,
    );
    assert!(matches!(
        a.propose(obs.id, 1, Action::Invoke),
        Err(Failure::Unsupported)
    ));
}

/// Edge deliberately puts U+200B in every window title.
#[test]
fn a_title_with_invisible_marks_is_listed_as_a_person_would_read_it() {
    let mut rows = Inventory::default();
    rows.push(
        Scope::Process(73),
        Window {
            title: "Orbit - Profile 1 - Microsoft\u{200b} Edge".into(),
            ..fixture_window(73)
        },
    );
    assert_eq!(rows.windows.len(), 1);
    let wire = serde_json::to_value(&rows).unwrap();
    assert_eq!(
        wire["windows"][0]["title"],
        "Orbit - Profile 1 - Microsoft Edge"
    );
}

#[test]
fn withheld_windows_are_counted_without_naming_them() {
    let mut rows = Inventory::default();
    for (pid, title) in [
        (73, "password=fictional"),
        (73, "\u{200b}\u{feff}"),
        (74, "password=out of scope"),
    ] {
        rows.push(
            Scope::Process(73),
            Window {
                title: title.into(),
                ..fixture_window(pid)
            },
        );
    }
    let wire = serde_json::to_value(&rows).unwrap();
    assert_eq!(wire["withheld"], 2);
    assert_eq!(wire["windows"], serde_json::json!([]));
}

#[test]
fn invisible_marks_in_one_label_do_not_blind_the_agent_to_a_window() {
    let row = |label: &str| ControlState {
        label: label.into(),
        ..button()
    };
    let rows = vec![row("Sa\u{200f}ve"), row("\u{200b}"), row("Done")];
    let (mut a, _, v) = inspect_fixture(rows.clone(), View::Buttons);
    assert_eq!(
        serde_json::to_value(&v).unwrap()["controls"][0]["label"],
        "Save"
    );
    // A name nobody can read cannot be reviewed, but it keeps its position.
    assert!(matches!(
        a.propose(v.id, 2, Action::Invoke),
        Err(Failure::Unsupported)
    ));
    let (mut a, p, v) = inspect_fixture(rows, View::Buttons);
    let r = a.propose(v.id, 1, Action::Invoke).unwrap();
    // The provider still compares the exact original label before input.
    assert_eq!(a.perform_reviewed(r), Ok(Effect::Delivered));
    assert_eq!(p.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn wire_state_uses_names_instead_of_windows_constants() {
    for (role, name) in [
        (50000, "button"),
        (50002, "checkbox"),
        (50004, "text_field"),
        (50019, "tab"),
        (1, "control"),
    ] {
        let wire = serde_json::to_value(ControlState { role, ..button() }).unwrap();
        assert_eq!(wire["role"], name);
    }
    for (state, name) in [
        (0, "unchecked"),
        (1, "checked"),
        (2, "mixed"),
        (9, "unknown"),
    ] {
        let wire = serde_json::to_value(Operation::Toggle { state }).unwrap();
        assert_eq!(wire["toggle"]["state"], name);
    }
}

#[test]
fn a_report_says_whether_input_was_sent_and_what_to_do_next() {
    let (mut a, p, v) = inspect_fixture(vec![button()], View::Buttons);
    let r = a.propose(v.id, 1, Action::Invoke).unwrap();
    p.controls.lock().unwrap()[0].label = "Delete".into();
    let refused = serde_json::to_value(Report::from(a.perform_reviewed(r))).unwrap();
    assert_eq!(refused["delivery"], "not_delivered");
    assert_eq!(refused["error"], "stale");
    assert!(refused.get("effect").is_none());
    assert_eq!(p.calls.load(Ordering::Relaxed), 0);

    let (mut a, p, v) = inspect_fixture(vec![button()], View::Buttons);
    let r = a.propose(v.id, 1, Action::Invoke).unwrap();
    p.fail_after_start.store(true, Ordering::Relaxed);
    let unknown = serde_json::to_value(Report::from(a.perform_reviewed(r))).unwrap();
    assert_eq!(unknown["delivery"], "uncertain");
    assert!(unknown["next"].as_str().unwrap().contains("Do not repeat"));
    assert_eq!(p.calls.load(Ordering::Relaxed), 1);

    // An accepted press is not a verified result, so it must ask for a look.
    let sent = serde_json::to_value(Report::from(Ok(Effect::Delivered))).unwrap();
    assert_eq!(sent["delivery"], "delivered");
    assert_eq!(sent["effect"], "delivered");
    assert!(sent.get("error").is_none());
    assert!(sent["next"].as_str().unwrap().contains("not verified"));
}

#[test]
fn only_an_uncertain_failure_can_have_reached_the_app() {
    for error in [
        Failure::Stale,
        Failure::NotForeground,
        Failure::Protected,
        Failure::Limit,
        Failure::Unavailable,
        Failure::Cancelled,
        Failure::Unsupported,
        Failure::InvalidText,
        Failure::Uncertain,
    ] {
        let report = Report::from(Err(error));
        assert_eq!(
            report.delivery == Delivery::Uncertain,
            error == Failure::Uncertain
        );
        assert_ne!(report.delivery, Delivery::Delivered);
        assert!(!report.next.is_empty(), "{error:?}");
    }
}

#[test]
fn an_old_review_cannot_borrow_a_newer_approval() {
    let (mut a, p, v) = inspect_fixture(vec![button(), button()], View::Buttons);
    let old = a.propose(v.id, 1, Action::Invoke).unwrap();
    let list = a.windows().unwrap();
    let v = a.inspect(list.id, 1, View::Buttons).unwrap();
    let _newer = a.propose(v.id, 2, Action::Invoke).unwrap();
    assert_eq!(a.perform_reviewed(old), Err(Failure::Stale));
    assert_eq!(p.calls.load(Ordering::Relaxed), 0);
}

#[test]
fn an_entry_method_without_keyboard_focus_does_not_permit_typing() {
    let unfocused = ControlState {
        focused: false,
        ..field(true)
    };
    let (mut a, p, v) = inspect_fixture(vec![unfocused], View::Fields);
    assert!(matches!(
        a.propose(v.id, 1, Action::EnterText("sample".into())),
        Err(Failure::Unsupported)
    ));
    assert_eq!(p.calls.load(Ordering::Relaxed), 0);
}

/// A sample of the marks that `shown` removes.
const HIDDEN: [char; 16] = [
    '\u{ad}',
    '\u{34f}',
    '\u{61c}',
    '\u{115f}',
    '\u{180e}',
    '\u{200b}',
    '\u{202e}',
    '\u{2060}',
    '\u{2064}',
    '\u{206f}',
    '\u{3164}',
    '\u{fe0f}',
    '\u{feff}',
    '\u{fff9}',
    '\u{e0041}',
    '\u{e0100}',
];

/// One made-up value for each kind of credential the shared check knows.
const SECRETS: [&str; 14] = [
    "password=fictional",
    "api_key: fictional",
    "sessionToken: fictional",
    "Cookie: sid=12345",
    "Authorization: fictional",
    "Bearer fictional1",
    "Basic dGVzdDphYmNk",
    "--token fictional",
    "my passcode is fictional",
    concat!("s", "k-1234567890abcdef"),
    concat!("AK", "IA0123456789ABCDEF"),
    concat!("AI", "za0123456789abcdefghijABCDEFGHIJ01234"),
    concat!("12345678", ":0123456789abcdefghijABCDEFGHIJ"),
    concat!("ey", "Jexample.eyJexample.signature"),
];

/// Whether `text` is refused as a window title, a control label and typing.
fn refused(text: &str) -> [bool; 3] {
    let mut rows = Inventory::default();
    rows.push(
        Scope::Process(73),
        Window {
            title: text.into(),
            ..fixture_window(73)
        },
    );
    let p = Arc::new(Fixture::default());
    *p.controls.lock().unwrap() = vec![ControlState {
        label: text.into(),
        ..button()
    }];
    let mut a = Adapter::with_provider(Scope::Process(73), p);
    let list = a.windows().unwrap();
    let label = a.inspect(list.id, 1, View::Buttons).err();
    assert_eq!(a.current.is_none(), label.is_some());
    let (mut a, _, v) = inspect_fixture(vec![field(true)], View::Fields);
    let typed = a.propose(v.id, 1, Action::EnterText(text.into())).err();
    [
        (rows.windows.len(), rows.withheld) == (0, 1),
        label == Some(Failure::Protected),
        typed == Some(Failure::InvalidText),
    ]
}

/// One mark can split a credential while others touch it, blurring where it
/// starts or ends, or stand in for its spaces. Try every split.
#[test]
fn no_hidden_marks_can_smuggle_a_credential_into_a_title_or_label() {
    for secret in SECRETS {
        assert!(crate::privacy::sensitive(secret), "{secret}");
        for (i, inside) in HIDDEN.into_iter().enumerate() {
            let before = HIDDEN[(i + 5) % HIDDEN.len()];
            let after = HIDDEN[(i + 11) % HIDDEN.len()];
            for cut in 1..secret.len() {
                let (head, tail) = secret.split_at(cut);
                let split = format!("{head}{inside}{tail}");
                for text in [
                    format!("Café{before}{split}"),
                    format!("Orbit{before}{split}{after}Orbit"),
                    format!("{before}{head}{inside}{after}{tail}{inside}Orbit"),
                    format!("Orbit{after}{split}{after}Orbit").replace(' ', &before.to_string()),
                    split,
                ] {
                    assert!(!safe(&text, CAPTION), "{text:?}");
                    if cut == secret.len() / 2 {
                        assert_eq!(refused(&text), [true; 3], "{text:?}");
                    }
                }
            }
        }
    }
}

/// Neither the original nor the displayed text gives these away on its own.
#[test]
fn a_credential_is_found_between_marks_when_the_whole_text_looks_public() {
    for secret in &SECRETS[9..13] {
        let (head, tail) = secret.split_at(2);
        let text = format!("Orbit\u{200b}{head}\u{34f}{tail}\u{200b}Orbit");
        assert!(!crate::privacy::sensitive(&text), "{text:?}");
        assert!(!crate::privacy::sensitive(&shown(&text)), "{text:?}");
        assert_eq!(refused(&text), [true; 3], "{text:?}");
    }
}

/// They end a line like `\n`. Dropping one would join two words, and keeping
/// it would put a second line in a review.
#[test]
fn unicode_line_breaks_are_refused_like_any_other_line_break() {
    for mark in ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'] {
        for text in [
            format!("Save{mark}changes"),
            format!("Save{mark}"),
            format!("Orbit{mark}{}\u{34f}{}", "s", &SECRETS[9][1..]),
            format!("Orbit{mark}{}{mark}{}", "sk", &SECRETS[9][2..]),
        ] {
            assert_eq!(refused(&text), [true; 3], "{text:?}");
        }
    }
}

/// Real text that uses these marks must stay readable.
#[test]
fn ordinary_text_with_hidden_marks_is_still_listed() {
    for (text, read) in [
        // Edge, a hyphenated German link, a Windows date, Persian, Khmer.
        ("Orbit - Microsoft\u{200b} Edge", "Orbit - Microsoft Edge"),
        (
            "Kranken\u{ad}versicherungs\u{ad}bei\u{ad}trag be\u{ad}rech\u{ad}nen",
            "Krankenversicherungsbeitrag berechnen",
        ),
        (
            "\u{200e}12/\u{200e}22/\u{200e}2026 \u{200f}\u{200e}10:41 PM",
            "12/22/2026 10:41 PM",
        ),
        ("می\u{200c}خواهم", "میخواهم"),
        ("សូម\u{200b}ស្វាគមន៍\u{200b}មក", "សូមស្វាគមន៍មក"),
        ("I \u{2764}\u{fe0f} Rust", "I \u{2764} Rust"),
    ] {
        assert_eq!(refused(text)[..2], [false; 2], "{text:?}");
        assert_eq!(shown(text), read);
    }
    // Marks beside a space or between two letters outside ASCII cost nothing.
    for harmless in ["សូម\u{200b}".repeat(40), "\u{200e}12 \u{200f}".repeat(40)] {
        assert_eq!(refused(&harmless)[..2], [false; 2], "{harmless:?}");
    }
    // Each other mark doubles the work, so a hostile page could stall a call.
    let most = "Bei\u{ad}trag ".repeat(MAX_MARKS);
    assert_eq!(refused(&most)[..2], [false; 2]);
    assert_eq!(refused(&format!("{most}Bei\u{ad}trag")), [true; 3]);
}

/// Tag characters can spell instructions to a model that no person can see.
#[test]
fn an_agent_reads_no_hidden_marks_and_types_none_except_emoji_style() {
    for mark in HIDDEN {
        let row = ControlState {
            label: format!("Sa{mark}ve"),
            ..button()
        };
        assert_eq!(serde_json::to_value(row).unwrap()["label"], "Save");
        let (mut a, _, v) = inspect_fixture(vec![field(true)], View::Fields);
        let typed = a.propose(v.id, 1, Action::EnterText(format!("Sa{mark}ve")));
        assert_eq!(typed.is_ok(), mark == '\u{fe0f}', "{mark:?}");
    }
}

#[test]
fn a_refused_window_list_does_not_pin_the_process() {
    let p = Arc::new(Fixture::default());
    let mut a = Adapter::with_provider(Scope::Process(73), p.clone());
    let old = Window {
        created: 71,
        ..fixture_window(73)
    };
    for second in [fixture_window(73), fixture_window(74)] {
        *p.raw.lock().unwrap() = Some(vec![old.clone(), second]);
        assert_eq!(a.windows().err(), Some(Failure::Stale));
        assert_eq!(a.process_start, None);
        assert!(a.list.is_none());
    }
    assert!(a.windows().is_ok());
    // An accepted list still pins, and a later refusal keeps that pin.
    assert_eq!(a.process_start, Some(72));
    *p.raw.lock().unwrap() = Some(vec![old]);
    assert_eq!(a.windows().err(), Some(Failure::Stale));
    assert_eq!(a.process_start, Some(72));
    assert!(a.windows().is_ok());
}

#[test]
fn burnos_itself_is_never_a_target() {
    let own = std::process::id();
    for pid in [0, own] {
        let p = Arc::new(Fixture::default());
        *p.raw.lock().unwrap() = Some(vec![]);
        let mut a = Adapter::with_provider(Scope::Process(pid), p.clone());
        assert_eq!(a.windows().err(), Some(Failure::Protected));
        assert!(p.raw.lock().unwrap().is_some(), "asked Windows anyway");

        *p.raw.lock().unwrap() = Some(vec![fixture_window(73), fixture_window(pid)]);
        let mut a = Adapter::with_provider(Scope::Desktop, p);
        assert_eq!(a.windows().err(), Some(Failure::Stale));
    }
}

#[test]
fn truncated_means_another_window_exists() {
    let row = |i: usize| Window {
        handle: i + 1,
        ..fixture_window(73)
    };
    let private = Window {
        title: "password=fictional".into(),
        ..fixture_window(73)
    };
    let list = |extra: Vec<Option<Window>>, partial: bool| {
        let mut read = 0;
        let mut found = Inventory {
            truncated: partial,
            ..Inventory::default()
        };
        let rows = (0..MAX_WINDOWS).map(|i| Some(row(i))).chain(extra);
        found
            .fill(Scope::Process(73), rows.map(Ok).inspect(|_| read += 1))
            .unwrap();
        assert_eq!(found.windows.len(), MAX_WINDOWS);
        (found.truncated, found.withheld, read)
    };
    let full = MAX_WINDOWS;
    assert_eq!(list(vec![], false), (false, 0, full));
    // Hidden, out of scope and private windows are not "more to list".
    let others = vec![None, Some(fixture_window(74)), Some(private)];
    assert_eq!(list(others, false), (false, 1, full + 3));
    // One more real window settles it, so nothing after it is read.
    let more = vec![None, Some(row(90)), Some(row(91))];
    assert_eq!(list(more, false), (true, 0, full + 2));
    // Windows had more handles than the scan may look at.
    assert_eq!(list(vec![Some(row(90))], true), (true, 0, full));
}

#[test]
fn a_stop_during_the_window_scan_returns_no_partial_list() {
    let mut found = Inventory::default();
    let rows = [
        Ok(Some(fixture_window(73))),
        Err(Failure::Cancelled),
        Ok(Some(fixture_window(73))),
    ];
    let result = found.fill(Scope::Desktop, rows.into_iter());
    assert_eq!(result, Err(Failure::Cancelled));
    assert_eq!(found.windows.len(), 1); // The caller drops it with the error.
}

#[test]
fn a_caption_too_long_to_inspect_is_withheld_and_counted() {
    let mut rows = Inventory::default();
    for title in ["x".repeat(CAPTION), "x".repeat(CAPTION + 1), String::new()] {
        rows.push(
            Scope::Desktop,
            Window {
                title,
                ..fixture_window(73)
            },
        );
    }
    assert_eq!((rows.windows.len(), rows.withheld), (1, 2));
}

#[test]
fn a_page_cannot_stall_an_inspection_with_hidden_marks() {
    let row = |label: String| ControlState { label, ..button() };
    let mut rows = vec![row("Bei\u{ad}trag ".repeat(MAX_MARKS)); 8];
    assert_eq!(
        inspect_fixture(rows.clone(), View::Buttons).2.controls,
        rows
    );
    rows.push(row("Apply".into()));
    let p = Arc::new(Fixture::default());
    *p.controls.lock().unwrap() = rows;
    let mut a = Adapter::with_provider(Scope::Desktop, p);
    let list = a.windows().unwrap();
    let view = a.inspect(list.id, 1, View::Buttons);
    assert_eq!(view.err(), Some(Failure::Limit));
    assert!(a.current.is_none());
}

#[test]
fn an_observation_at_its_age_limit_cannot_start_a_review() {
    let tick = Duration::from_nanos(1);
    assert_eq!(left(FRESH - tick), Some(tick));
    assert_eq!(left(FRESH), None);
    assert_eq!(left(FRESH + tick), None);
}
