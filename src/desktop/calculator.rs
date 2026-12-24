//! A bounded transaction for a foreground calculator. The platform observes
//! a real display and invokes a specific accessible button at most once.
//! Neither keystrokes nor the clipboard are fallback transports.
use crate::Result;

pub(crate) const CHANGED: &str =
    "Calculator changed. I stopped. Check the display before asking again.";
pub(crate) const RESET: &str =
    "Start with Calculator showing zero and no pending expression. I left it unchanged.";
pub(crate) const UNVERIFIED: &str =
    "I couldn’t verify the Calculator display. Check it before trying again.";

#[derive(Clone, Debug)]
pub struct Step {
    pub(crate) pid: i32,
    pub(crate) id: u64,
    pub(crate) bind: bool,
    pub(crate) keys: String,
    pub(crate) key: Option<char>,
    pub(crate) entered: String,
    pub(crate) result: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// No mutation. A previously issued button hasn't updated the display.
    Waiting,
    /// One button dispatched. A new read must follow.
    Sent,
    /// A read-only check matched. No implication about other effects.
    Verified,
}

// Ignore directional formatting and valid US thousands grouping (e.g. 1,000)
// used by the macOS and Windows displays. Reject decimal commas (4,2),
// decimal points, exponents, unknown symbols and extra text.
fn canonical(text: &str) -> Option<String> {
    if text.len() > 128 {
        return None;
    }
    let mut raw = String::new();
    for c in text.chars() {
        match c {
            '0'..='9' | '+' | '-' | '*' | '/' | '=' | ',' => raw.push(c),
            '−' => raw.push('-'),
            '×' => raw.push('*'),
            '÷' => raw.push('/'),
            ' ' | '\u{00a0}' | '\u{202f}' | '\u{200e}' | '\u{200f}' | '\u{2066}'..='\u{2069}' => (),
            _ => return None,
        }
    }
    // Validate every comma strictly as a US thousands separator: 1..=3 digits
    // before the first comma of a number, and exactly 3 digits after each comma.
    let mut out = String::with_capacity(raw.len());
    let mut start = 0;
    let bytes = raw.as_bytes();
    while start < bytes.len() {
        if bytes[start].is_ascii_digit() || bytes[start] == b',' {
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b',') {
                end += 1;
            }
            let num = &raw[start..end];
            if num.contains(',') {
                let mut groups = num.split(',');
                let first = groups.next()?;
                if first.is_empty() || first.len() > 3 || first.starts_with('0') {
                    return None;
                }
                out.push_str(first);
                for g in groups {
                    if g.len() != 3 {
                        return None;
                    }
                    out.push_str(g);
                }
            } else {
                out.push_str(num);
            }
            start = end;
        } else {
            out.push(bytes[start] as char);
            start += 1;
        }
    }
    Some(out)
}

impl Step {
    fn mismatch(&self) -> Result<Progress> {
        if self.entered.is_empty() {
            Err(RESET.into())
        } else {
            Err(CHANGED.into())
        }
    }
    fn matched(&self) -> Progress {
        if self.key.is_some() {
            Progress::Sent
        } else {
            Progress::Verified
        }
    }
    // Public only to platform backends. "Sent" here means send exactly once
    // and return that status *only* if the native action acknowledged it.
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn mac(&self, display: &str) -> Result<Progress> {
        let actual = canonical(display).ok_or(UNVERIFIED)?;
        let input = self.entered.as_str();
        let wanted = self.result.map_or_else(
            || {
                if input.is_empty() {
                    "0".to_owned()
                } else {
                    input.into()
                }
            },
            |n| n.to_string(),
        );
        if actual == wanted {
            return Ok(self.matched());
        }
        if let Some(before) = input.get(..input.len().saturating_sub(1))
            && !input.is_empty()
            && actual == if before.is_empty() { "0" } else { before }
        {
            return Ok(Progress::Waiting);
        }
        self.mismatch()
    }
    #[cfg(any(test, windows))]
    pub(crate) fn windows(&self, display: &str, formula: &str) -> Result<Progress> {
        let value =
            canonical(display.strip_prefix("Display is").unwrap_or(display)).ok_or(UNVERIFIED)?;
        let formula = canonical(formula.strip_prefix("Expression is").unwrap_or(formula))
            .ok_or(UNVERIFIED)?;
        let matches = |entered: &str, result: Option<i64>| {
            if let Some(n) = result {
                return formula == entered && value == n.to_string();
            }
            if let Some(i) = entered.find(['+', '-', '*', '/']) {
                let right = &entered[i + 1..];
                formula == entered[..=i]
                    && value
                        == if right.is_empty() {
                            &entered[..i]
                        } else {
                            right
                        }
            } else {
                formula.is_empty() && value == if entered.is_empty() { "0" } else { entered }
            }
        };
        if matches(&self.entered, self.result) {
            return Ok(self.matched());
        }
        if !self.entered.is_empty() && matches(&self.entered[..self.entered.len() - 1], None) {
            return Ok(Progress::Waiting);
        }
        self.mismatch()
    }
}

impl super::Desktop {
    pub(crate) fn calculator(&mut self, step: &Step) -> Result<Progress> {
        if self.preview_only
            || step.pid <= 1
            || step.id == 0
            || (step.bind && (step.key.is_some() || !step.entered.is_empty()))
            || step.key.is_some_and(|k| !"0123456789+-*/=".contains(k))
            || step.keys.len() > 14
            || !step.keys.ends_with('=')
            || !step.keys.starts_with(&step.entered)
            || !step.keys.chars().all(|c| "0123456789+-*/=".contains(c))
            || (!step.bind
                && step.key
                    != step
                        .keys
                        .as_bytes()
                        .get(step.entered.len())
                        .copied()
                        .map(char::from))
            || step.entered.len() > 14
            || !step.entered.is_ascii()
        {
            return Err("No Calculator input sent.".into());
        }
        self.invalidate_list();
        self.backend.calculator(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stages_distinguish_a_slow_display_from_a_wrong_result() {
        let mut s = Step {
            pid: 251,
            id: 1,
            entered: String::new(),
            key: None,
            result: None,
            bind: true,
            keys: "23+19=".into(),
        };
        assert_eq!(s.mac("\u{200e}0").unwrap(), Progress::Verified);
        assert!(s.mac("99").is_err());
        assert!(s.windows("Display is 0", "Expression is 35 +").is_err());
        s.bind = false;
        for (before, key, result, formula) in [
            ("", '2', "0", ""),
            ("2", '3', "2", ""),
            ("23", '+', "23", ""),
            ("23+", '1', "23", "23 +"),
            ("23+1", '9', "1", "23 +"),
            ("23+19", '=', "19", "23 +"),
        ] {
            s.entered = before.into();
            s.key = Some(key);
            assert_eq!(
                s.mac(if before.is_empty() { "0" } else { before }).unwrap(),
                Progress::Sent
            );
            assert_eq!(s.windows(result, formula).unwrap(), Progress::Sent);
        }
        s.entered.push('=');
        s.key = None;
        s.result = Some(42);
        assert_eq!(s.mac("23+19").unwrap(), Progress::Waiting);
        assert_eq!(s.windows("19", "23+").unwrap(), Progress::Waiting);
        assert_eq!(s.mac("\u{200e}42").unwrap(), Progress::Verified);
        assert_eq!(
            s.windows("Display is 42", "Expression is 23 + 19 =")
                .unwrap(),
            Progress::Verified
        );
        assert!(
            s.windows("Display is 42", "Expression is 20 + 22 =")
                .is_err()
        );
        for wrong in ["41", "4.2", "42 or 0", "42.0", "4,2", "42\n", "4\u{0000}2"] {
            assert!(s.mac(wrong).is_err());
        }
    }

    #[test]
    fn h10_mac_calculator_accepts_us_thousands_separators_but_rejects_decimal_commas() {
        let step = Step {
            pid: 42,
            id: 1,
            bind: false,
            keys: "1000+250=".into(),
            key: Some('+'),
            entered: "1000".into(),
            result: None,
        };
        assert_eq!(step.mac("1,000").unwrap(), Progress::Sent);
        let done = Step {
            pid: 42,
            id: 1,
            bind: false,
            keys: "1000+250=".into(),
            key: None,
            entered: "1000+250=".into(),
            result: Some(1250),
        };
        assert_eq!(done.mac("1,250").unwrap(), Progress::Verified);
        assert!(done.mac("12,50").is_err());
        assert!(done.mac("1,25").is_err());
        assert!(done.mac("0,125").is_err());
    }
}
