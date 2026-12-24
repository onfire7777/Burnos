//! English text front end for the 0.19 voice data. No external phonemizer.
//! Convert the single-symbol diphthongs used in newer Misaki dictionaries
//! back to the IPA sequences the original BurnOS model saw during training.
use crate::{Result, kokoro::VOICES};
use loqui_g2p::{Dialect, G2p, OovFallback};

// IDs are determined by the original pack. 174 is unused, 176 is apostrophe.
const LEGACY: &str = concat!(
    "$;:,.!?¡¿—…\"«»“” ",
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
    "ɑɐɒæɓʙβɔɕçɗɖðʤəɘɚɛɜɝɞɟʄɡɠɢʛɦɧħɥʜɨɪʝɭɬɫɮʟɱɯɰŋɳɲɴøɵɸθœɶʘ",
    "ɹɺɾɻʀʁɽʂʃʈʧʉʊʋⱱʌɣɤʍχʎʏʑʐʒʔʡʕʢǀǁǂǃˈˌːˑʼʴʰʱʲʷˠˤ˞↓↑→↗↘\0̩'ᵻ"
);
const SPACE: u8 = 16;

pub struct English {
    reader: G2p,
    voice: usize,
}

fn id(c: char) -> Option<u8> {
    if matches!(c, '\0' | '$') {
        return None;
    }
    LEGACY.chars().position(|s| s == c).map(|v| v as u8)
}

fn encode(phonemes: &str, british: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(phonemes.len());
    let mut phones = phonemes.chars().peekable();
    while let Some(c) = phones.next() {
        let expanded = match c {
            'A' => "eɪ",
            'I' => "aɪ",
            'O' => "oʊ",
            'Q' => "əʊ",
            'W' => "aʊ",
            'Y' => "ɔɪ",
            // Misaki serializes an American alveolar tap as an uppercase T.
            // v0.19 uses the IPA tap, and has an unrelated letter at ID 36.
            'T' => "ɾ",
            'ʧ' => "tʃ",
            'ʤ' => "dʒ",
            // The old American voice pack needs the longer FLEECE vowel
            // before a voiced alveolar stop. Misaki marks the past tense of
            // "read" with ɛ, which must remain unchanged.
            'i' if !british
                && (out.last() == id('ˈ').as_ref() && phones.peek() == Some(&'T')
                    || out
                        .last()
                        .is_some_and(|v| Some(*v) == id('ˈ') || Some(*v) == id('ˌ'))
                        && phones.peek() == Some(&'d')) =>
            {
                "iː"
            }
            'ᵊ' => "ə",
            'ɜ' if !british && phones.peek() == Some(&'ɹ') => "ɜː",
            'ɑ' if !british && phones.peek() != Some(&'ː') => "ɑː",
            'ɔ' if !british && !matches!(phones.peek(), Some('ː' | 'ɪ')) => "ɔː",
            'u' if !british && phones.peek() != Some(&'ː') => "uː",
            '–' | '-' => "—",
            '’' => "'",
            _ => {
                if let Some(i) = id(c) {
                    out.push(i);
                }
                continue;
            }
        };
        out.extend(expanded.chars().filter_map(id));
    }
    out
}

/// Strip pronunciation markup from untrusted output. A source cannot use
/// Misaki overrides to secretly change a review prompt's spoken wording.
pub fn plain(text: &str) -> String {
    let cleaned = text
        .replace(['[', ']', '{', '}', '`'], " ")
        .replace("**", " ")
        .replace("__", " ")
        .replace("--locked", "dash dash locked")
        .replace("API", "A P I")
        .replace("GGUF", "G G U F")
        .replace("macOS", "Mac O S")
        .replace("GitHub", "Git Hub")
        .replace("ChatGPT", "Chat G P T")
        .replace("duckduckgo.com", "Duck Duck Go dot com")
        .replace("DuckDuckGo", "Duck Duck Go")
        .replace("Cargo.toml", "Cargo dot T O M L")
        .replace("CPU", "C P U")
        .replace("TTS", "T T S")
        .replace("PDF", "P D F")
        .replace("OCR", "O C R")
        .replace("MCP", "M C P")
        .replace("JSON", "J S O N")
        .replace("URL", "U R L")
        .replace("CLI", "C L I")
        .replace("WAV", "W A V")
        .replace('’', "'");
    cleaned
        .split_whitespace()
        .map(|token| {
            let trimmed = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'');
            let stem = trimmed
                .strip_suffix("'s")
                .or_else(|| trimmed.strip_suffix("'S"))
                .unwrap_or(trimmed);
            if stem.eq_ignore_ascii_case("burnos") {
                token.replacen(stem, "Burn O S", 1)
            } else {
                token.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl English {
    pub fn new(voice: usize) -> Result<Self> {
        let dialect = Self::dialect(voice)?;
        Ok(Self {
            reader: G2p::new(dialect, OovFallback::Neural)?,
            voice,
        })
    }

    fn dialect(voice: usize) -> Result<Dialect> {
        VOICES
            .get(voice)
            .and_then(|s| Dialect::for_kokoro_voice(s))
            .ok_or("Unknown local voice".into())
    }

    pub fn matches(&self, voice: usize) -> bool {
        Self::dialect(voice).is_ok_and(|v| v == self.reader.dialect())
    }

    pub(crate) fn select(&mut self, voice: usize) -> Result<()> {
        if self.matches(voice) {
            self.voice = voice;
        } else {
            *self = Self::new(voice)?;
        }
        Ok(())
    }

    /// Tag the whole sentence before splitting for speech. Prefer short
    /// clauses for first audio and keep continuous narration in longer runs.
    pub fn chunks(&self, text: &str) -> Result<Vec<Vec<u8>>> {
        if text.len() > 8192 {
            return Err("Read a shorter section at a time.".into());
        }
        let british = self.reader.dialect() == Dialect::British;
        let tokens = self.reader.tokens(&plain(text));
        let mut ids = Vec::new();
        for (idx, token) in tokens.iter().enumerate() {
            let next_word = tokens
                .get(idx + 1)
                .map(|t| t.text.as_str())
                .unwrap_or_default();
            // Use the American "re-dye-rect" reading for this verb. The
            // reduced first syllables can merge in the older 0.19 pack.
            let phones = if !british && token.text.eq_ignore_ascii_case("redirect") {
                "ɹiːdaɪɹˈɛkt"
            } else if token.text.eq_ignore_ascii_case("read")
                && next_word.eq_ignore_ascii_case("more")
            {
                // "Say read more." is always the present-tense imperative,
                // never the past tense ("red more").
                if VOICES[self.voice] == "am_michael" && ids.is_empty() {
                    "ɹˌiːd"
                } else if british {
                    "ɹˈiːd"
                } else {
                    "ɹˈid"
                }
            } else if VOICES[self.voice] == "am_michael"
                && ids.is_empty()
                && token.phonemes == "ɹˈid"
                && token.text.eq_ignore_ascii_case("read")
            {
                // Primary stress in this voice can sound like "raid".
                // Preserve the past tense and words within a sentence.
                "ɹˌiːd"
            } else {
                &token.phonemes
            };
            let word = encode(phones, british);
            if !word.is_empty() {
                ids.extend(word);
            }
            if token.whitespace && !ids.is_empty() && !ids.ends_with(&[SPACE]) {
                ids.push(SPACE);
            }
        }
        let parts = split(&ids);
        if parts.is_empty() {
            return Err("No English words to speak.".into());
        }
        Ok(parts)
    }
}

fn split(mut ids: &[u8]) -> Vec<Vec<u8>> {
    let mut chunks = vec![];
    while !ids.is_empty() {
        let first = chunks.is_empty();
        let target = if first { 46 } else { 110 };
        let max = ids.len().min(if first { 82 } else { 162 });
        let mut boundary = None;
        let mut word = None;
        for (i, &symbol) in ids[..max].iter().enumerate() {
            if symbol != SPACE || i == 0 {
                continue;
            }
            // Punctuation is already disambiguated by the tokenizer.
            let previous = ids[i - 1];
            if matches!(previous, 4..=6 | 10) && (first || i >= 36) {
                boundary = Some(i);
                break;
            }
            if matches!(previous, 1..=3 | 9) && i >= if first { 14 } else { 54 } {
                boundary = Some(i);
                if first || i >= target {
                    break;
                }
            }
            if i <= target || word.is_none() {
                word = Some(i);
            }
        }
        let end = boundary.unwrap_or_else(|| {
            if max == ids.len() {
                max
            } else {
                word.unwrap_or(max)
            }
        });
        let mut chunk = &ids[..end];
        while chunk.ends_with(&[SPACE]) {
            chunk = &chunk[..chunk.len() - 1];
        }
        if chunk.iter().any(|&v| v > SPACE) {
            chunks.push(chunk.to_vec());
        }
        ids = &ids[end..];
        while ids.starts_with(&[SPACE]) {
            ids = &ids[1..];
        }
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pack_ids_and_diphthongs() {
        assert_eq!(LEGACY.chars().count(), 178);
        assert_eq!(
            encode("ʧˈɛk ʤˈYn mˈiTɪŋ", false),
            encode("tʃˈɛk dʒˈɔɪn mˈiːɾɪŋ", false)
        );
        assert_eq!(
            encode("ˈOpən sˈɛɾɪŋz", false),
            [156, 57, 135, 58, 83, 56, 16, 61, 156, 86, 125, 102, 112, 68]
        );
        assert_eq!(encode("AIQWY", true), encode("eɪaɪəʊaʊɔɪ", true));
        assert_eq!(encode("'\0$ᵻ", true), [176, 177]);
    }
    #[test]
    fn chunks_keep_every_spoken_symbol_once() {
        let ids = encode(&"tˈɛst sˈaʊndz, kˈiːp ɡˈoʊɪŋ. ".repeat(48), false);
        let chunks = split(&ids);
        assert!(chunks.len() > 10);
        assert!(
            chunks
                .iter()
                .all(|x| x.len() <= 162 && !x.starts_with(&[SPACE]) && !x.ends_with(&[SPACE]))
        );
        assert_eq!(chunks.join(&SPACE), ids[..ids.len() - 1]);
        assert!(split(&[4, 16, 4, 16, 5]).is_empty());
        assert_eq!(split(&[60; 720]).concat(), [60; 720]);
        assert_eq!(plain("BurnOS [allow](/x/)"), "Burn O S allow (/x/)");
    }
    #[test]
    fn american_voice_preserves_the_two_readings_of_read() -> Result<()> {
        let mut en = English::new(0)?;
        let now = en.chunks("Read the first agent.")?;
        assert!(now[0].starts_with(&encode("ɹˈiːd ", false)));
        let past = en.chunks("I read the letter yesterday.")?;
        let sound = encode("ɹˈɛd", false);
        assert!(past[0].windows(sound.len()).any(|s| s == sound));
        let steer = en.chunks("Redirect the first agent.")?;
        assert!(steer[0].starts_with(&encode("ɹiːdaɪɹˈɛkt ", false)));
        en.select(6)?;
        assert!(en.chunks("Read the first agent.")?[0].starts_with(&encode("ɹˌiːd ", false)));
        assert_eq!(en.chunks("I read the letter yesterday.")?, past);
        en.select(0)?;
        assert_eq!(en.chunks("Read the first agent.")?, now);
        let uk = English::new(7)?;
        assert!(
            uk.chunks("Redirect the first agent.")?[0].starts_with(&encode("ɹˌiːdɪɹˈɛkt ", true))
        );
        Ok(())
    }
    #[test]
    fn english_phrases() -> Result<()> {
        let english = English::new(0)?;
        assert!(english.matches(6) && !english.matches(7));
        let a = english.chunks("Open settings.")?;
        assert_eq!(a.len(), 1);
        assert_eq!(a[0], encode("ˈoʊpən sˈɛɾɪŋz.", false));
        assert_eq!(english.chunks("I hear you. You’re ready to go.")?.len(), 2);
        assert!(english.chunks("...").is_err());
        assert!(english.chunks("Volume is 72 percent.")?[0].len() > 10);
        assert_eq!(
            plain("macOS denied this copy of BurnOS for duckduckgo.com and Cargo.toml"),
            "Mac O S denied this copy of Burn O S for Duck Duck Go dot com and Cargo dot T O M L"
        );
        let say_read_more = english.chunks("Say read more.")?;
        let present_read = encode("ɹˈiːd", false);
        let past_read = encode("ɹˈɛd", false);
        assert!(
            say_read_more[0]
                .windows(present_read.len())
                .any(|w| w == present_read),
            "expected present-tense read in 'Say read more.'"
        );
        assert!(
            !say_read_more[0]
                .windows(past_read.len())
                .any(|w| w == past_read),
            "unexpected past-tense read in 'Say read more.'"
        );
        Ok(())
    }
}
