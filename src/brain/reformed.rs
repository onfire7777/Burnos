//! Reformed Agent, revision 55c5449, MIT. See packaging/source-licenses/Reformed-Agent.txt.
//! tool_call_args.rs is unchanged. guard.rs is the configured error guard
//! from hermes-agent/src/agent_loop/runtime_state.rs with module visibility.
pub(crate) mod computer;
mod guard;
#[expect(
    clippy::collapsible_if,
    reason = "Keep the upstream Rust file byte-identical for updates."
)]
mod tool_call_args;

use super::{Result, Tool};
use serde::Deserialize;
use serde_json::Value;
use tool_call_args::{ToolArgumentRepair, arguments_value_to_string};
const INVALID: &str = "Invalid tool request. Nothing was run.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
    arguments: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Function {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    function: Named,
}

pub(super) fn is_call(answer: &str) -> bool {
    let s = answer.trim_start();
    s.starts_with(['{', '[']) || s.starts_with("```") || s.starts_with("<tool_call>")
}

pub(super) fn parse(raw: &str) -> Result<Tool> {
    let raw = raw.trim();
    if raw.len() > 16384 {
        return Err(INVALID.into());
    }
    let raw = if let Some(inner) = raw.strip_prefix("<tool_call>") {
        inner.strip_suffix("</tool_call>").ok_or(INVALID)?.trim()
    } else {
        raw
    };
    let raw = raw
        .strip_prefix("```json")
        .or_else(|| raw.strip_prefix("```"))
        .and_then(|v| v.strip_suffix("```"))
        .unwrap_or(raw)
        .trim();
    // One call per turn. Never discard trailing actions or accompanying text.
    let raw = if let Some(inner) = raw.strip_prefix('[') {
        inner.strip_suffix(']').ok_or(INVALID)?.trim()
    } else {
        raw
    };
    if let Ok(tool) = serde_json::from_str::<Tool>(raw) {
        return Ok(tool);
    }
    let call = if let Ok(f) = serde_json::from_str::<Function>(raw) {
        if f.kind != "function" || f.id.as_ref().is_some_and(|s| s.len() > 128) {
            return Err(INVALID.into());
        }
        f.function
    } else {
        serde_json::from_str::<Named>(raw).map_err(|_| INVALID)?
    };
    let (args, repair) = arguments_value_to_string(Some(&call.arguments));
    if matches!(
        repair,
        ToolArgumentRepair::ReplacedWithEmptyObject | ToolArgumentRepair::EmptyInput
    ) {
        return Err(INVALID.into());
    }
    let fixed = call.arguments.is_string() && repair != ToolArgumentRepair::Unchanged;
    let Value::Object(mut body) = serde_json::from_str(&args).map_err(|_| INVALID)? else {
        return Err(INVALID.into());
    };
    let alias = match call.name.trim() {
        "read_file" => "read",
        "write_file" => "write",
        "list_files" => "list",
        "search_files" => {
            if let Some(pattern) = body.remove("pattern")
                && body.insert("text".into(), pattern).is_some()
            {
                return Err(INVALID.into());
            }
            "find"
        }
        "delegate_task" => "delegate",
        "create_folder" => "mkdir",
        "todo_list" => "todo",
        "tool_search" => {
            body.entry("action")
                .or_insert_with(|| Value::String("search".into()));
            "tool_catalog"
        }
        "tool_describe" => {
            body.entry("action")
                .or_insert_with(|| Value::String("describe".into()));
            "tool_catalog"
        }
        "skills_list" => {
            body.entry("action")
                .or_insert_with(|| Value::String("skills".into()));
            "tool_catalog"
        }
        "open_application" | "launch_app" => "open_app",
        "close_application" | "quit_app" | "kill_app" => "close_app",
        "approval_status" => {
            body.entry("action")
                .or_insert_with(|| Value::String("approval_status".into()));
            "settings"
        }
        "set_approval" => {
            body.entry("action")
                .or_insert_with(|| Value::String("set_approval".into()));
            "settings"
        }
        "search_x" | "twitter_search" => "x_search",
        "video_summary" | "analyze_video" | "watch_video" => "video",
        "send_message" | "channel_gateway" | "messaging" => "gateway",
        "scheduler" | "reminder_schedule" | "recurring_task" => "schedule",
        "board_of_directors" | "convene_board" | "directors" => "board",
        "agent_team" | "voice_team" | "teams" => "team",
        "coordinator" | "paperclip_coord" => "paperclip",
        "update_check" | "self_update" | "updates" => "updater",
        "read_document" => "office_read",
        "search_documents" => "office_search",
        "edit_document" => "office_edit",
        "pdf_extract" => "pdf_sources",
        "vision_ocr" => "ocr",
        other => other,
    };
    if body
        .insert("tool".into(), Value::String(alias.to_owned()))
        .is_some()
    {
        return Err(INVALID.into());
    }
    let tool: Tool = serde_json::from_value(Value::Object(body)).map_err(|_| INVALID)?;
    // A repaired write, delegation or terminal call must be planned again.
    if fixed && !tool.read_only() {
        return Err(INVALID.into());
    }
    Ok(tool)
}

pub(super) fn stop_after_failures(errors: u8, failed: bool) -> bool {
    guard::should_trip_tool_loop_guard_with_config(errors.into(), 1, u32::from(failed), true, 2, 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hermes_envelopes_and_upstream_repairs_stay_scoped() -> Result<()> {
        let read = Tool::Read {
            path: "hello.md".into(),
        };
        for call in [
            r#"<tool_call>{"name":"read_file","arguments":{"path":"hello.md"}}</tool_call>"#,
            r#"[{"type":"function","function":{"name":"read_file","arguments":"{\"path\":\"hello.md\",}"}}]"#,
            r#"{"tool":"read","path":"hello.md"}"#,
        ] {
            assert_eq!(parse(call)?, read, "{call}")
        }
        for bad in [
            r#"{"name":"write_file","arguments":"{\"path\":\"one.txt\",\"content\":\"ok\","}"#,
            r#"{"name":"terminal","arguments":"{\"command\":\"ls\","}"#,
            r#"{"name":"read_file","arguments":{"tool":"terminal","command":"ls"}}"#,
            r#"[{"name":"read_file","arguments":{"path":"a"}},{"tool":"list","path":""}]"#,
            r#"OK! <tool_call>{"name":"read_file","arguments":{"path":"a"}}</tool_call>"#,
            r#"{"name":"delegate_task","arguments":{"goal":"list files","approve":true}}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}")
        }
        assert!(matches!(
            parse(r#"{"name":"terminal","arguments":{"command":"ls"}}"#)?,
            Tool::Terminal { .. }
        ));
        assert_eq!(
            parse(r#"{"name":"tool_search","arguments":{"query":"pdf"}}"#)?,
            Tool::ToolCatalog {
                action: "search".into(),
                query: Some("pdf".into()),
            }
        );
        assert_eq!(
            parse(r#"{"name":"skills_list","arguments":{}}"#)?,
            Tool::ToolCatalog {
                action: "skills".into(),
                query: None,
            }
        );
        assert_eq!(
            parse(r#"{"name":"read_document","arguments":{"path":"notes.md"}}"#)?,
            Tool::OfficeRead {
                path: "notes.md".into(),
            }
        );
        assert_eq!(
            parse(r#"{"name":"search_documents","arguments":{"query":"budget"}}"#)?,
            Tool::OfficeSearch {
                query: "budget".into(),
                path: None,
            }
        );
        assert_eq!(
            parse(r#"{"name":"launch_app","arguments":{"app":"Calculator"}}"#)?,
            Tool::OpenApp {
                app: "Calculator".into(),
            }
        );
        for alias in ["close_application", "quit_app", "kill_app"] {
            assert_eq!(
                parse(&format!(r#"{{"name":"{alias}","arguments":{{"app":"Safari"}}}}"#))?,
                Tool::CloseApp {
                    app: "Safari".into(),
                }
            );
        }
        assert_eq!(
            parse(r#"{"name":"approval_status","arguments":{}}"#)?,
            Tool::Settings {
                action: "approval_status".into(),
                value: None,
            }
        );
        assert_eq!(
            parse(r#"{"name":"set_approval","arguments":{"value":"auto"}}"#)?,
            Tool::Settings {
                action: "set_approval".into(),
                value: Some("auto".into()),
            }
        );
        assert_eq!(
            parse(r#"{"name":"search_x","arguments":{"query":"burnos"}}"#)?,
            Tool::XSearch {
                query: "burnos".into(),
                mode: None,
            }
        );
        assert_eq!(
            parse(r#"{"name":"video_summary","arguments":{"action":"summarize","target":"clip.mp4"}}"#)?,
            Tool::Video {
                action: "summarize".into(),
                target: Some("clip.mp4".into()),
            }
        );
        assert_eq!(
            parse(r#"{"name":"send_message","arguments":{"action":"send","channel":"slack","message":"hi"}}"#)?,
            Tool::Gateway {
                action: "send".into(),
                channel: Some("slack".into()),
                message: Some("hi".into()),
            }
        );
        assert_eq!(
            parse(r#"{"name":"scheduler","arguments":{"action":"list"}}"#)?,
            Tool::Schedule {
                action: "list".into(),
                spec: None,
            }
        );
        assert_eq!(
            parse(r#"{"name":"board_of_directors","arguments":{"action":"convene","topic":"hiring"}}"#)?,
            Tool::Board {
                action: "convene".into(),
                topic: Some("hiring".into()),
            }
        );
        assert_eq!(
            parse(r#"{"name":"agent_team","arguments":{"action":"create","name":"qa","goal":"verify"}}"#)?,
            Tool::Team {
                action: "create".into(),
                name: Some("qa".into()),
                goal: Some("verify".into()),
            }
        );
        assert_eq!(
            parse(r#"{"name":"paperclip_coord","arguments":{"action":"status"}}"#)?,
            Tool::Paperclip {
                action: "status".into(),
                goal: None,
            }
        );
        assert_eq!(
            parse(r#"{"name":"update_check","arguments":{"action":"check"}}"#)?,
            Tool::Updater {
                action: "check".into(),
            }
        );
        // Repaired non-read-only JSON stays rejected for new tools too.
        assert!(
            parse(r#"{"name":"quit_app","arguments":"{\"app\":\"Safari\",}"}"#).is_err()
        );
        assert_eq!(
            parse(r#"{"name":"web_search","arguments":{"query":"rust audio","engine":"google"}}"#)?,
            Tool::WebSearch {
                query: "rust audio".into(),
                engine: Some("google".into()),
            }
        );
        assert!(
            parse(r#"{"name":"edit_document","arguments":"{\"path\":\"a.md\",\"old\":\"x\",\"new\":\"y\","}"#)
                .is_err()
        );
        assert!(!stop_after_failures(1, true));
        assert!(stop_after_failures(2, true));
        assert!(!stop_after_failures(2, false));
        Ok(())
    }
}

// Reformed Agent 55c5449, MIT. Upstream context/refill_watch.rs and tests.
// The import points to the same formatter, extracted from summary_budget.rs.
pub(super) mod refill_watch;
/// `n` with a comma between each group of 3 digits.
pub(crate) fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}
