//! Bounded, chunk-boundary-safe output buffer with streaming VT/ANSI escape
//! stripping, best-effort secret line redaction, oversized-line omission,
//! head+tail clipping on UTF-8 boundaries, and bounded incremental chunk ring.

use crate::types::{
    OutputChunk, OutputLimits, OutputRead, OutputSnapshot, OutputStream, StreamSnapshot,
};
use std::{collections::VecDeque, time::Duration};

const OMIT_MARKER: &str = "\n... output omitted ...\n";
const LONG_LINE_PLACEHOLDER: &str = "[long line of output omitted]";
const REDACTED_LINE_PLACEHOLDER: &str = "[sensitive output hidden]";

/// Returns `true` for Unicode bidirectional formatting/override controls.
pub(crate) const fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

const fn is_invisible(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum EscapeState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    StString,
    StEsc,
    Charset,
}

#[derive(Debug)]
struct StreamBuffer {
    utf8_pending: Vec<u8>,
    esc_state: EscapeState,
    saw_cr: bool,
    pending_line: String,
    pending_oversized: bool,
    in_private_key_block: bool,

    head: String,
    tail: String,
    clipped: bool,
    total_bytes_observed: u64,
    omitted_bytes: u64,
    redacted_lines: u64,
}

impl StreamBuffer {
    fn new() -> Self {
        Self {
            utf8_pending: Vec::new(),
            esc_state: EscapeState::Normal,
            saw_cr: false,
            pending_line: String::new(),
            pending_oversized: false,
            in_private_key_block: false,
            head: String::new(),
            tail: String::new(),
            clipped: false,
            total_bytes_observed: 0,
            omitted_bytes: 0,
            redacted_lines: 0,
        }
    }

    fn push_raw(&mut self, bytes: &[u8], limits: &OutputLimits) -> Vec<String> {
        self.total_bytes_observed = self.total_bytes_observed.saturating_add(bytes.len() as u64);
        self.utf8_pending.extend_from_slice(bytes);
        let text = self.drain_utf8(false);
        self.ingest_text(&text, limits)
    }

    fn finish(&mut self, limits: &OutputLimits) -> Vec<String> {
        let mut emitted = Vec::new();
        let text = self.drain_utf8(true);
        if !text.is_empty() {
            emitted.extend(self.ingest_text(&text, limits));
        }
        if self.saw_cr {
            self.saw_cr = false;
            emitted.extend(self.flush_line(true, limits));
        } else if !self.pending_line.is_empty() || self.pending_oversized {
            emitted.extend(self.flush_line(false, limits));
        }
        emitted
    }

    fn drain_utf8(&mut self, flush: bool) -> String {
        let mut out = String::new();
        let mut offset = 0;
        while offset < self.utf8_pending.len() {
            match std::str::from_utf8(&self.utf8_pending[offset..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    offset = self.utf8_pending.len();
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid =
                            std::str::from_utf8(&self.utf8_pending[offset..offset + valid_len])
                                .unwrap_or_default();
                        out.push_str(valid);
                        offset += valid_len;
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            offset += invalid_len;
                        }
                        None => {
                            if flush {
                                out.push('\u{FFFD}');
                                offset = self.utf8_pending.len();
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
        }
        if offset > 0 {
            self.utf8_pending.drain(..offset);
        }
        out
    }

    fn ingest_text(&mut self, text: &str, limits: &OutputLimits) -> Vec<String> {
        let mut emitted = Vec::new();
        for ch in text.chars() {
            if limits.strip_ansi && self.consume_escape(ch) {
                continue;
            }
            if is_bidi(ch) {
                continue;
            }
            if ch == '\r' {
                if self.saw_cr {
                    emitted.extend(self.flush_line(true, limits));
                }
                self.saw_cr = true;
                continue;
            }
            if ch == '\n' {
                self.saw_cr = false;
                emitted.extend(self.flush_line(true, limits));
                continue;
            }
            if self.saw_cr {
                self.saw_cr = false;
                emitted.extend(self.flush_line(true, limits));
            }
            if ch.is_control() && ch != '\t' {
                continue;
            }
            if self.pending_oversized {
                self.omitted_bytes = self.omitted_bytes.saturating_add(ch.len_utf8() as u64);
                continue;
            }
            if self.pending_line.len() + ch.len_utf8() > limits.max_line_bytes {
                self.omitted_bytes = self
                    .omitted_bytes
                    .saturating_add((self.pending_line.len() + ch.len_utf8()) as u64);
                self.pending_line.clear();
                self.pending_oversized = true;
                continue;
            }
            self.pending_line.push(ch);
        }
        emitted
    }

    /// Streaming VT/ANSI escape stripper across arbitrary chunk boundaries.
    fn consume_escape(&mut self, ch: char) -> bool {
        match self.esc_state {
            EscapeState::Normal => match ch {
                '\x1b' => {
                    self.esc_state = EscapeState::Esc;
                    true
                }
                '\u{009B}' => {
                    self.esc_state = EscapeState::Csi;
                    true
                }
                '\u{009D}' => {
                    self.esc_state = EscapeState::Osc;
                    true
                }
                '\u{0090}' | '\u{0098}' | '\u{009E}' | '\u{009F}' => {
                    self.esc_state = EscapeState::StString;
                    true
                }
                _ => false,
            },
            EscapeState::Esc => {
                self.esc_state = match ch {
                    '[' => EscapeState::Csi,
                    ']' => EscapeState::Osc,
                    'P' | 'X' | '^' | '_' => EscapeState::StString,
                    '(' | ')' | '*' | '+' | '-' | '.' | '/' => EscapeState::Charset,
                    _ => EscapeState::Normal,
                };
                true
            }
            EscapeState::Charset => {
                self.esc_state = EscapeState::Normal;
                true
            }
            EscapeState::Csi => {
                if ('\u{0040}'..='\u{007E}').contains(&ch) {
                    self.esc_state = EscapeState::Normal;
                }
                true
            }
            EscapeState::Osc => {
                if ch == '\x07' || ch == '\u{009C}' {
                    self.esc_state = EscapeState::Normal;
                } else if ch == '\x1b' {
                    self.esc_state = EscapeState::OscEsc;
                }
                true
            }
            EscapeState::OscEsc => {
                if ch == '\\' {
                    self.esc_state = EscapeState::Normal;
                } else if ch != '\x1b' {
                    self.esc_state = EscapeState::Osc;
                }
                true
            }
            EscapeState::StString => {
                if ch == '\u{009C}' {
                    self.esc_state = EscapeState::Normal;
                } else if ch == '\x1b' {
                    self.esc_state = EscapeState::StEsc;
                }
                true
            }
            EscapeState::StEsc => {
                if ch == '\\' {
                    self.esc_state = EscapeState::Normal;
                } else if ch != '\x1b' {
                    self.esc_state = EscapeState::StString;
                }
                true
            }
        }
    }

    fn flush_line(&mut self, newline: bool, limits: &OutputLimits) -> Vec<String> {
        let mut line = if self.pending_oversized {
            self.pending_oversized = false;
            self.pending_line.clear();
            LONG_LINE_PLACEHOLDER.to_owned()
        } else {
            let raw = std::mem::take(&mut self.pending_line);
            if limits.redact_secrets && self.should_redact(&raw) {
                self.redacted_lines = self.redacted_lines.saturating_add(1);
                REDACTED_LINE_PLACEHOLDER.to_owned()
            } else {
                raw
            }
        };
        if newline {
            line.push('\n');
        }
        if line.is_empty() {
            return Vec::new();
        }
        self.append_bounded(&line, limits);
        vec![line]
    }

    fn should_redact(&mut self, line: &str) -> bool {
        let cleaned;
        let text = if line.chars().any(is_invisible) {
            cleaned = line
                .chars()
                .filter(|&c| !is_invisible(c))
                .collect::<String>();
            cleaned.as_str()
        } else {
            line
        };
        let upper = text.to_ascii_uppercase();
        if upper.contains("BEGIN") && upper.contains("PRIVATE KEY-----") {
            self.in_private_key_block = true;
            return true;
        }
        if self.in_private_key_block {
            if upper.contains("END") && upper.contains("PRIVATE KEY-----") {
                self.in_private_key_block = false;
            }
            return true;
        }
        if upper.contains("PRIVATE KEY-----") {
            return true;
        }
        if has_credential_header(&upper) {
            return true;
        }
        if has_bearer_or_basic(text) {
            return true;
        }
        if text.contains("://") && has_url_credentials(text) {
            return true;
        }
        if has_known_token_or_jwt(text) {
            return true;
        }
        if has_cli_secret_flag(text) {
            return true;
        }
        has_secret_assignment(&upper)
    }

    fn append_bounded(&mut self, piece: &str, limits: &OutputLimits) {
        let max_bytes = limits.max_bytes_per_stream;
        if max_bytes == 0 {
            self.clipped = true;
            self.omitted_bytes = self.omitted_bytes.saturating_add(piece.len() as u64);
            return;
        }

        if !self.clipped && self.head.len() + piece.len() <= max_bytes {
            self.head.push_str(piece);
            return;
        }

        let (head_cap, tail_cap, use_marker) =
            budget_split(max_bytes, limits.head_bytes_per_stream);

        if !self.clipped {
            self.clipped = true;
            if !use_marker {
                self.tail = std::mem::take(&mut self.head);
            } else if self.head.len() > head_cap {
                let split = floor_char_boundary(&self.head, head_cap);
                let overflow = self.head.split_off(split);
                self.tail.push_str(&overflow);
            }
        }

        self.tail.push_str(piece);
        if self.tail.len() > tail_cap {
            let excess = self.tail.len() - tail_cap;
            let drop_to = ceil_char_boundary(&self.tail, excess);
            self.tail.drain(..drop_to);
            self.omitted_bytes = self.omitted_bytes.saturating_add(drop_to as u64);
        }
    }

    fn snapshot(&self, limits: &OutputLimits) -> StreamSnapshot {
        let text = if !self.clipped {
            self.head.clone()
        } else {
            let (_, _, use_marker) =
                budget_split(limits.max_bytes_per_stream, limits.head_bytes_per_stream);
            if use_marker {
                let mut combined =
                    String::with_capacity(self.head.len() + OMIT_MARKER.len() + self.tail.len());
                combined.push_str(&self.head);
                combined.push_str(OMIT_MARKER);
                combined.push_str(&self.tail);
                combined
            } else {
                self.tail.clone()
            }
        };
        let retained_bytes = text.len();
        StreamSnapshot {
            text,
            total_bytes_observed: self.total_bytes_observed,
            retained_bytes,
            omitted_bytes: self.omitted_bytes,
            clipped: self.clipped,
            redacted_lines: self.redacted_lines,
        }
    }
}

fn budget_split(max_bytes: usize, requested_head: usize) -> (usize, usize, bool) {
    if max_bytes <= OMIT_MARKER.len() {
        return (0, max_bytes, false);
    }
    let available = max_bytes - OMIT_MARKER.len();
    let head_cap = if requested_head >= available {
        available / 2
    } else {
        requested_head
    };
    let tail_cap = available - head_cap;
    (head_cap, tail_cap, true)
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index < s.len() && !s.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn has_url_credentials(line: &str) -> bool {
    let mut rest = line;
    while let Some(idx) = rest.find("://") {
        let scheme_part = &rest[..idx];
        let scheme_start = scheme_part
            .rfind(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.'))
            .map_or(0, |p| {
                p + scheme_part[p..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8)
            });
        let scheme = &scheme_part[scheme_start..];
        let after = &rest[idx + 3..];
        let authority = after
            .split(['/', '?', '#', ' ', '\t', '"', '\''])
            .next()
            .unwrap_or_default();
        if !scheme.is_empty()
            && let Some((userinfo, host)) = authority.split_once('@')
            && !userinfo.is_empty()
            && !host.is_empty()
        {
            return true;
        }
        rest = after;
    }
    false
}

fn has_credential_header(upper: &str) -> bool {
    const HEADERS: [&str; 5] = [
        "AUTHORIZATION",
        "PROXY-AUTHORIZATION",
        "COOKIE",
        "SET-COOKIE",
        "X-API-KEY",
    ];
    for (idx, ch) in upper.char_indices() {
        if ch != ':' {
            continue;
        }
        let lhs = upper[..idx].trim_end();
        let start = lhs
            .rfind(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
            .map_or(0, |p| p + lhs[p..].chars().next().map_or(1, char::len_utf8));
        let header = &lhs[start..];
        if HEADERS.contains(&header) {
            return true;
        }
    }
    false
}

fn decode_basic_credentials(payload: &str) -> bool {
    let bytes = payload.as_bytes();
    if bytes.len() < 4 {
        return false;
    }
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 || (pad > 0 && !bytes.len().is_multiple_of(4)) {
        return false;
    }
    let data = &bytes[..bytes.len() - pad];
    if data.len() % 4 == 1 {
        return false;
    }
    let mut out = Vec::with_capacity((data.len() * 3) / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return false,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    if bits > 0 && (acc & ((1 << bits) - 1)) != 0 {
        return false;
    }
    String::from_utf8(out)
        .is_ok_and(|pair| pair.contains(':') && !pair.chars().any(char::is_control))
}

fn has_bearer_or_basic(text: &str) -> bool {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < bytes.len() {
        if !is_word(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word(bytes[i]) {
            i += 1;
        }
        let word = &text[start..i];
        let is_bearer = word.eq_ignore_ascii_case("bearer");
        let is_basic = !is_bearer && word.eq_ignore_ascii_case("basic");
        if !is_bearer && !is_basic {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        if j == i {
            continue;
        }
        if is_bearer {
            let mut k = j;
            while k < bytes.len()
                && (bytes[k].is_ascii_alphanumeric()
                    || matches!(bytes[k], b'_' | b'+' | b'/' | b'=' | b'-'))
            {
                k += 1;
            }
            if k - j >= 8 {
                return true;
            }
        } else {
            let mut k = j;
            while k < bytes.len()
                && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'+' | b'/'))
            {
                k += 1;
            }
            let mut eqs = 0;
            while k < bytes.len() && bytes[k] == b'=' && eqs < 2 {
                k += 1;
                eqs += 1;
            }
            if decode_basic_credentials(&text[j..k]) {
                return true;
            }
        }
    }
    false
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix))
        .then(|| &s[prefix.len()..])
}

fn has_known_token_or_jwt(line: &str) -> bool {
    for chunk in line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.')) {
        let trimmed = chunk.trim_matches('.');
        let mut parts = trimmed.split('.');
        if let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && h.len() > 3
            && h[..3].eq_ignore_ascii_case("eyj")
            && p.len() > 3
            && p[..3].eq_ignore_ascii_case("eyj")
            && !s.is_empty()
        {
            return true;
        }
    }

    for chunk in line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | ':')) {
        if let Some((id, secret)) = chunk.split_once(':')
            && (8..=12).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_digit())
            && secret.len() >= 30
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return true;
        }
    }

    for token in line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-')) {
        let matched = strip_prefix_ascii_ci(token, "sk-").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "sk_live_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "sk_test_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "rk_live_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "rk_test_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "github_pat_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "ghp_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "gho_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "ghu_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "ghs_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "ghr_").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "xoxb-").is_some_and(|t| t.len() >= 6)
            || strip_prefix_ascii_ci(token, "xoxa-").is_some_and(|t| t.len() >= 6)
            || strip_prefix_ascii_ci(token, "xoxp-").is_some_and(|t| t.len() >= 6)
            || strip_prefix_ascii_ci(token, "xoxr-").is_some_and(|t| t.len() >= 6)
            || strip_prefix_ascii_ci(token, "xoxs-").is_some_and(|t| t.len() >= 6)
            || strip_prefix_ascii_ci(token, "glpat-").is_some_and(|t| t.len() >= 8)
            || strip_prefix_ascii_ci(token, "akia")
                .or_else(|| strip_prefix_ascii_ci(token, "asia"))
                .is_some_and(|t| t.len() == 16 && t.bytes().all(|b| b.is_ascii_alphanumeric()))
            || strip_prefix_ascii_ci(token, "aiza").is_some_and(|t| t.len() == 35);
        if matched {
            return true;
        }
    }
    false
}

fn has_cli_secret_flag(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    for (i, raw) in words.iter().enumerate() {
        let w = raw.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']'));
        if i + 1 < words.len()
            && [
                "--password",
                "--token",
                "--secret",
                "--api-key",
                "--api_key",
                "--apikey",
            ]
            .iter()
            .any(|flag| w.eq_ignore_ascii_case(flag))
        {
            return true;
        }
        if i + 2 < words.len()
            && (w.eq_ignore_ascii_case("password") || w.eq_ignore_ascii_case("passcode"))
            && words[i + 1].eq_ignore_ascii_case("is")
        {
            return true;
        }
        if i + 3 < words.len()
            && w.eq_ignore_ascii_case("api")
            && words[i + 1].eq_ignore_ascii_case("key")
            && words[i + 2].eq_ignore_ascii_case("is")
        {
            return true;
        }
    }
    false
}

fn is_token_key(key_token: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = key_token[start..].find("TOKEN") {
        let after = &key_token[start + rel + 5..];
        if after.is_empty()
            || (after.len() > 1 && matches!(after.as_bytes()[0], b'_' | b'-'))
            || after == "VALUE"
            || after == "ID"
            || after.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        start += rel + 5;
    }
    false
}

fn has_secret_assignment(upper: &str) -> bool {
    const MARKERS: [&str; 19] = [
        "SECRET",
        "API_KEY",
        "API-KEY",
        "APIKEY",
        "PASSWORD",
        "PASSWD",
        "PWD",
        "ACCESS_KEY",
        "ACCESS-KEY",
        "ACCESSKEY",
        "PRIVATE_KEY",
        "PRIVATE-KEY",
        "PRIVATEKEY",
        "CLIENT_SECRET",
        "CLIENT-SECRET",
        "CLIENTSECRET",
        "SESSION_ID",
        "SESSION-ID",
        "SESSIONID",
    ];
    for (idx, ch) in upper.char_indices() {
        if ch != '=' && ch != ':' {
            continue;
        }
        let rhs = upper[idx + 1..].trim();
        if rhs.is_empty() {
            continue;
        }
        let lhs = upper[..idx].trim_end().trim_end_matches(['"', '\'']);
        let key_start = lhs
            .rfind(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
            .map_or(0, |p| p + lhs[p..].chars().next().map_or(1, char::len_utf8));
        let key_token = &lhs[key_start..];
        if MARKERS.iter().any(|m| key_token.contains(m)) || is_token_key(key_token) {
            return true;
        }
        if key_start > 0 {
            let before = lhs[..key_start].trim_end();
            let prev_start = before
                .rfind(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
                .map_or(0, |p| {
                    p + before[p..].chars().next().map_or(1, char::len_utf8)
                });
            let prev_token = &before[prev_start..];
            if matches!(
                (prev_token, key_token),
                ("API" | "ACCESS" | "PRIVATE", "KEY") | ("CLIENT", "SECRET") | ("SESSION", "ID")
            ) {
                return true;
            }
        }
    }
    false
}

/// Combined stdout/stderr bounded capture buffer and incremental chunk ring.
#[derive(Debug)]
pub struct BoundedOutputBuffer {
    limits: OutputLimits,
    stdout: StreamBuffer,
    stderr: StreamBuffer,
    chunks: VecDeque<OutputChunk>,
    next_seq: u64,
    dropped_chunks: u64,
    is_eof: bool,
    last_stream: Option<OutputStream>,
}

impl BoundedOutputBuffer {
    pub fn new(limits: OutputLimits) -> Self {
        Self {
            limits,
            stdout: StreamBuffer::new(),
            stderr: StreamBuffer::new(),
            chunks: VecDeque::new(),
            next_seq: 0,
            dropped_chunks: 0,
            is_eof: false,
            last_stream: None,
        }
    }

    pub fn push(&mut self, stream: OutputStream, bytes: &[u8], elapsed: Duration) {
        if bytes.is_empty() {
            return;
        }
        self.last_stream = Some(stream);
        let emitted = match stream {
            OutputStream::Stdout => self.stdout.push_raw(bytes, &self.limits),
            OutputStream::Stderr => self.stderr.push_raw(bytes, &self.limits),
        };
        for text in emitted {
            self.record_chunk(stream, text, elapsed);
        }
    }

    pub fn finish(&mut self, elapsed: Duration) {
        if self.is_eof {
            return;
        }
        let out_tail = self.stdout.finish(&self.limits);
        for text in out_tail {
            self.record_chunk(OutputStream::Stdout, text, elapsed);
        }
        let err_tail = self.stderr.finish(&self.limits);
        for text in err_tail {
            self.record_chunk(OutputStream::Stderr, text, elapsed);
        }
        self.is_eof = true;
    }

    fn record_chunk(&mut self, stream: OutputStream, text: String, elapsed: Duration) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.limits.max_chunk_history == 0 {
            self.dropped_chunks = self.dropped_chunks.saturating_add(1);
            return;
        }
        if self.chunks.len() >= self.limits.max_chunk_history {
            self.chunks.pop_front();
            self.dropped_chunks = self.dropped_chunks.saturating_add(1);
        }
        self.chunks.push_back(OutputChunk {
            seq,
            stream,
            text,
            elapsed,
        });
    }

    pub fn read_output(&self, cursor: u64) -> OutputRead {
        let earliest = self.chunks.front().map_or(self.next_seq, |c| c.seq);
        let dropped_before_cursor = earliest.saturating_sub(cursor);
        let chunks = self
            .chunks
            .iter()
            .filter(|c| c.seq >= cursor)
            .cloned()
            .collect();
        OutputRead {
            chunks,
            next_cursor: self.next_seq,
            dropped_before_cursor,
            is_eof: self.is_eof,
        }
    }

    pub fn snapshot(&self) -> OutputSnapshot {
        let stdout = self.stdout.snapshot(&self.limits);
        let stderr = self.stderr.snapshot(&self.limits);
        let combined = match (stdout.text.is_empty(), stderr.text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout.text.clone(),
            (true, false) => stderr.text.clone(),
            (false, false) => {
                let sep = if stdout.text.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                format!("{}{sep}{}", stdout.text, stderr.text)
            }
        };
        OutputSnapshot {
            stdout,
            stderr,
            combined,
            dropped_chunks: self.dropped_chunks,
            is_eof: self.is_eof,
        }
    }

    pub fn tail_lines(&self) -> Vec<String> {
        let max_lines = self.limits.summary_tail_lines;
        if max_lines == 0 {
            return Vec::new();
        }
        let snap = self.snapshot();
        let ordered: [&str; 2] = match self.last_stream {
            Some(OutputStream::Stderr) => [&snap.stdout.text, &snap.stderr.text],
            _ => [&snap.stderr.text, &snap.stdout.text],
        };
        let mut lines: Vec<String> = ordered
            .into_iter()
            .flat_map(|text| text.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if lines.len() > max_lines {
            lines.drain(..lines.len() - max_lines);
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_split_ansi_csi_osc_and_bidi_across_chunks() {
        let mut buf = BoundedOutputBuffer::new(OutputLimits::default());
        let d = Duration::from_millis(1);
        buf.push(OutputStream::Stdout, b"\x1b[3", d);
        buf.push(OutputStream::Stdout, b"2mhello\x1b[0m", d);
        buf.push(OutputStream::Stdout, b"\x1b]0;win title\x07", d);
        buf.push(OutputStream::Stdout, " \u{202e}world\r\n".as_bytes(), d);
        buf.finish(d);

        let snap = buf.snapshot();
        assert_eq!(snap.stdout.text, "hello world\n");
        assert!(!snap.stdout.text.contains('\x1b'));
        assert!(!snap.stdout.text.contains('\u{202e}'));
    }

    #[test]
    fn preserves_split_utf8_codepoints_and_char_boundaries_under_clipping() {
        let limits = OutputLimits {
            max_bytes_per_stream: 120,
            head_bytes_per_stream: 30,
            max_line_bytes: 256,
            max_chunk_history: 4,
            ..OutputLimits::default()
        };
        let mut buf = BoundedOutputBuffer::new(limits.clone());
        let d = Duration::from_millis(5);
        // Split a 2-byte UTF-8 sequence for 'é' across pushes.
        let bytes = "héllo\n".as_bytes();
        buf.push(OutputStream::Stdout, &bytes[..2], d);
        buf.push(OutputStream::Stdout, &bytes[2..], d);
        for i in 0..20 {
            let line = format!("row-{i}-éééé\n");
            buf.push(OutputStream::Stdout, line.as_bytes(), d);
        }
        buf.finish(d);

        let snap = buf.snapshot();
        assert!(snap.stdout.clipped);
        assert!(snap.stdout.retained_bytes <= limits.max_bytes_per_stream);
        assert_eq!(snap.stdout.retained_bytes, snap.stdout.text.len());
        assert!(snap.stdout.text.starts_with("héllo\n"));
        assert!(snap.stdout.text.contains("row-19-éééé"));
        assert!(snap.stdout.omitted_bytes > 0);

        let read = buf.read_output(0);
        assert!(read.is_eof);
        assert_eq!(read.chunks.len(), 4);
        assert_eq!(read.dropped_before_cursor, snap.dropped_chunks);
        assert_eq!(read.dropped_before_cursor, 17);
        assert!(buf.read_output(read.next_cursor).chunks.is_empty());
    }

    #[test]
    fn redacts_secrets_and_private_key_blocks_before_clipping() {
        let mut buf = BoundedOutputBuffer::new(OutputLimits::default());
        let d = Duration::from_millis(1);
        buf.push(OutputStream::Stdout, b"normal line\n", d);
        buf.push(OutputStream::Stdout, b"API_KEY=synth_secret_123\n", d);
        buf.push(
            OutputStream::Stdout,
            b"Authorization: Bearer synth_bearer_456\n",
            d,
        );
        buf.push(
            OutputStream::Stdout,
            b"https://demo:pass999@example.invalid/repo\n",
            d,
        );
        buf.push(
            OutputStream::Stdout,
            b"-----BEGIN PRIVATE KEY-----\nabcdef123456\n-----END PRIVATE KEY-----\n",
            d,
        );
        buf.push(OutputStream::Stdout, b"token=ghp_1234567890abcdef\n", d);
        buf.push(OutputStream::Stdout, b"done\n", d);
        buf.finish(d);

        let snap = buf.snapshot();
        assert_eq!(snap.stdout.redacted_lines, 7);
        for forbidden in [
            "synth_secret_123",
            "synth_bearer_456",
            "pass999",
            "abcdef123456",
            "ghp_1234567890abcdef",
        ] {
            assert!(!snap.combined.contains(forbidden), "leaked {forbidden}");
        }
        assert!(snap.stdout.text.contains("normal line"));
        assert!(snap.stdout.text.contains("done"));
        assert!(snap.stdout.text.contains("[sensitive output hidden]"));
    }

    #[test]
    fn redacts_extended_secret_families_without_false_positives() {
        let mut buf = BoundedOutputBuffer::new(OutputLimits::default());
        let d = Duration::from_millis(1);
        let secrets = [
            "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig_123456\n",
            "eyJexample.eyJexample.signature\n",
            "Basic dGVzdDphYmNk\n",
            "Basic dGVz\u{200b}dDphYmNk.\n",
            "Cookie: session=abc123\n",
            "Set-Cookie: sid=xyz789\n",
            "X-API-Key: synthetic-key-value\n",
            "Proxy-Authorization: Basic YWJjOmRlZg==\n",
            "Bearer standalone_bearer_999\n",
            "xoxb-1234567890-abcdef\n",
            "Xoxs-abcdef\n",
            "glpat-1234567890abcdef\n",
            "sk_live_1234567890abcdef\n",
            "rk_test_1234567890abcdef\n",
            "AIzaSyA0123456789abcdefGHIJKLMNOPQRSTUV\n",
            "ASIA0123456789ABCDEF\n",
            "123456789:abcdefghijklmnopqrstuvwxyz123456789\n",
            "https://token_only_user@example.invalid/repo\n",
            "tool --token synthetic_cli_token\n",
            "tool --password synthetic_cli_pass\n",
            "tool --secret synthetic_cli_secret\n",
            "AP\u{200b}I_\u{feff}KEY=hidden_zero_width\n",
        ];
        for s in secrets {
            buf.push(OutputStream::Stdout, s.as_bytes(), d);
        }
        let safe = [
            "max_tokens=128\n",
            "input_tokens: 97, output_tokens: 6\n",
            "Explain tokenization: give examples\n",
            "Set up a basic configuration.\n",
            "How does basic authentication work?\n",
            "https://example.com/help\n",
        ];
        for line in safe {
            buf.push(OutputStream::Stdout, line.as_bytes(), d);
        }
        buf.finish(d);

        let snap = buf.snapshot();
        assert_eq!(snap.stdout.redacted_lines, secrets.len() as u64);
        assert!(snap.stdout.text.contains("[sensitive output hidden]"));
        assert!(!snap.stdout.text.contains("[redacted sensitive line]"));
        for line in safe {
            assert!(
                snap.stdout.text.contains(line.trim()),
                "falsely redacted safe line: {line}"
            );
        }
        for leaked in [
            "eyJhbGciOiJIUzI1NiJ9",
            "dGVzdDphYmNk",
            "synthetic-key-value",
            "standalone_bearer_999",
            "xoxb-1234567890",
            "glpat-1234567890",
            "sk_live_1234567890",
            "rk_test_1234567890",
            "AIzaSyA0123456789",
            "ASIA0123456789ABCDEF",
            "token_only_user",
            "synthetic_cli_token",
            "synthetic_cli_pass",
            "synthetic_cli_secret",
            "hidden_zero_width",
        ] {
            assert!(!snap.stdout.text.contains(leaked), "leaked {leaked}");
        }
    }

    #[test]
    fn omits_oversized_lines_and_keeps_tail_summary_bounded() {
        let limits = OutputLimits {
            max_line_bytes: 32,
            summary_tail_lines: 2,
            ..OutputLimits::default()
        };
        let mut buf = BoundedOutputBuffer::new(limits);
        let d = Duration::from_millis(1);
        buf.push(OutputStream::Stdout, b"first\n", d);
        buf.push(OutputStream::Stdout, "X".repeat(64).as_bytes(), d);
        buf.push(OutputStream::Stdout, b"\nsecond\nthird\n", d);
        buf.finish(d);

        let snap = buf.snapshot();
        assert!(snap.stdout.text.contains(LONG_LINE_PLACEHOLDER));
        assert!(!snap.stdout.text.contains("XXXXXXXX"));
        assert_eq!(buf.tail_lines(), vec!["second", "third"]);
    }
}
