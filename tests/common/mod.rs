//! Voice tests run entirely in fresh profiles, with a synthetic speaker
//! and the same recognizer and speech detector as the desktop application.
use burnos::{
    Result,
    harness::{Card, Harness, Reply},
    speaker::Synth,
    speech,
    store::{self, Profile},
    vad::{self, VoiceDetector},
};
use std::path::PathBuf;
pub struct ProfileDir(pub PathBuf);
impl ProfileDir {
    pub fn fresh(label: &str) -> Result<Self> {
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
}
impl Drop for ProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn approval(r: &Reply) -> String {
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

pub fn spoken(
    mut hear: impl FnMut(&mut Harness, &str) -> Reply,
) -> Result<impl FnMut(&mut Harness, &str) -> Result<Reply>> {
    let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    let mut vad = VoiceDetector::load(&root.join(vad::MODEL_FILE))?;
    let recognizer = speech::load(&root.join("parakeet.pack"))?;
    let p = Profile::default();
    Ok(move |h: &mut Harness, phrase: &str| -> Result<Reply> {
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
    })
}
