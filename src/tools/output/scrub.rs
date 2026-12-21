//! ANSI recognizer adapted from Reformed Agent 55c5449, crates/hermes-tools/src/ansi_strip.rs.
//! Secret families follow credential_guard.rs and tools/terminal.rs.
//! MIT. See packaging/source-licenses/Reformed-Agent.txt.
//! Screen entire records before budget clipping, including split UTF-8 and ANSI.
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
fn strip_ansi(text: &str) -> Cow<'_, str> {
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
    r#"(?i)\b[A-Z0-9_-]*(?:secret|token|api[_ -]*key|password|passwd|pwd|access[_ -]*key|private[_ -]?key|client[_ -]?secret|session[_ -]?id)[A-Z0-9_-]*["']?\s*[:=]"#,
    r"(?i)\b(?:authorization|proxy-authorization|cookie|set-cookie|x-api-key)\s*:",
    r"(?i)\b(?:bearer|basic)\s+[A-Za-z0-9_+/=-]{8,}",
    r"(?i)\b(?:https?|postgres(?:ql)?|mysql|mongodb(?:\+srv)?|redis)://[^\s/]+@",
    r"(?i)\b(?:sk-|(?:s|r)k_(?:live|test)_|github_pat_|gh[pousr]_|xox[baprs]-|glpat-)[A-Za-z0-9_-]{8,}",
    r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b|\bAIza[0-9A-Za-z_-]{35}\b",
    r"\b\d{8,12}:[A-Za-z0-9_-]{30,}\b",
    r"\beyJ[A-Za-z0-9_-]+\.eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
    r#"(?i)(?:--(?:password|token|secret|api[_-]?key)|\b(?:password|passcode|api key) is)\s+\S+"#,
]).expect("fixed terminal redaction rules")
});
pub(crate) fn sensitive(text: &str) -> bool {
    PATTERNS.is_match(text) || text.contains("PRIVATE KEY-----")
}
pub(super) const HIDDEN: &str = "[sensitive output hidden]";
pub(super) const LONG: &str = "[long line of output omitted]";
const MAX_LINE: usize = 16 * 1024;

#[derive(Default)]
pub(super) struct Records {
    partial: Vec<u8>,
    over: bool,
    key: bool,
    cr: bool,
}

impl Records {
    /// Buffer only the current bounded record. Output can arrive one byte
    /// at a time. Do not leave the suffix of an oversized line in the tail.
    pub fn push(&mut self, mut data: &[u8], mut emit: impl FnMut(&[u8])) {
        while !data.is_empty() {
            if self.cr {
                self.cr = false;
                if data[0] == b'\n' {
                    data = &data[1..];
                    continue;
                }
            }
            let n = data
                .iter()
                .position(|byte| matches!(byte, b'\n' | b'\r'))
                .unwrap_or(data.len());
            if !self.over {
                if self.partial.len() + n > MAX_LINE {
                    self.over = true;
                } else {
                    self.partial.extend_from_slice(&data[..n]);
                }
            }
            let Some(&end) = data.get(n) else {
                break;
            };
            self.cr = end == b'\r';
            let (value, key) = self.clean();
            emit(value.as_bytes());
            emit(b"\n");
            self.key = key;
            self.partial.clear();
            self.over = false;
            data = &data[n + 1..];
        }
    }
    fn clean(&self) -> (String, bool) {
        let raw = String::from_utf8_lossy(&self.partial);
        let plain = strip_ansi(&raw);
        let text = plain.trim_end_matches('\r');
        let begin = text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----");
        let end = text.contains("-----END ") && text.contains("PRIVATE KEY-----");
        if self.key || begin || end {
            return (HIDDEN.into(), !end);
        }
        if self.over {
            return (LONG.into(), false);
        }
        if sensitive(text) {
            return (HIDDEN.into(), false);
        }
        (
            text.replace(
                |c: char| {
                    (c.is_control() && c != '\t')
                        || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                },
                " ",
            ),
            false,
        )
    }
    pub fn remaining(&self) -> String {
        if self.partial.is_empty() && !self.over {
            String::new()
        } else {
            self.clean().0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn collect(bytes: &[u8], block: usize) -> String {
        let mut s = Records::default();
        let mut out = Vec::new();
        for piece in bytes.chunks(block) {
            s.push(piece, |data| out.extend_from_slice(data));
        }
        out.extend_from_slice(s.remaining().as_bytes());
        String::from_utf8(out).unwrap()
    }
    #[test]
    fn split_ansi_secrets_and_utf8_have_one_result() {
        let source = "Café \x1b[32mOK\x1b[0m\r\nAPI_\x1b[31mKEY\x1b[0m=\"fictional secret\"\n-----BEGIN TEST PRIVATE KEY-----\nnot shown\n-----END TEST PRIVATE KEY-----\r\nAuthorization: Bearer never-show\n\x1b]8;;https://example.org\x1b\\link\x1b]8;;\x1b\\ done";
        let want = format!("Café OK\n{HIDDEN}\n{HIDDEN}\n{HIDDEN}\n{HIDDEN}\n{HIDDEN}\nlink done");
        for n in [1, 2, 5, 29, 93, 1024] {
            assert_eq!(collect(source.as_bytes(), n), want);
        }
    }
    #[test]
    fn no_secrets_in_clipped_tail_and_ordinary_diagnostics_remain() {
        let mut c = super::super::Capture::default();
        c.add(
            format!(
                "error in src/main.rs:4\nACCESS_TOKEN={}private_suffix\nsuccess\n",
                "x".repeat(12000)
            )
            .as_bytes(),
        );
        let t = c.text();
        assert!(
            t.starts_with("error in src/main.rs:4\n")
                && t.ends_with("success")
                && t.contains(HIDDEN)
                && !t.contains("private_suffix")
        );
        let long = format!("{}\nnext", "x".repeat(MAX_LINE + 1));
        assert_eq!(collect(long.as_bytes(), 10), format!("{LONG}\nnext"));
    }
}
