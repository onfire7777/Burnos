//! Guard complete records before clipping, including split UTF-8 and ANSI.
use std::sync::LazyLock;
/// Keep the terminal's conservative treatment of raw Basic tokens.
pub(super) fn sensitive(text: &str) -> bool {
    static BASIC: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\bbasic\s+[a-z0-9_+/=-]{8,}").expect("terminal Basic pattern")
    });
    crate::privacy::sensitive(text) || BASIC.is_match(&strip_ansi(text))
}
use crate::privacy::strip_ansi;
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
        if sensitive(&raw) {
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
    fn opaque_basic_fields_stay_hidden_in_output() {
        for shape in [
            "Basic 12345678",
            "bAsic aaaaaaaaaaaaaaaaa",
            "Basic \x1b[34m012345678\x1b[0m",
        ] {
            assert_eq!(collect(shape.as_bytes(), 1), HIDDEN);
        }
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
