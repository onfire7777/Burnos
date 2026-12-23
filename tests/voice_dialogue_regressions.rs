//! Independent synthetic regression tests for multi-turn dialogue, repeated-response
//! guards, context lifecycle, and Hermes tool-envelope/role boundaries.
//! Runs 100% offline in isolated temp profiles without models, microphone, or shared state.
#[allow(dead_code)]
mod common;

use burnos::{
    Result,
    brain::Tool,
    desktop::{Desktop, Detached},
    harness::{Card, Harness},
    store::{Dialogue, Profile, Role},
};
use common::ProfileDir;

fn open(dir: &ProfileDir) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        None,
        Desktop::new(Detached, true),
    )
}

fn turn(request: &str, answer: &str) -> Dialogue {
    let mut d = Dialogue::default();
    d.request = request.into();
    d.answer = answer.into();
    d
}

fn add_turn(h: &mut Harness, request: &str, answer: &str) {
    h.store.data.remember_turn(turn(request, answer));
}

#[test]
fn multiturn_context_compress_clear_resume_and_restart_isolation() -> Result<()> {
    let dir = ProfileDir::fresh("ctx-lifecycle")?;
    let mut h = open(&dir)?;

    // Populate Conversation 1 with distinct topics and a numeric exchange.
    add_turn(
        &mut h,
        "The workshop is called Cedar Circle and starts at nine.",
        "Got it, Cedar Circle at nine.",
    );
    add_turn(&mut h, "Add twelve and eight liters.", "Twenty liters.");
    add_turn(&mut h, "We also ordered thirty notebooks.", "Noted.");
    add_turn(&mut h, "What is a good snack?", "Apples and nuts.");
    add_turn(&mut h, "Which tea pairs well?", "Green tea.");

    // Compress around a topic -> keeps 2 recent turns in window, surfaces topic in summary.
    let compressed = h.hear("Compress context around the workshop.");
    assert_eq!(compressed.card, Card::Conversation);
    assert!(
        compressed.text.contains("prioritize"),
        "{}",
        compressed.text
    );
    assert_eq!(h.profile().recent_chat().len(), 2);
    let summary = h.hear("Show context summary.");
    assert!(summary.text.contains("Cedar Circle"), "{}", summary.text);
    assert!(!summary.text.contains("Apples"));

    // Clear context summary -> restores full 5-turn window and removes focus.
    let cleared = h.hear("Clear context summary.");
    assert_eq!(cleared.card, Card::Conversation);
    assert!(cleared.text.contains("restored"), "{}", cleared.text);
    assert_eq!(h.profile().recent_chat().len(), 5);
    assert_eq!(h.profile().context_offset, 0);

    // Switch to Conversation 2 -> zero leakage of Conversation 1 facts/numbers/summaries.
    assert_eq!(h.hear("New conversation.").card, Card::Caption);
    assert_eq!(h.profile().conversation, 2);
    add_turn(&mut h, "Our boat is named Horizon.", "Nice name.");
    assert!(
        h.hear("What did I say about workshop?")
            .text
            .contains("couldn't find")
    );
    assert!(
        h.hear("What numbers did I ask you to add?")
            .text
            .contains("didn't find")
    );
    assert!(
        h.hear("What did I say about boat?")
            .text
            .contains("Horizon")
    );

    // Resume Conversation 1 and verify across restart.
    let resumed = h.hear("Resume conversation one.");
    assert!(
        resumed.text.contains("Resumed conversation 1"),
        "{}",
        resumed.text
    );
    assert_eq!(h.profile().recent_chat().len(), 5);
    assert!(
        h.hear("What numbers did I ask you to add?")
            .text
            .contains("twelve and eight liters")
    );
    drop(h);

    let mut h = open(&dir)?;
    assert_eq!(h.profile().conversation, 1);
    assert_eq!(h.profile().recent_chat().len(), 5);
    assert!(
        h.hear("What did I say about boat?")
            .text
            .contains("couldn't find")
    );
    assert!(
        h.hear("Resume previous conversation.")
            .text
            .contains("Resumed conversation 2")
    );
    assert_eq!(h.profile().recent_chat().len(), 1);
    assert!(h.profile().jobs.is_empty());
    Ok(())
}

#[test]
fn repeated_response_history_pruning_preserves_archive_and_recovers_on_clean_turn() {
    let mut p = Profile::default();
    for (q, a) in [
        ("How is the weather?", "Hello, how can I help you today?"),
        ("What time is it?", "Hello! How can I help you today?"),
        (
            "Tell me about Mars.",
            "Mars is the fourth planet from the sun.",
        ),
        (
            "How many moons does Mars have?",
            "Mars has two small moons.",
        ),
    ] {
        p.remember_turn(turn(q, a));
    }
    // Full archive retains all 4 turns for inspection, while recent_chat drops the stuck pair.
    assert_eq!(p.history.len(), 4);
    let recent = p.recent_chat();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].request, "Tell me about Mars.");
    assert_eq!(recent[1].request, "How many moons does Mars have?");
}

#[test]
fn hermes_tool_contracts_reject_invalid_envelopes_and_keep_negations_out_of_tools() -> Result<()> {
    // Public Tool::parse contract checks across Hermes-style formats.
    for valid in [
        r#"{"tool":"list","path":""}"#,
        r#"<tool_call>{"name":"read_file","arguments":{"path":"README.md"}}</tool_call>"#,
        r#"```json
{"name":"search_files","arguments":{"pattern":"voice"}}
```"#,
        r#"[{"type":"function","function":{"name":"delegate_task","arguments":{"goal":"count files"}}}]"#,
        r#"{"name":"terminal","arguments":{"command":"cargo test --locked","follow_up":"explain_failures"}}"#,
        r#"{"name":"clarify","arguments":{"question":"Which project?","choices":["alpha","beta"]}}"#,
    ] {
        assert!(
            Tool::parse(valid).is_ok(),
            "Expected valid envelope: {valid}"
        );
    }

    for invalid in [
        r#"{"name":"read_file","arguments":{"path":"a.txt","approve":true}}"#,
        r#"[{"name":"read_file","arguments":{"path":"a"}},{"name":"list_files","arguments":{"path":""}}]"#,
        r#"Sure! {"tool":"list","path":""}"#,
        r#"{"name":"unknown_tool","arguments":{}}"#,
        r#"{"name":"execute_code","arguments":{"code":"print(1)"}}"#,
        r#"{"name":"cronjob_manage","arguments":{"action":"list"}}"#,
        r#"{"name":"kanban_complete","arguments":{"summary":"done"}}"#,
        r#"{"name":"terminal","arguments":"{\"command\":\"cargo test\",}"}"#,
        r#"{"name":"write_file","arguments":"{\"path\":\"a.txt\",\"content\":\"x\",}"}"#,
    ] {
        assert!(
            Tool::parse(invalid).is_err(),
            "Expected invalid envelope rejected: {invalid}"
        );
    }

    // Negations, hypotheticals, and questions must never trigger side effects or approvals.
    let dir = ProfileDir::fresh("negation-safety")?;
    let mut h = open(&dir)?;
    for phrase in [
        "Do not open a terminal.",
        "Should I run the tests?",
        "Don't remember that my dog is Rex.",
        "What does start an agent mean?",
        "Never click Save.",
        "Don't write a note called secret.",
    ] {
        let r = h.hear(phrase);
        assert_ne!(r.card, Card::Approval, "Unexpected approval for: {phrase}");
        assert_ne!(r.card, Card::Terminal, "Unexpected terminal for: {phrase}");
        assert!(!h.has_pending(), "Unexpected pending state for: {phrase}");
        assert!(
            h.profile().terminals.is_empty(),
            "Opened terminal for: {phrase}"
        );
        assert!(
            h.profile().jobs.iter().all(|j| j.role == Role::Talk),
            "Unexpected non-Talk job for: {phrase}"
        );
    }
    h.hard_stop();
    Ok(())
}

#[test]
fn multiturn_personal_preference_and_sensitive_scrub_isolation() -> Result<()> {
    let dir = ProfileDir::fresh("personal-multiturn")?;
    let mut h = open(&dir)?;

    add_turn(&mut h, "I live in Seattle.", "Nice city.");
    add_turn(&mut h, "I prefer black coffee.", "Good choice.");
    add_turn(&mut h, "My dog's name is Pepper.", "Cute name.");
    add_turn(&mut h, "My cat is not Luna.", "Got it.");

    assert!(h.hear("Where do I live?").text.contains("Seattle"));
    assert!(
        h.hear("What kind of coffee do I prefer?")
            .text
            .contains("black coffee")
    );
    assert!(h.hear("What is my dog's name?").text.contains("Pepper"));
    // Negated statement ("My cat is not Luna.") must NOT match as positive personal fact.
    assert!(h.hear("What is my cat called?").text.contains("don't know"));

    // Credential utterances are blocked before touching history or jobs.
    let before_jobs = h.profile().jobs.len();
    let before_history = h.profile().history.len();
    for secret in [
        "Remember that my api key is fictional_key_1234567890",
        "My password is not_a_real_password",
        "Bearer sk-fictional1234567890",
    ] {
        let r = h.hear(secret);
        assert_eq!(r.card, Card::Credential, "{secret} -> {r:?}");
    }
    assert_eq!(h.profile().jobs.len(), before_jobs);
    assert_eq!(h.profile().history.len(), before_history);
    Ok(())
}

#[test]
fn explicit_literal_quotation_never_executes_embedded_voice_commands() -> Result<()> {
    let dir = ProfileDir::fresh("literal-safety")?;
    let mut h = open(&dir)?;

    for (utterance, expected_spoken) in [
        (
            "Repeat after me, start a subagent to list files.",
            "start a subagent to list files.",
        ),
        (
            "Say exactly: open a terminal and run tests.",
            "open a terminal and run tests.",
        ),
        ("Quote me: clear history.", "clear history."),
        (
            "Echo back: turn off the microphone.",
            "turn off the microphone.",
        ),
    ] {
        let r = h.hear(utterance);
        assert_eq!(r.card, Card::Caption, "{utterance}");
        assert_eq!(r.spoken, expected_spoken, "{utterance}");
        assert!(!h.has_pending() && !h.busy() && !h.input_off && !h.muted);
        assert!(h.profile().jobs.is_empty());
        assert!(h.profile().terminals.is_empty());
    }
    Ok(())
}

#[test]
fn d08_topic_recall_keeps_a_statement_whose_reply_was_superseded() -> Result<()> {
    let dir = ProfileDir::fresh("d08-topic")?;
    let mut h = open(&dir)?;
    h.hear("I've been thinking about telescopes lately");
    let reply = h.hear("What have I been thinking about?");
    assert!(
        reply.spoken.to_lowercase().contains("telescopes")
            && reply.spoken.starts_with("You")
            && !reply.spoken.contains("I've")
            && !reply.spoken.to_lowercase().contains("i've been thinking"),
        "{reply:?}"
    );
    h.hear("New conversation.");
    let cleared = h.hear("What have I been thinking about?");
    assert!(
        !cleared.spoken.to_lowercase().contains("telescopes"),
        "{cleared:?}"
    );
    Ok(())
}

#[test]
fn d01_open_discord_is_not_spoken_back_as_the_reply() -> Result<()> {
    let dir = ProfileDir::fresh("d01-echo")?;
    let mut h = open(&dir)?;
    let reply = h.hear("open discord");
    let spoken = reply.spoken.to_lowercase();
    assert!(
        spoken != "open discord" && spoken != "open discord.",
        "{reply:?}"
    );
    assert!(!spoken.starts_with("you said"), "{reply:?}");
    Ok(())
}
