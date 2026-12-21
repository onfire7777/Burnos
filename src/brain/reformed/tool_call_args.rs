//! Tool-call argument normalization and repair.
//!
//! Some OpenAI-compatible providers stream or return malformed argument JSON
//! (`None`, trailing commas, truncated closing delimiters, or object-valued
//! `arguments`). The runtime stores arguments as a JSON string, so normalize
//! provider output at the boundary before execution.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolArgumentRepair {
    Unchanged,
    Repaired,
    EmptyInput,
    ReplacedWithEmptyObject,
}

pub fn arguments_value_to_string(value: Option<&Value>) -> (String, ToolArgumentRepair) {
    match value {
        None | Some(Value::Null) => ("{}".to_string(), ToolArgumentRepair::EmptyInput),
        Some(Value::String(raw)) => repair_tool_call_arguments(raw),
        Some(value) => (
            serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()),
            ToolArgumentRepair::Repaired,
        ),
    }
}

pub fn repair_tool_call_arguments(raw: &str) -> (String, ToolArgumentRepair) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("{}".to_string(), ToolArgumentRepair::EmptyInput);
    }
    if trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.eq_ignore_ascii_case("undefined")
    {
        return ("{}".to_string(), ToolArgumentRepair::EmptyInput);
    }

    // Valid arguments are kept as the model wrote them, as upstream does:
    // re-serialising would sort their keys and turn integers past 64 bits
    // into floats.
    if serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok() {
        return (raw.to_string(), ToolArgumentRepair::Unchanged);
    }

    if let Some(canonical) = parse_with_escaped_controls(trimmed) {
        return (canonical, ToolArgumentRepair::Repaired);
    }

    let candidate = repair_tokens(trimmed, true);
    let balanced = balance_json_delimiters(&candidate);
    // Removing an unmatched closer can expose a trailing comma. Never join fragments into None.
    let candidate = repair_tokens(&balanced, false);
    if let Some(canonical) =
        parse_canonical_json(&candidate).or_else(|| parse_with_escaped_controls(&candidate))
    {
        return (canonical, ToolArgumentRepair::Repaired);
    }

    (
        "{}".to_string(),
        ToolArgumentRepair::ReplacedWithEmptyObject,
    )
}

fn parse_canonical_json(raw: &str) -> Option<String> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| serde_json::to_string(&value).ok())
}

fn repair_tokens(raw: &str, replace_none: bool) -> String {
    let word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    let mut out = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => in_string = !in_string,
            '\\' if in_string => {
                out.push(ch);
                out.extend(chars.next());
                continue;
            }
            'N' if !in_string && replace_none && !out.as_bytes().last().is_some_and(word) => {
                if let Some(rest) = chars.as_str().strip_prefix("one") {
                    if !rest.as_bytes().first().is_some_and(word) {
                        out.push_str("null");
                        chars = rest.chars();
                        continue;
                    }
                }
            }
            ',' if !in_string => {
                let rest = chars.as_str().trim_start();
                if rest.is_empty() || rest.starts_with(['}', ']']) {
                    continue;
                }
            }
            _ => {}
        }
        out.push(ch);
    }
    out
}

fn balance_json_delimiters(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escape = false;

    for ch in raw.chars() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            '{' => {
                stack.push('}');
                out.push(ch);
            }
            '[' => {
                stack.push(']');
                out.push(ch);
            }
            '}' | ']' => {
                if stack.last() == Some(&ch) {
                    stack.pop();
                    out.push(ch);
                }
            }
            _ => out.push(ch),
        }
    }

    if in_string {
        return raw.to_string();
    }

    while let Some(close) = stack.pop() {
        out.push(close);
    }
    out
}

fn parse_with_escaped_controls(raw: &str) -> Option<String> {
    if !raw.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut escape = false;
    for ch in raw.chars() {
        if in_string {
            if escape {
                out.push(ch);
                escape = false;
                continue;
            }
            match ch {
                '\\' => {
                    out.push(ch);
                    escape = true;
                }
                '"' => {
                    out.push(ch);
                    in_string = false;
                }
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
                _ => out.push(ch),
            }
        } else {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
        }
    }
    if out == raw {
        return None;
    }
    parse_canonical_json(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parsed(raw: &str) -> Value {
        let (repaired, _) = repair_tool_call_arguments(raw);
        serde_json::from_str(&repaired).expect("valid repaired json")
    }

    #[test]
    fn empty_and_python_none_become_empty_object() {
        assert_eq!(repair_tool_call_arguments("").0, "{}");
        assert_eq!(repair_tool_call_arguments("  None  ").0, "{}");
        assert_eq!(repair_tool_call_arguments("null").0, "{}");
    }

    #[test]
    fn valid_json_is_canonicalized_without_semantic_change() {
        assert_eq!(
            parsed(r#"{"path": "/tmp/foo", "content": "hello"}"#),
            json!({"path": "/tmp/foo", "content": "hello"})
        );
    }

    #[test]
    fn valid_json_keeps_its_key_order_and_large_integers() {
        let raw = r#"{"zeta": 1, "alpha": 123456789012345678901234567890}"#;
        assert_eq!(
            repair_tool_call_arguments(raw),
            (raw.to_string(), ToolArgumentRepair::Unchanged)
        );
    }

    #[test]
    fn object_valued_arguments_are_serialized() {
        let (args, repair) = arguments_value_to_string(Some(&json!({"path": "README.md"})));
        assert_eq!(repair, ToolArgumentRepair::Repaired);
        assert_eq!(
            serde_json::from_str::<Value>(&args).unwrap(),
            json!({"path": "README.md"})
        );
    }

    #[test]
    fn string_valued_arguments_repair_nested_none_and_preserve_quoted_text() {
        let raw = concat!(
            r#"{"note":"None \"quoted\" \\folder"#,
            "\r\t\u{0001}",
            r#"","optional":None,}"#
        );
        let value = Value::String(raw.to_owned());
        let (arguments, repair) = arguments_value_to_string(Some(&value));

        assert_eq!(repair, ToolArgumentRepair::Repaired);
        assert_eq!(
            serde_json::from_str::<Value>(&arguments).unwrap(),
            json!({"note": "None \"quoted\" \\folder\r\t\u{0001}", "optional": null})
        );
    }

    #[test]
    fn only_standalone_none_outside_strings_is_replaced() {
        assert_eq!(
            repair_tokens(
                r#"["None,]", "quote\"None", None, None2, _None, xNone, None_, éNoneé,]"#,
                true
            ),
            r#"["None,]", "quote\"None", null, None2, _None, xNone, None_, énullé]"#
        );
        assert_eq!(parsed("[None,  , ]"), json!([null]));
        assert_eq!(
            repair_tool_call_arguments("[No}ne]").1,
            ToolArgumentRepair::ReplacedWithEmptyObject
        );
    }

    #[test]
    fn a_backslash_outside_a_string_escapes_nothing() {
        assert_eq!(repair_tokens("\\,", false), "\\");
    }

    #[test]
    fn trailing_commas_and_missing_closers_are_repaired() {
        assert_eq!(parsed(r#"{"key": "value",}"#), json!({"key": "value"}));
        assert_eq!(repair_tokens(r#"{"a": 1},"#, false), r#"{"a": 1}"#);
        assert_eq!(parsed(r#"{"a": [1, 2,]}"#), json!({"a": [1, 2]}));
        assert_eq!(parsed("[\n  None,\n  2,\n]"), json!([null, 2]));
        assert_eq!(
            parsed(r#"{"command": "ls -la", "timeout": 30"#),
            json!({"command": "ls -la", "timeout": 30})
        );
        assert_eq!(parsed(r#"{"items": [1, 2"#), json!({"items": [1, 2]}));
        assert_eq!(
            arguments_value_to_string(None),
            ("{}".to_string(), ToolArgumentRepair::EmptyInput)
        );
        assert_eq!(
            arguments_value_to_string(Some(&Value::Null)),
            ("{}".to_string(), ToolArgumentRepair::EmptyInput)
        );
    }

    #[test]
    fn extra_closers_are_removed() {
        assert_eq!(parsed(r#"{"key": "value"}}"#), json!({"key": "value"}));
        assert_eq!(parsed(r#"{"a": [1]]}"#), json!({"a": [1]}));
    }

    #[test]
    fn control_chars_inside_strings_are_escaped_to_wire_form() {
        let (out, repair) = repair_tool_call_arguments("{\"summary\": \"line one\nline two\"}");
        assert_eq!(repair, ToolArgumentRepair::Repaired);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({"summary": "line one\nline two"})
        );
    }

    #[test]
    fn hanging_colon_or_mid_string_truncation_falls_back_safely() {
        assert_eq!(
            parsed(r#"{"command": "ls -la /tmp", "timeout": 30, "background":"#),
            json!({})
        );
        assert_eq!(parsed(r#"{"truncated": "val"#), json!({}));
    }
}
