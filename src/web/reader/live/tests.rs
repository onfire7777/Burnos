use super::*;

fn op(p: &Page, name: &str, value: Option<&str>) -> Operation {
    let binding = p
        .controls
        .iter()
        .find(|c| c.label == name)
        .and_then(|c| c.live.clone())
        .unwrap_or_else(|| panic!("missing {name} in {:?}", p.controls));
    Operation::Control {
        binding,
        text: value.map(String::from),
    }
}

#[test]
fn only_short_ordinary_text() {
    for s in [
        "",
        "hello\nthere",
        "a@example.org",
        "012-345",
        "my api key is X",
    ] {
        assert!(!valid_text(s), "{s}");
    }
    assert!(valid_text("Find a blue sky"));
    for name in [
        "creditCard",
        "payment_id",
        "account-number",
        "APIKey",
        "oneTimeCode",
    ] {
        assert!(!snapshot::public_field(name), "{name}");
    }
}

// Explicit opt-in to the pinned runtime. No live network, profile, remote
// page, user speech, or provider access. The production URL parser cannot
// accept this fixture.
#[test]
#[ignore = "needs BURNOS_TEST_BROWSER pointing to the Obscura runtime folder"]
fn real_browser_rechecks_and_observes() -> Result<()> {
    let root = PathBuf::from(env::var_os("BURNOS_TEST_BROWSER").ok_or("stage the runtime")?);
    let executable = runtime::verify(&root, if cfg!(windows) { "windows" } else { "mac" })?;
    let html = r#"<title>Book list</title>
        <input type=text aria-label=Search>
        <input type=checkbox aria-label=Saved>
        <input type=password aria-label=Password value=notshown>
        <input type=text aria-label=Readonly readonly>
        <input type=text aria-label=Code autocomplete=one-time-code>
        <input type=text aria-label=Disabled disabled>
        <input type=text aria-label=Detail autocomplete=cc-number>
        <button id=target aria-label=Next>Next</button>
        <button aria-label=Change onclick="document.getElementById('target').setAttribute('aria-label','Changed')">Change</button>
        <p>Welcome</p>"#;
    let url = format!("data:text/html,{}", crate::web::encode(html));
    assert!(PageUrl::spoken(&url).is_err());
    let closed = Arc::new(AtomicBool::new(false));
    let mut b = Browser::launch(PageUrl::spoken("example.org")?, closed, executable)?;
    let scratch = b._dir.0.clone();
    b.fixture = Some(url.clone());
    b.call("browser_navigate", json!({"url":url,"waitUntil":"load"}))?;
    let p = b.perform(Operation::Refresh)?;
    assert!(!format!("{p:?}").contains("notshown"));
    for name in ["Password", "Readonly", "Disabled", "Code", "Detail"] {
        assert!(
            p.controls
                .iter()
                .all(|c| c.label != name || c.live.is_none()),
            "{name}"
        );
    }
    let fill = op(&p, "Search", Some("blue sky"));
    let p = b.perform(fill.clone())?;
    assert_eq!(p.effect, Some(Effect::Entered));
    assert!(!format!("{p:?}").contains("blue sky"));
    let p = b.perform(op(&p, "Saved", None))?;
    assert_eq!(p.effect, Some(Effect::Checked));
    let p = b.perform(op(&p, "Saved", None))?;
    assert_eq!(p.effect, Some(Effect::Unchecked));
    assert!(b.perform(fill).is_err());
    let p = b.perform(Operation::Refresh)?;
    let original = op(&p, "Next", None);
    let Operation::Control { binding, .. } = op(&p, "Change", None) else {
        unreachable!()
    };
    // Simulate an independent DOM mutation during the voice review.
    b.call("browser_click", json!({"ref":binding.key}))?;
    assert!(b.perform(original).is_err());
    let p = b.perform(Operation::Refresh)?;
    let p = b.perform(op(&p, "Changed", None))?;
    assert_eq!(p.effect, Some(Effect::Unknown));
    drop(b);
    assert!(!scratch.exists());
    Ok(())
}
