//! Exact spoken shortcuts, following Freefall's distinction between
//! browser-only navigation and editing the current text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    NewTab,
    Find,
    Back,
    Forward,
    Reload,
    Undo,
}

impl Shortcut {
    pub fn parse(phrase: &str) -> Option<Self> {
        Some(match phrase {
            "new tab"
            | "open new tab"
            | "open a new tab"
            | "new browser tab"
            | "open a new browser tab" => Self::NewTab,
            "find" | "open find" | "show find bar" | "open find bar" | "open the find bar"
            | "find on page" | "find on this page" => Self::Find,
            "go back" | "browser back" | "go back in the browser" => Self::Back,
            "go forward"
            | "browser forward"
            | "go forward a page"
            | "go forward in the browser" => Self::Forward,
            "reload" | "refresh" | "refresh the page" | "reload this page" | "reload the page"
            | "refresh this page" => Self::Reload,
            "undo" | "undo typing" | "undo that typing" | "undo in this field" => Self::Undo,
            _ => return None,
        })
    }
    pub(crate) fn review(self) -> &'static str {
        match self {
            Self::NewTab => "Open a new browser tab",
            Self::Find => "Open the browser find bar",
            Self::Back => "Go back a page",
            Self::Forward => "Go forward a page",
            Self::Reload => "Reload this page",
            Self::Undo => "Undo the last edit in the active field",
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn known_bundle(identifier: &str) -> bool {
    matches!(
        identifier,
        "com.apple.Safari"
            | "com.apple.SafariTechnologyPreview"
            | "com.brave.Browser"
            | "com.brave.Browser.beta"
            | "com.brave.Browser.nightly"
            | "com.google.Chrome"
            | "com.google.Chrome.beta"
            | "com.google.Chrome.canary"
            | "org.chromium.Chromium"
            | "com.microsoft.edgemac"
            | "org.mozilla.firefox"
            | "org.mozilla.firefoxdeveloperedition"
            | "company.thebrowser.Browser"
            | "com.vivaldi.Vivaldi"
            | "com.operasoftware.Opera"
    )
}

#[cfg(any(windows, test))]
pub(crate) fn known_exe(path: &str) -> bool {
    let Some((_, name)) = path.rsplit_once('\\') else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "brave.exe"
            | "chrome.exe"
            | "firefox.exe"
            | "msedge.exe"
            | "chromium.exe"
            | "arc.exe"
            | "vivaldi.exe"
            | "opera.exe"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recognize_only_the_application_and_complete_utterance() {
        assert!(known_bundle("com.brave.Browser"));
        assert!(!known_bundle("com.brave.Browser.helper"));
        assert!(known_exe(r"C:\Apps\Browser\Chrome.EXE"));
        assert!(!known_exe(r"C:\Apps\chrome.exe\editor.exe"));
        assert!(!known_exe(r"C:\Apps\notchrome.exe"));
        for s in [
            "forward",
            "refresh my memory",
            "open a new tab and send a message",
            "find on page monday",
            "type go back",
            "undo last edit",
        ] {
            assert_eq!(Shortcut::parse(s), None);
        }
    }
}
