//! No live microphone, personal memory, shell actions or provider network.
//! Exercise the same recognizer, endpointer, harness and service as the orb.
mod common;
use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, Reply},
};
use common::{ProfileDir, approval};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

impl ProfileDir {
    fn open(&self, model: PathBuf) -> Result<Harness> {
        let mut h = Harness::open(&self.0, model, None, Desktop::new(Detached, true))?;
        h.attach_memory(std::env::var("BURNOS_TEST_MEMORY")?.into());
        Ok(h)
    }
}

fn hear(h: &mut Harness, line: &str) -> Reply {
    let before = Instant::now();
    let mut r = h.hear(line);
    while h.busy() {
        if let Some(y) = h.poll() {
            r = y;
        }
        assert!(
            before.elapsed() < Duration::from_secs(60),
            "{line} timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    eprintln!("{} → {} ({:.1?})", line, r.text, before.elapsed());
    r
}

#[test]
#[ignore = "requires a packaged test service at BURNOS_TEST_MEMORY"]
fn memory_permissions_sources_approval_and_restart() -> Result<()> {
    let dir = ProfileDir::fresh("integration")?;
    let open = || dir.open(dir.0.join("no-model"));
    let mut h = open()?;
    // A superseded async reply is not read aloud during the next turn.
    assert!(h.hear("Memory status").spoken.is_empty());
    h.hard_stop();
    while h.busy() {
        assert!(h.poll().is_none());
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        hear(&mut h, "Memory status")
            .text
            .contains(burnos::memory::VERSION)
    );
    assert!(
        hear(&mut h, "Remember that my notebook is cobalt.")
            .spoken
            .contains("Remembered")
    );
    assert!(
        hear(&mut h, "What color is my notebook?")
            .text
            .contains("cobalt")
    );
    let citation = hear(&mut h, "Show sources").text;
    assert!(citation.contains("You, ") && citation.contains("Source "));
    assert!(
        hear(&mut h, "Remember that my name is René")
            .text
            .contains("Remembered")
    );
    assert!(hear(&mut h, "What is my name?").text.contains("René"));
    assert!(
        hear(&mut h, "Remember that I prefer stories about sailing")
            .text
            .contains("preference")
    );
    assert!(hear(&mut h, "Show my preferences").text.contains("sailing"));
    assert!(
        hear(&mut h, "Only remember what I ask")
            .text
            .contains("only")
    );
    assert_eq!(
        hear(&mut h, "Remember that my password is a test").card,
        Card::Credential
    );
    assert!(h.profile().facts.is_empty());
    assert!(h.profile().jobs.is_empty());
    hear(&mut h, "Pause memory");
    assert!(!hear(&mut h, "What is my name?").text.contains("René"));
    assert!(hear(&mut h, "Recall notebook").text.contains("paused"));
    assert!(
        hear(&mut h, "Remember that my notebook is yellow")
            .text
            .contains("paused")
    );
    drop(h);
    let mut h = open()?;
    assert!(!h.profile().memory_on && !h.profile().record_turns);
    assert!(hear(&mut h, "Resume memory").text.contains("explicit"));
    assert!(
        hear(&mut h, "What color is my notebook?")
            .text
            .contains("cobalt")
    );
    assert_eq!(hear(&mut h, "Show sources").text, citation);
    let cancelled = approval(&hear(&mut h, "Forget about notebook"));
    hear(&mut h, "Cancel");
    assert_eq!(hear(&mut h, &cancelled).card, Card::Error);
    assert!(hear(&mut h, "Recall notebook").text.contains("cobalt"));
    let words = approval(&hear(&mut h, "Forget about notebook"));
    assert!(hear(&mut h, &words).text.contains("Removed 1"));
    // An unrelated, newer preference must not mask another topic.
    hear(&mut h, "Remember that I prefer mountain bikes.");
    hear(&mut h, "Remember that I prefer Earl Grey tea.");
    let answer = hear(&mut h, "What kind of bike do I like?");
    assert!(
        answer.text.contains("mountain bikes") && !answer.text.contains("tea"),
        "{answer:?}"
    );
    let proof = hear(&mut h, "Show sources");
    assert!(proof.text.contains("Source ") && !proof.text.contains('\n'));
    assert!(
        hear(&mut h, "Which tea do I prefer?")
            .text
            .contains("Earl Grey")
    );
    assert!(
        hear(&mut h, "What brand of shoes do I prefer?")
            .text
            .contains("don't know")
    );
    for topic in ["mountain bikes", "Earl Grey"] {
        let confirm = approval(&hear(&mut h, &format!("Forget {topic}")));
        assert!(hear(&mut h, &confirm).text.contains("Removed"));
    }
    let words = approval(&hear(&mut h, "Forget sailing"));
    assert!(hear(&mut h, &words).text.contains("Removed"));
    drop(h);
    let mut h = open()?;
    assert!(!hear(&mut h, "Recall notebook").text.contains("cobalt"));
    let preferences = hear(&mut h, "Show my preferences");
    assert_eq!(preferences.card, Card::Memory);
    assert!(preferences.text.contains("couldn't find"));
    assert!(hear(&mut h, "What is my name").text.contains("René"));
    let other = ProfileDir::fresh("isolated")?;
    let mut other_h = other.open(other.0.join("no-model"))?;
    assert!(!hear(&mut other_h, "What is my name").text.contains("René"));
    Ok(())
}

fn voice_loop() -> Result<impl FnMut(&mut Harness, &str) -> Result<Reply>> {
    common::spoken(hear)
}

#[test]
#[ignore = "requires BURNOS_MODELS, BURNOS_QWEN and BURNOS_TEST_MEMORY"]
fn voice_to_memory_to_voice_with_real_models() -> Result<()> {
    let model = PathBuf::from(std::env::var("BURNOS_QWEN")?);
    let dir = ProfileDir::fresh("voice-memory")?;
    let mut h = dir.open(model.clone())?;
    let mut round = voice_loop()?;
    assert!(round(&mut h, "Memory status.")?.text.contains("Mnemosyne"));
    assert!(
        round(&mut h, "Remember that my notebook is blue.")?
            .text
            .contains("Remembered")
    );
    assert!(
        round(&mut h, "What color is my notebook?")?
            .spoken
            .to_lowercase()
            .contains("blue")
    );
    let initial = round(&mut h, "My cat is named Pepper.")?;
    assert_eq!(initial.card, Card::Caption);
    assert_ne!(initial.spoken, "My cat is named Pepper.");
    assert!(
        round(&mut h, "What is my cat called?")?
            .spoken
            .to_lowercase()
            .contains("pepper")
    );
    let source = round(&mut h, "Show sources.")?.text;
    assert!(source.contains("Source "));
    drop(h);
    let mut h = dir.open(model)?;
    assert!(round(&mut h, "New conversation.")?.text.contains("Fresh"));
    let answer = round(&mut h, "What is my cat called?")?;
    assert!(answer.spoken.to_lowercase().contains("pepper"));
    assert_eq!(round(&mut h, "Show sources.")?.text, source);
    let switch = round(&mut h, "Resume conversation one.")?;
    assert!(
        switch.text.contains("Resumed conversation 1."),
        "{switch:?}"
    );
    let quote = round(&mut h, "What was my last question?")?;
    assert!(quote.text.to_lowercase().contains("pepper"), "{quote:?}");
    assert!(
        round(&mut h, "Show context.")?
            .text
            .contains("Conversation 1")
    );
    round(&mut h, "What is my cat called?")?;
    let change = round(&mut h, "Correct that to my cat is named Mango.")?;
    let words = approval(&change);
    assert!(change.text.to_lowercase().contains("mango"), "{change:?}");
    let spoken_confirmation = format!("Confirm {}.", words.strip_prefix("confirm ").unwrap());
    assert!(
        round(&mut h, &spoken_confirmation)?
            .text
            .contains("Updated")
    );
    assert!(
        h.profile()
            .recent_chat()
            .iter()
            .all(|d| !d.request.to_lowercase().contains("pepper"))
    );
    let updated = round(&mut h, "What is my cat called?")?;
    assert!(updated.text.to_lowercase().contains("mango"), "{updated:?}");
    let proof = round(&mut h, "Show sources.")?;
    assert_ne!(proof.text, source);
    assert!(proof.text.contains("Source "));
    assert!(
        hear(&mut h, "What was my last question?")
            .text
            .contains("later corrected")
    );
    let prompt = round(&mut h, "Forget about Pepper.")?;
    let words = approval(&prompt);
    assert!(hear(&mut h, &words).text.contains("Removed"));
    assert!(
        !round(&mut h, "What is my cat called?")?
            .text
            .to_lowercase()
            .contains("pepper")
    );
    assert_eq!(hear(&mut h, "Resume conversation one.").card, Card::Error);
    assert!(
        hear(&mut h, "What is my cat called?")
            .text
            .to_lowercase()
            .contains("mango")
    );
    let erase = approval(&hear(&mut h, "Forget about Mango."));
    assert!(hear(&mut h, &erase).text.contains("Removed"));
    assert!(
        !hear(&mut h, "What is my cat called?")
            .text
            .to_lowercase()
            .contains("mango")
    );
    assert!(
        h.profile()
            .history
            .iter()
            .all(|d| !d.request.to_lowercase().contains("pepper"))
    );
    assert!(
        h.profile()
            .jobs
            .iter()
            .all(|j| !j.goal.to_lowercase().contains("pepper"))
    );
    Ok(())
}

#[test]
#[ignore = "requires a packaged test service at BURNOS_TEST_MEMORY"]
fn reviewed_corrections_survive_restart_and_leave_other_sources_alone() -> Result<()> {
    let dir = ProfileDir::fresh("correction")?;
    let open = || dir.open(dir.0.join("no-model"));
    let mut h = open()?;
    hear(&mut h, "Please remember that my bicycle is purple.");
    let pending = hear(&mut h, "Correct that to my bicycle is green.");
    assert!(pending.text.contains("purple") && pending.text.contains("green"));
    let declined = approval(&pending);
    hear(&mut h, "Cancel");
    assert_eq!(hear(&mut h, &declined).card, Card::Error);
    assert!(
        hear(&mut h, "What color is my bicycle?")
            .text
            .contains("purple")
    );
    let old_citation = hear(&mut h, "Show sources").text;
    let words = approval(&hear(&mut h, "Correct that to my bicycle is teal."));
    assert!(hear(&mut h, &words).text.contains("Updated"));
    assert_eq!(hear(&mut h, &words).card, Card::Error);
    assert!(
        hear(&mut h, "What color is my bicycle?")
            .text
            .contains("teal")
    );
    let citation = hear(&mut h, "Show sources").text;
    assert_ne!(citation, old_citation);
    hear(&mut h, "Keep in mind that I prefer black tea.");
    hear(&mut h, "Can you remember that I prefer short responses?");
    let two = hear(&mut h, "Show my preferences").text;
    assert!(
        two.starts_with("1. I prefer short") && two.contains("2. I prefer black tea"),
        "{two}"
    );
    assert_eq!(
        hear(&mut h, "Correct that to I prefer red ink").card,
        Card::Error
    );
    hear(&mut h, "Show my preferences");
    assert_eq!(
        hear(&mut h, "Correct memory zero to I prefer black tea").card,
        Card::Error
    );
    hear(&mut h, "Show my preferences");
    hear(&mut h, "What is your name?");
    assert_eq!(
        hear(&mut h, "Correct memory one to I prefer red ink").card,
        Card::Error
    );
    hear(&mut h, "Show my preferences");
    let words = approval(&hear(
        &mut h,
        "Correct preference one to I prefer detailed answers.",
    ));
    assert!(hear(&mut h, &words).text.contains("Updated"));
    drop(h);
    let mut h = open()?;
    let prefs = hear(&mut h, "Show my preferences").text;
    assert!(
        prefs.contains("black tea")
            && prefs.contains("detailed answers")
            && !prefs.contains("short"),
        "{prefs}"
    );
    let recent = hear(&mut h, "Show memories").text;
    assert!(
        !recent.contains("purple") && !recent.contains("short"),
        "{recent}"
    );
    assert!(
        hear(&mut h, "What color is my bicycle?")
            .text
            .contains("teal")
    );
    assert_eq!(hear(&mut h, "Show sources").text, citation);
    let review = hear(&mut h, "Forget about bicycle");
    assert!(review.text.contains("2 matching"));
    let words = approval(&review);
    assert!(hear(&mut h, &words).text.contains("Removed 2"));
    drop(h);
    let mut h = open()?;
    let answer = hear(&mut h, "What color is my bicycle?").text;
    assert!(!answer.contains("teal") && !answer.contains("purple"));
    assert!(
        hear(&mut h, "Show my preferences")
            .text
            .contains("detailed answers")
    );
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_TEST_MEMORY and BURNOS_QWEN"]
fn unavailable_service_recovers_once_without_reviving_erased_evidence() -> Result<()> {
    let dir = ProfileDir::fresh("retry")?;
    let model = PathBuf::from(std::env::var("BURNOS_QWEN")?);
    let mut h = Harness::open(&dir.0, model.clone(), None, Desktop::new(Detached, true))?;
    h.attach_memory(dir.0.join("unavailable"));
    assert_eq!(
        hear(&mut h, "My telescope is named Comet.").card,
        Card::Caption
    );
    hear(&mut h, "New conversation");
    drop(h);
    let profile = dir.0.join("profile.json");
    let pending = std::fs::read(&profile)?;
    let snapshot: serde_json::Value = serde_json::from_slice(&pending)?;
    assert!(snapshot["history"][0]["pending"]["said"].is_u64());
    let open = || dir.open(model.clone());
    let mut h = open()?;
    assert!(
        hear(&mut h, "What is my telescope named?")
            .text
            .contains("Comet")
    );
    let original = hear(&mut h, "Show sources").text;
    assert!(original.contains("Source "));
    drop(h);
    let delivered: serde_json::Value = serde_json::from_slice(&std::fs::read(&profile)?)?;
    assert!(delivered["history"][0].get("pending").is_none());

    // Service already wrote the evidence but the host died before clearing
    // its marker. A second attempt must not produce a second pair of records.
    std::fs::write(&profile, &pending)?;
    let mut h = open()?;
    assert_eq!(
        hear(&mut h, "Recall telescope").text,
        "1. My telescope is named Comet."
    );
    assert_eq!(hear(&mut h, "Show sources").text, original);
    let review = hear(&mut h, "Forget about telescope");
    // The corrected spoken acknowledgment can repeat the topic with the
    // right pronoun. Mnemosyne stores that as separate assistant evidence.
    // Recall above must cite only the user. Erasure must include each side
    // exactly once, even after replaying the lost receipt.
    let answer = snapshot["history"][0]["answer"].as_str().unwrap();
    assert_ne!(answer, "My telescope is named Comet.");
    let expected = 1 + usize::from(answer.to_lowercase().contains("telescope"));
    assert!(
        review.text.contains(&format!("{expected} matching record")),
        "{review:?}"
    );
    assert_eq!(
        review.text.matches("My telescope is named Comet.").count(),
        1
    );
    if expected == 2 {
        assert_eq!(review.text.matches(answer).count(), 1);
    }
    assert!(
        hear(&mut h, &approval(&review))
            .text
            .contains(&format!("Removed {expected}"))
    );
    assert!(h.profile().history.is_empty());
    drop(h);

    // Force an obsolete host receipt against the *same* service tombstone.
    std::fs::write(&profile, &pending)?;
    let mut h = open()?;
    assert!(!hear(&mut h, "Recall telescope").text.contains("Comet"));
    let local = hear(&mut h, "Forget about telescope");
    assert!(local.text.contains("local history only"), "{local:?}");
    let approve = approval(&local);
    hear(&mut h, "Cancel");
    assert_eq!(hear(&mut h, &approve).card, Card::Error);
    assert_eq!(h.profile().history.len(), 1);
    let approve = approval(&hear(&mut h, "Forget about telescope"));
    assert!(
        hear(&mut h, &approve)
            .text
            .contains("Removed matching local")
    );
    assert!(h.profile().history.is_empty());
    drop(h);
    let mut h = open()?;
    assert!(
        hear(&mut h, "Forget about telescope")
            .text
            .contains("No matching")
    );
    assert!(
        !hear(&mut h, "What is my telescope named?")
            .text
            .contains("Comet")
    );
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS and BURNOS_TEST_MEMORY"]
fn teach_and_apply_a_saved_skill_by_voice() -> Result<()> {
    let dir = ProfileDir::fresh("voice-skills")?;
    let open = || dir.open(dir.0.join("no-model"));
    let mut h = open()?;
    let mut say = voice_loop()?;
    std::fs::write(h.workspace.join("inventory.txt"), b"sample")?;
    let teach = say(&mut h, "Teach a skill called inventory to count files.")?;
    let confirm = |r: &Reply| format!("Confirm {}.", approval(r).strip_prefix("confirm ").unwrap());
    assert!(
        teach.text.to_lowercase().contains("count files"),
        "{teach:?}"
    );
    assert!(
        say(&mut h, &confirm(&teach))?
            .text
            .contains("Saved Mnemosyne skill")
    );
    assert!(h.profile().history.is_empty());
    assert!(h.profile().jobs.is_empty());
    drop(h);
    let mut h = open()?;
    assert!(
        say(&mut h, "Show saved skills.")?
            .text
            .contains("inventory")
    );
    let read = say(&mut h, "Read saved skill one.")?;
    assert_eq!(read.card, Card::Skill);
    assert!(read.text.contains("count files"), "{read:?}");
    let op = say(&mut h, "Use saved skill one.")?;
    assert!(h.profile().jobs.is_empty());
    assert!(op.text.to_lowercase().contains("count files"));
    let result = say(&mut h, &confirm(&op))?;
    assert!(result.text.contains("1 visible file"), "{result:?}");
    assert!(hear(&mut h, "Review task one").text.contains("revision 1"));
    let rate = say(&mut h, "That skill worked.")?;
    let rated = say(&mut h, &confirm(&rate))?;
    assert!(rated.text.contains("Recorded your feedback"), "{rated:?}");
    assert_eq!(hear(&mut h, "That skill worked").card, Card::Error);
    let change = say(&mut h, "Update saved skill one to list files.")?;
    assert!(say(&mut h, &confirm(&change))?.text.contains("revision 2"));
    let op = say(&mut h, "Use saved skill inventory.")?;
    assert!(say(&mut h, &confirm(&op))?.text.contains("inventory.txt"));
    let remove = say(&mut h, "Forget saved skill one.")?;
    assert!(
        say(&mut h, &confirm(&remove))?
            .text
            .contains("Removed all revisions")
    );
    assert!(
        hear(&mut h, "Find skills for inventory")
            .text
            .contains("No matching")
    );
    assert!(h.profile().history.is_empty());
    assert_eq!(h.profile().jobs.len(), 2);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_TEST_MEMORY"]
fn last_words_and_topic_recall_use_user_evidence_and_survive_restart() -> Result<()> {
    let dir = ProfileDir::fresh("past-voice")?;
    let open = || dir.open(dir.0.join("no-model"));
    let mut h = open()?;
    for text in [
        "My name is Casey.",
        "I prefer short summaries.",
        "My telescope is called Comet.",
        "My notebook is blue.",
    ] {
        assert_eq!(
            hear(&mut h, &format!("Remember that {text}")).card,
            Card::Memory
        );
    }
    drop(h);
    let mut h = open()?;
    let latest = hear(&mut h, "What was the last thing I told you?");
    assert!(latest.text.contains("My notebook is blue."), "{latest:?}");
    assert!(hear(&mut h, "Show sources").text.contains("Source "));
    for (line, expected) in [
        ("What did I say about my telescope?", "Comet"),
        ("What did we discuss about the notebook?", "blue"),
        ("How do I prefer summaries?", "short summaries"),
        ("What do you remember about Comet?", "telescope"),
    ] {
        let r = hear(&mut h, line);
        assert_eq!(r.card, Card::Memory);
        assert!(
            r.text.contains(expected) && !r.text.contains("Casey"),
            "{r:?}"
        );
        assert!(!r.text.contains("2. "), "{r:?}");
        assert!(hear(&mut h, "Show sources").text.contains("Source "));
    }
    assert!(
        hear(&mut h, "What did we discuss about the submarine?")
            .text
            .contains("couldn't find")
    );
    assert!(hear(&mut h, "Show sources").text.contains("don't have"));
    assert!(hear(&mut h, "Pause memory").text.contains("paused"));
    assert!(
        hear(&mut h, "What did I say about the telescope?")
            .text
            .contains("paused")
    );
    assert!(h.profile().jobs.is_empty() && h.profile().history.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_QWEN and BURNOS_TEST_MEMORY"]
fn one_selected_quote_goes_to_a_local_agent_after_review() -> Result<()> {
    let dir = ProfileDir::fresh("memory-brief")?;
    let open = || dir.open(PathBuf::from(std::env::var("BURNOS_QWEN")?));
    let mut h = open()?;
    hear(&mut h, "Remember that my telescope is named Comet.");
    hear(&mut h, "Remember that my sailboat is named Stardust.");
    let text = hear(&mut h, "Recall telescope");
    assert!(text.text.contains("Comet") && !text.text.contains("Stardust"));
    let r = hear(
        &mut h,
        "Use memory one to write a note about the telescope.",
    );
    assert_eq!(r.card, Card::Approval);
    assert!(r.text.contains("Comet") && !r.text.contains("Stardust"));
    hear(&mut h, "Cancel");
    assert!(h.profile().jobs.is_empty());
    assert_eq!(
        hear(&mut h, "Use that memory to write a note").card,
        Card::Error
    );
    hear(&mut h, "Recall telescope");
    let original = hear(&mut h, "Show sources").text;
    let r = hear(
        &mut h,
        "Use that memory to write its name in a new file called scope.txt",
    );
    assert_eq!(r.card, Card::Approval);
    let words = approval(&r);
    assert!(h.profile().jobs.is_empty());
    let outcome = hear(&mut h, &words);
    assert_eq!(h.profile().jobs.len(), 1);
    let task = &h.profile().jobs[0];
    assert!(task.provider.is_none());
    assert!(!task.goal.contains("Comet") && !task.goal.contains("Stardust"));
    let short = original.split("Source ").last().unwrap();
    assert!(task.evidence.iter().any(|s| s.contains(short)), "{task:?}");
    assert!(!h.workspace.join("scope.txt").exists());
    assert!(!outcome.text.contains("Stardust"));
    assert!(
        h.has_pending() && outcome.text.contains("scope.txt") && outcome.text.contains("Comet"),
        "{outcome:?}"
    );
    let edit = approval(&outcome);
    assert_ne!(edit, words);
    let saved = hear(&mut h, &edit);
    assert_eq!(saved.card, Card::Note, "{saved:?}");
    assert_eq!(
        std::fs::read_to_string(h.workspace.join("scope.txt"))?.trim(),
        "Comet"
    );
    assert!(h.profile().history.is_empty());
    drop(h);
    let mut h = open()?;
    assert_eq!(hear(&mut h, "Retry task one").card, Card::Error);
    assert!(h.profile().jobs.len() == 1 && !h.busy());
    assert!(hear(&mut h, "Review task one").text.contains(short));
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS, BURNOS_QWEN and BURNOS_TEST_MEMORY"]
fn voice_preferences_apply_across_chats_and_restart_without_becoming_prompts() -> Result<()> {
    let dir = ProfileDir::fresh("preferences")?;
    let model = PathBuf::from(std::env::var("BURNOS_QWEN")?);
    let mut say = voice_loop()?;
    let mut h = dir.open(model.clone())?;
    let first = say(&mut h, "Always call me Captain.")?;
    assert!(first.text.to_lowercase().contains("captain"), "{first:?}");
    let source = hear(&mut h, "Show sources").text;
    let id = source.split_once("Source ").unwrap().1;
    let direct = say(&mut h, "What do you call me?")?;
    assert!(direct.text.to_lowercase().contains("captain"));
    assert!(hear(&mut h, "Show sources").text.contains(id));
    let again = hear(&mut h, "Always call me Captain");
    assert!(!h.has_pending() && again.text.to_lowercase().contains("captain"));
    let review = say(&mut h, "Always call me Skipper.")?;
    assert_eq!(review.card, Card::Approval);
    hear(&mut h, "Cancel");
    assert!(!h.has_pending());
    let brief = say(&mut h, "Keep your answers short.")?;
    assert!(brief.text.contains("short"), "{brief:?}");
    assert!(h.profile().history.is_empty());
    h.enable_early_speech();
    let preferences = say(&mut h, "Show my voice preferences.")?;
    assert!(
        preferences.text.contains("Captain")
            && preferences.text.contains("Short")
            && matches!(preferences.view, burnos::harness::View::Facts { .. })
    );
    let card = say(&mut h, "What is the capital of Japan?")?;
    let text = card.text.to_lowercase();
    assert!(
        text.starts_with("captain, ") && text.contains("tokyo"),
        "{card:?}"
    );
    assert!(
        !h.profile().history[0]
            .answer
            .to_lowercase()
            .contains("captain")
    );
    assert!(
        !h.profile().jobs[0]
            .result
            .to_lowercase()
            .contains("captain")
    );
    let sources = hear(&mut h, "Show sources");
    assert!(
        sources.text.contains(id) && sources.text.matches("Source ").count() == 2,
        "{sources:?}"
    );
    hear(&mut h, "New conversation");
    drop(h);

    let mut h = dir.open(model.clone())?;
    assert!(
        say(&mut h, "How should you address me?")?
            .text
            .to_lowercase()
            .contains("captain")
    );
    let reply = say(&mut h, "What is the capital of Germany?")?;
    assert!(
        reply.text.to_lowercase().starts_with("captain, ") && reply.text.contains("Berlin"),
        "{reply:?}"
    );
    // Personalized output never becomes the model's conversational primer.
    assert!(
        h.profile()
            .history
            .iter()
            .all(|t| !t.answer.to_lowercase().contains("captain"))
    );
    let other = ProfileDir::fresh("other-voice")?;
    let mut isolated = other.open(other.0.join("no-model"))?;
    assert!(
        hear(&mut isolated, "What is my nickname?")
            .text
            .contains("don't have")
    );
    drop(isolated);
    let review = say(&mut h, "Always call me Skipper.")?;
    let accept = approval(&review);
    assert!(say(&mut h, &accept)?.text.contains("Updated"));
    assert!(
        h.profile()
            .recent_chat()
            .iter()
            .any(|turn| turn.answer.contains("Berlin")),
        "Changing a salutation must not invalidate the answer it introduced"
    );
    let updated = hear(&mut h, "Show my preferences");
    assert!(
        updated.text.to_lowercase().contains("skipper")
            && !updated.text.to_lowercase().contains("captain")
    );
    let replacement = hear(&mut h, "How should you address me?").text;
    assert!(replacement.to_lowercase().contains("skipper"));
    assert!(!hear(&mut h, "Show sources").text.contains(id));
    hear(&mut h, "Pause memory");
    assert!(hear(&mut h, "What do you call me?").text.contains("paused"));
    assert!(
        !hear(&mut h, "Name three colors.")
            .text
            .to_lowercase()
            .contains("skipper")
    );
    hear(&mut h, "Resume memory");
    let forget = approval(&hear(&mut h, "Forget about Skipper."));
    assert!(hear(&mut h, &forget).text.contains("Removed"));
    drop(h);
    let mut h = dir.open(model)?;
    assert!(
        hear(&mut h, "What is my nickname?")
            .text
            .contains("don't have")
    );
    assert!(
        hear(&mut h, "How long should your answers be?")
            .text
            .contains("short")
    );
    let reply = hear(&mut h, "What is the capital of Japan?");
    assert!(
        reply.text.contains("Tokyo")
            && !reply.text.to_lowercase().contains("skipper")
            && !reply.text.to_lowercase().contains("captain")
    );
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_TEST_MEMORY"]
fn forget_one_source_instead_of_a_topic() -> Result<()> {
    let dir = ProfileDir::fresh("exact-erase")?;
    let open = || dir.open(dir.0.join("no-model"));
    let mut h = open()?;
    let msg = hear(&mut h, "Forget that");
    assert!(msg.card == Card::Error && !h.has_pending());
    for line in ["Cancel.", "Never mind.", "Nevermind.", "Forget it."] {
        assert_ne!(hear(&mut h, line).card, Card::Approval);
    }
    assert!(h.profile().history.is_empty());
    assert!(
        hear(&mut h, "Please remember my notebook is blue.")
            .text
            .contains("Remembered")
    );
    let shown = hear(&mut h, "Show sources");
    assert!(shown.text.contains("Source "));
    let r = hear(&mut h, "Forget that");
    assert!(r.text.contains("my notebook is blue"));
    let old = approval(&r);
    assert!(hear(&mut h, "Cancel").text.contains("Cancelled"));
    assert_ne!(hear(&mut h, &old).card, Card::Approval);
    assert!(
        hear(&mut h, "Do not forget that my notebook is blue and green.")
            .text
            .contains("Remembered")
    );
    let show = hear(&mut h, "Show memories");
    assert!(
        show.text.contains("1. my notebook is blue and green.")
            && show.text.contains("2. my notebook is blue.")
    );
    assert!(!show.text.contains("Cancel"));
    assert_eq!(hear(&mut h, "Forget that.").card, Card::Error);
    assert!(!h.has_pending());
    hear(&mut h, "Show memories");
    let r = hear(&mut h, "Forget memory two.");
    let body = r.text.rsplit_once("\nSay ").unwrap().0;
    assert!(body.contains("“my notebook is blue.”") && !body.contains("green"));
    let words = approval(&r);
    assert!(hear(&mut h, &words).text.contains("Removed that source"));
    assert_eq!(hear(&mut h, &words).card, Card::Error);
    let left = hear(&mut h, "Show memories");
    assert_eq!(left.text, "1. my notebook is blue and green.");
    hear(&mut h, "Remember that I prefer jasmine tea.");
    hear(&mut h, "Show my preferences");
    let review = hear(&mut h, "Forget preference one");
    assert!(review.text.contains("jasmine tea"));
    assert!(
        hear(&mut h, &approval(&review))
            .text
            .contains("Removed that source")
    );
    drop(h);
    let mut h = open()?;
    assert!(
        hear(&mut h, "Show my preferences")
            .text
            .contains("couldn't find")
    );
    assert_eq!(hear(&mut h, "Show memories").text, left.text);
    assert!(!h.has_pending() && h.profile().history.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS and BURNOS_TEST_MEMORY"]
fn forget_that_by_voice_and_restart() -> Result<()> {
    let dir = ProfileDir::fresh("spoken-erase")?;
    let open = || dir.open(dir.0.join("no-model"));
    let mut h = open()?;
    let mut say = voice_loop()?;
    say(&mut h, "Please remember that my notebook is blue.")?;
    say(&mut h, "Remember that my backpack is green.")?;
    let item = say(&mut h, "Show memories.")?;
    assert!(item.text.contains("backpack"));
    let review = say(&mut h, "Forget memory one.")?;
    assert!(review.text.contains("backpack"));
    say(&mut h, "Cancel.")?;
    assert!(!h.has_pending());
    let recall = say(&mut h, "Recall backpack.")?;
    assert!(recall.text.contains("backpack"));
    say(&mut h, "Show sources.")?;
    let review = say(&mut h, "Forget that.")?;
    let phrase = format!(
        "Confirm {}.",
        approval(&review).strip_prefix("confirm ").unwrap()
    );
    assert!(say(&mut h, &phrase)?.text.contains("Removed that source"));
    drop(h);
    let mut h = open()?;
    let remaining = say(&mut h, "Show memories.")?;
    assert!(remaining.text.contains("notebook") && !remaining.text.contains("backpack"));
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_QWEN and BURNOS_TEST_MEMORY"]
fn local_chat_supplies_a_source_and_forget_that_does_not_remove_unrelated_answers() -> Result<()> {
    let dir = ProfileDir::fresh("chat-source")?;
    let model = PathBuf::from(std::env::var("BURNOS_QWEN")?);
    let mut h = dir.open(model.clone())?;
    hear(&mut h, "Only remember what I ask.");
    hear(&mut h, "Remember that my telescope is named Comet.");
    let unrelated = "What is the capital of Japan?";
    let related = "Suggest a case for the telescope.";
    hear(&mut h, unrelated);
    hear(&mut h, related);
    let source = hear(&mut h, "Show sources.");
    assert!(
        source.text.contains("You, ") && source.text.contains("Source "),
        "{source:?}"
    );
    let review = hear(&mut h, "Forget that.");
    assert!(
        review.text.contains("my telescope is named Comet"),
        "{review:?}"
    );
    let answer = hear(&mut h, &approval(&review));
    assert!(answer.text.contains("Removed that source"));
    assert!(!h.profile().history.iter().any(|d| d.request == related));
    assert!(h.profile().history.iter().any(|d| d.request == unrelated));
    drop(h);
    let mut h = dir.open(model)?;
    assert!(!h.profile().history.iter().any(|d| d.request == related));
    assert!(h.profile().history.iter().any(|d| d.request == unrelated));
    assert!(!hear(&mut h, "Recall telescope.").text.contains("Comet"));
    Ok(())
}
