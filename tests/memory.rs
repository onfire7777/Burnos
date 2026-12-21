//! No live microphone, personal memory, shell actions or provider network.
//! Exercise the same recognizer, endpointer, harness and service as the orb.
use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, Reply},
    speaker::Synth,
    speech,
    store::{self, Profile},
    vad::{self, VoiceDetector},
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

struct ProfileDir(PathBuf);
impl ProfileDir {
    fn fresh(label: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "burnos-{label}-{}-{}",
            std::process::id(),
            store::now()
        ));
        if path.try_exists()? {
            return Err("Refusing to reuse a test directory".into());
        }
        store::private_dir(&path)?;
        Ok(Self(path))
    }
    fn open(&self, model: PathBuf) -> Result<Harness> {
        let mut h = Harness::open(&self.0, model, None, Desktop::new(Detached, true))?;
        h.attach_memory(std::env::var("BURNOS_TEST_MEMORY")?.into());
        Ok(h)
    }
}
impl Drop for ProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
fn approval(r: &Reply) -> String {
    assert_eq!(r.card, Card::Approval);
    r.text
        .rsplit_once("Say ")
        .unwrap()
        .1
        .split_once(", or cancel")
        .unwrap()
        .0
        .into()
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

#[test]
#[ignore = "requires BURNOS_MODELS, BURNOS_QWEN and BURNOS_TEST_MEMORY"]
fn voice_to_memory_to_voice_with_real_models() -> Result<()> {
    let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let model = PathBuf::from(std::env::var("BURNOS_QWEN")?);
    let dir = ProfileDir::fresh("voice-memory")?;
    let mut h = dir.open(model.clone())?;
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    let mut vad = VoiceDetector::load(&root.join(vad::MODEL_FILE))?;
    let recognizer = speech::load(&root.join("parakeet.pack"))?;
    let p = Profile::default();
    let mut round = |h: &mut Harness, phrase: &str| -> Result<Reply> {
        let audio = synth.render(phrase, 0, 100)?;
        let pcm: Vec<_> = audio
            .samples
            .into_iter()
            .map(|x| x as f32 / 32768.)
            .collect();
        let mut room = vec![0.; 8000];
        room.extend(telmo::resample::resample(&pcm, audio.sample_rate, 16000));
        room.resize(room.len() + 24000, 0.);
        vad.reset();
        let mut clips = Vec::new();
        for chunk in room.chunks(320) {
            if let Some(v) = vad.push(chunk, p.threshold, p.pause_ms) {
                clips.push(v)
            }
        }
        assert_eq!(clips.len(), 1, "{phrase}");
        let line = speech::recognize(&recognizer, &clips[0], None, false)?;
        let result = hear(h, &line);
        if !result.spoken.is_empty() {
            let response = synth.render(&result.spoken, 0, 100)?;
            assert!(
                response.samples.len() > 1000
                    && response.samples.iter().any(|v| v.unsigned_abs() > 100)
            );
        }
        Ok(result)
    };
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
