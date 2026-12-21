//! ANSI recognizer adapted from Reformed Agent 55c5449, crates/hermes-tools/src/ansi_strip.rs.
//! Secret families follow credential_guard.rs and tools/terminal.rs.
//! MIT. See packaging/source-licenses/Reformed-Agent.txt.
//! Screen entire records before budget clipping, including split UTF-8 and ANSI.
use base64::prelude::{BASE64_STANDARD, BASE64_STANDARD_NO_PAD, Engine};
use regex::RegexSet;
use std::borrow::Cow;
use std::sync::LazyLock;
use std::sync::OnceLock;

use regex::Regex;

fn escape_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"\x1b(?:",
            r"\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]", // CSI
            r"|\][\s\S]*?(?:\x07|\x1b\\)",            // OSC, BEL or ST
            r"|[PX^_][\s\S]*?\x1b\\",                 // DCS, SOS, PM, APC
            r"|[\x20-\x2f]+[\x30-\x7e]",              // nF
            r"|[\x30-\x7e]",                          // Fp, Fe, Fs
            r")",
            r"|\x{9b}[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]", // 8-bit CSI
            r"|\x{9d}[\s\S]*?(?:\x07|\x{9c})",             // 8-bit OSC
            r"|[\x{80}-\x{9f}]",                           // other C1 controls
        ))
        .expect("ANSI escape regex")
    })
}

/// `text` without its terminal escape sequences; borrowed when it has none.
pub(crate) fn strip_ansi(text: &str) -> Cow<'_, str> {
    let has_escape = text
        .chars()
        .any(|c| c == '\u{1b}' || ('\u{80}'..='\u{9f}').contains(&c));
    if !has_escape {
        return Cow::Borrowed(text);
    }
    escape_regex().replace_all(text, "")
}

// Whole-record suppression covers quoted values containing whitespace.
// Do this after removing presentation sequences, before either head/tail
// clipping or feeding a terminal result into another model call.
static PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
    r#"(?i)\b[A-Z0-9_-]*(?:secret|api[_ -]*key|password|passwd|pwd|access[_ -]*key|private[_ -]?key|client[_ -]?secret|session[_ -]?id)[A-Z0-9_-]*["']?\s*[:=]"#,
    r#"(?i)\b[A-Z0-9_-]*token(?:[_-][A-Z0-9_-]+|value|id|[0-9]+)?["']?\s*[:=]"#,
    r"(?i)\b(?:authorization|proxy-authorization|cookie|set-cookie|x-api-key)\s*:",
    r"(?i)\bbearer\s+[A-Za-z0-9_+/=-]{8,}",
    r"(?i)\b(?:https?|postgres(?:ql)?|mysql|mongodb(?:\+srv)?|redis)://[^\s/]+@",
    r"(?i)\b(?:sk-|(?:s|r)k_(?:live|test)_|github_pat_|gh[pousr]_|xox[baprs]-|glpat-)[A-Za-z0-9_-]{8,}",
    r"(?i)\b(?:AKIA|ASIA)[0-9A-Z]{16}\b|\bAIza[0-9A-Za-z_-]{35}\b",
    r"\b\d{8,12}:[A-Za-z0-9_-]{30,}\b",
    r"(?i)\beyJ[A-Za-z0-9_-]+\.eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
    r"(?i)\bprivate key-----",
    r#"(?i)(?:--(?:password|token|secret|api[_-]?key)|\b(?:password|passcode|api key) is)\s+\S+"#,
]).expect("fixed credential rules")
});

// Apply the same rules before clipping a turn, presenting an observation,
// exporting it to memory or a model, or restoring historical context.
// Ignore formatting in the detector only. Never rewrite user evidence.
fn invisible(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(c, '\u{ad}'|'\u{61c}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{2069}'|'\u{feff}')
}

// Decode the original case-sensitive payload as one user/password pair.
// Guessing the case of normalized words can turn ordinary prose into a match.
fn basic_credentials(plain: &str) -> bool {
    static BASIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i:\bbasic)\s+([A-Za-z0-9+/]+={0,2})").expect("Basic credentials")
    });
    BASIC.captures_iter(plain).any(|m| {
        let payload = &m[1];
        let engine = if payload.ends_with('=') {
            &BASE64_STANDARD
        } else {
            &BASE64_STANDARD_NO_PAD
        };
        engine
            .decode(payload)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .is_some_and(|pair| pair.contains(':') && !pair.chars().any(char::is_control))
    })
}

fn inspect(plain: &str) -> bool {
    // Spoken prompts may be supplied pre-normalized, including a trailing
    // space at the end of a provisional speech fragment.
    PATTERNS.is_match(plain)
        || basic_credentials(plain)
        || spoken(plain)
        || spoken(&crate::tools::normal(plain))
}

pub(crate) fn sensitive(text: &str) -> bool {
    if inspect(text) {
        return true;
    }
    if !text.chars().any(invisible) {
        return false;
    }
    let display = strip_ansi(text);
    let cleaned = display.replace(invisible, "");
    inspect(&cleaned)
}

fn spoken(line: &str) -> bool {
    [
        "my key is ",
        "my api key is ",
        "openai key ",
        "open ai key ",
        "openrouter key ",
        "open router key ",
        "a p i key ",
        "sk proj ",
        "s k proj ",
        "sk or v1 ",
        "s k or v1 ",
        "password is ",
        "password:",
        "password=",
        "my password ",
        "passcode is ",
        "secret key ",
        "api key:",
        "api_key=",
        "api-key:",
        "my api key ",
        "access_token=",
        "token is ",
        "auth token ",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
        "ghr_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "bearer ",
        "api key is ",
        "ghp_",
        "access token is ",
        "private key-----",
    ]
    .iter()
    .any(|s| line.contains(s))
        || line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .any(|w| w.starts_with("sk-"))
        || line.split_once("api key ").is_some_and(|(_, tail)| {
            tail.split_whitespace()
                .next()
                .is_some_and(|w| w.len() >= 12)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_basic_checks_the_original_encoded_pair() {
        for raw in [
            "Basic dGVzdDphYmNk",
            "Basic dGVz\u{200b}dDphYmNk.",
            "Basic YWJjOmRlZg==",
            "basic YWJjOmRlZg",
        ] {
            assert!(sensitive(raw), "{raw}");
        }
        for invalid in ["no separator", "user:\0binary"] {
            assert!(!sensitive(&format!(
                "Basic {}",
                BASE64_STANDARD.encode(invalid)
            )));
        }
    }

    #[test]
    fn context_and_display_share_checks_even_on_obscured_text() {
        for snippet in [
            "AP\u{202E}I_\x1b[31mKEY\x1b[0m = \"fixture\"",
            "gh\u{9b}31mp_synthetic",
            "client\u{200B}_se\u{feff}cret: fixture",
            "Authorization: Basic dGVzdDphYmNk",
            "MY_ACCESS_TOKEN=fixture",
            "GITHUB_TOKEN2=fixture",
            "TOKEN1=fixture",
            "sessionToken: fixture",
            "token_value=fixture",
            "my token is fixture",
            "API_KEY=fixture",
            "abc\n--token sample",
            "redis://demo:sample@local.invalid",
            "mongodb+srv://demo:sample@local.invalid",
            "AKIA0123456789ABCDEF",
            "my a p i key is an example",
            "123456789:abcdefghijklmnopqrstuvwxyz123456789",
            "Xoxs-abcdef",
            "eyJexample.eyJexample.signature",
        ] {
            assert!(sensitive(snippet));
            assert!(sensitive(&crate::tools::normal(snippet)));
        }
        for public in [
            "How do I connect an API key?",
            "Set up a basic configuration.",
            "Give me a basic overview of Rust",
            "What are the basic settings?",
            "How does basic authentication work?",
            "I have a basic question.",
            "I have a basic computer.",
            "Are there basic language options?",
            "My token count is high",
            "max_tokens=128",
            "Explain tokenization: give examples",
            "What is the password manager for?",
            "https://example.com/help",
            "A song by Beyoncé",
        ] {
            assert!(!sensitive(public), "{public}");
        }
    }
}
