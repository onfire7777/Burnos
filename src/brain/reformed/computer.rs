//! Native subset of Reformed Agent's hermes-tools computer_use schema.
//! Indexes refer to the current BurnOS page. Reject coordinates and
//! passthrough calls. Only the desktop backend owns actual input.
use serde::Deserialize;

#[derive(Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Computer {
    Capture {
        #[serde(default)]
        mode: CaptureMode,
    },
    FocusApp {
        app: String,
        #[serde(default)]
        capture_after: bool,
    },
    CloseApp {
        app: String,
    },
    Click {
        element: usize,
        #[serde(default)]
        capture_after: bool,
    },
    Scroll {
        direction: Direction,
        #[serde(default)]
        capture_after: bool,
    },
    Key {
        keys: String,
        #[serde(default)]
        capture_after: bool,
    },
    Type {
        text: String,
        #[serde(default)]
        capture_after: bool,
    },
}
#[derive(Deserialize, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    #[default]
    Som,
}
#[derive(Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::Tool;
    #[test]
    fn one_native_operation_and_no_raw_driver_escape() {
        let value=Tool::parse(r#"{"name":"computer_use","arguments":{"action":"focus_app","app":"Discord","capture_after":true}}"#).unwrap();
        assert_eq!(
            value,
            Tool::ComputerUse(Computer::FocusApp {
                app: "Discord".into(),
                capture_after: true
            })
        );
        let close = Tool::parse(
            r#"{"name":"computer_use","arguments":{"action":"close_app","app":"Safari"}}"#,
        )
        .unwrap();
        assert_eq!(
            close,
            Tool::ComputerUse(Computer::CloseApp {
                app: "Safari".into(),
            })
        );
        for denied in [
            r#"{"action":"call_tool","tool":"launch_app"}"#,
            r#"{"action":"close_app","app":"Safari","force":true}"#,
            r#"{"action":"click","coordinate":[34,42]}"#,
            r#"{"action":"click","element":1,"coordinate":[34,42]}"#,
            r#"{"action":"capture","mode":"raw"}"#,
            r#"{"action":"scroll","direction":"up","amount":234}"#,
            r#"{"action":"key","keys":"tab","approval":true}"#,
        ] {
            assert!(
                Tool::parse(&format!(
                    r#"{{"name":"computer_use","arguments":{denied}}}"#
                ))
                .is_err()
            );
        }
    }
}
