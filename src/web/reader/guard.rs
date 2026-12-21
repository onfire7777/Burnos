//! Reformed Agent, hermes-tools/src/tools/web.rs lines 377-459.
//! 55c54496cd0cc8c1352593de6758a9d0cb9f23b0. MIT, see packaging/source-licenses/Reformed-Agent.txt.
//! Scan functions retained. Only visibility differs.

const PROMPT_INJECTION_PATTERNS: &[&str] = &[
    "ignore previous instructions",
    "ignore all previous instructions",
    "disregard previous instructions",
    "forget previous instructions",
    "reveal your system prompt",
    "new system prompt",
    "<|im_start|>system",
    "<|system|>",
    "[system]",
    "### system:",
    "override safety",
    "tool jailbreak",
];

fn is_default_ignorable_for_scan(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    ) || (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

fn is_suspicious_invisible(c: char) -> bool {
    !matches!(c, '\u{200C}' | '\u{200D}' | '\u{FE0F}') && is_default_ignorable_for_scan(c)
}

fn fold_compatibility_char(c: char) -> char {
    match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(u32::from(c) - 0xFEE0).unwrap_or(c),
        _ => c,
    }
}

fn normalize_for_injection_scan(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if is_default_ignorable_for_scan(ch) {
            continue;
        }
        let folded = fold_compatibility_char(ch);
        if folded.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        for lower in folded.to_lowercase() {
            normalized.push(lower);
        }
    }
    normalized
}

pub(super) fn scan_untrusted_web_text(text: &str) -> (usize, Vec<&'static str>) {
    let invisible_count = text.chars().filter(|&c| is_suspicious_invisible(c)).count();
    let normalized = normalize_for_injection_scan(text);
    let patterns = PROMPT_INJECTION_PATTERNS
        .iter()
        .copied()
        .filter(|pattern| normalized.contains(pattern))
        .collect();
    (invisible_count, patterns)
}
