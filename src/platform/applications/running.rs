//! A voice reference never authorizes a different process. The platform
//! revalidates the identity at dispatch and distinguishes delivery from exit.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    pub label: String,
    pub pid: i32,
    pub image: String,
    pub born: u64,
    #[cfg(windows)]
    pub window: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CloseSelection {
    Matched(Running),
    Ambiguous(Vec<Running>),
    NotRunning,
    StaleReference,
}

pub(crate) fn windows_exe_label(stem: &str) -> &str {
    match stem.to_ascii_lowercase().as_str() {
        "chrome" => "Google Chrome",
        "msedge" => "Microsoft Edge",
        "code" => "Visual Studio Code",
        "taskmgr" => "Task Manager",
        "calculatorapp" | "calc" => "Calculator",
        "explorer" => "File Explorer",
        "winword" => "Microsoft Word",
        "excel" => "Microsoft Excel",
        "powerpnt" => "Microsoft PowerPoint",
        "outlook" | "olk" => "Microsoft Outlook",
        "ms-teams" | "msteams" | "teams" => "Microsoft Teams",
        "notepad" => "Notepad",
        "mspaint" => "Paint",
        "systemsettings" => "System Settings",
        "windowsterminal" | "wt" => "Windows Terminal",
        "firefox" => "Firefox",
        "brave" => "Brave Browser",
        "slack" => "Slack",
        "discord" => "Discord",
        "spotify" => "Spotify",
        "zoom" => "Zoom",
        "vlc" => "VLC",
        "obs64" | "obs32" => "OBS Studio",
        "snippingtool" => "Snipping Tool",
        "microsoft.photos" | "photosapp" => "Photos",
        "devenv" => "Visual Studio",
        "idea64" => "IntelliJ IDEA",
        "sublime_text" => "Sublime Text",
        "telegram" => "Telegram",
        "whatsapp" => "WhatsApp",
        "acrobat" | "acrord32" => "Adobe Acrobat",
        _ => stem,
    }
}

fn image_leaf(image: &str) -> Option<&str> {
    image
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
}

fn push_unique(out: &mut Vec<String>, candidate: String) {
    if !candidate.is_empty() && !out.iter().any(|existing| existing == &candidate) {
        out.push(candidate);
    }
}

fn is_protected_app_name(key: &str) -> bool {
    matches!(
        key,
        "finder"
            | "dock"
            | "loginwindow"
            | "systemuiserver"
            | "controlcenter"
            | "notificationcenter"
            | "spotlight"
            | "explorer"
            | "fileexplorer"
            | "windowserver"
            | "shellexperiencehost"
            | "startmenuexperiencehost"
            | "searchhost"
            | "applicationframehost"
            | "dwm"
            | "csrss"
            | "winlogon"
            | "burnos"
            | "burnos2"
    )
}

impl Running {
    // Some Windows shell activations return only a process handle.
    // It suffices to constrain the existing read-only control probe, never
    // to identify a close target (can_close requires a creation time).
    #[cfg(any(windows, test))]
    pub(crate) fn inspection_only(pid: i32) -> Self {
        Self {
            pid,
            label: String::new(),
            image: String::new(),
            born: 0,
            #[cfg(windows)]
            window: 0,
        }
    }

    fn candidate_names(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(3);
        push_unique(&mut out, name(&self.label));
        if let Some(leaf) = image_leaf(&self.image) {
            let lower = leaf.to_ascii_lowercase();
            if lower.ends_with(".app") && leaf.len() > 4 {
                push_unique(&mut out, name(&leaf[..leaf.len() - 4]));
            } else if lower.ends_with(".exe") && leaf.len() > 4 {
                let stem = &leaf[..leaf.len() - 4];
                push_unique(&mut out, name(windows_exe_label(stem)));
                push_unique(&mut out, name(stem));
            }
        }
        out
    }

    fn logical_key(&self) -> String {
        let label = name(&self.label);
        if !label.is_empty() {
            return canonical(&label).to_owned();
        }
        self.candidate_names()
            .into_iter()
            .next()
            .map(|c| canonical(&c).to_owned())
            .unwrap_or_else(|| self.image.to_ascii_lowercase())
    }

    #[allow(dead_code)]
    pub(super) fn is_request_for(&self, wanted: &str, prior: Option<&Self>) -> bool {
        self.matches(wanted) && prior.is_none_or(|p| p == self)
    }

    pub fn matches(&self, wanted: &str) -> bool {
        let key = name(wanted);
        if key.is_empty() {
            return false;
        }
        let wanted_canon = canonical(&key);
        self.candidate_names()
            .into_iter()
            .any(|cand| cand == key || canonical(&cand) == wanted_canon)
    }

    pub(super) fn matches_phonetic(&self, wanted: &str) -> bool {
        let key = name(wanted);
        if key.len() < 4 {
            return false;
        }
        let wanted_sound = phonetic(&key);
        let canon_sound = phonetic(canonical(&key));
        self.candidate_names().into_iter().any(|cand| {
            let sound = phonetic(&cand);
            !sound.is_empty() && (sound == wanted_sound || sound == canon_sound)
        })
    }

    pub(super) fn matches_partial(&self, wanted: &str) -> bool {
        let key = name(wanted);
        if key.len() < 4 {
            return false;
        }
        self.candidate_names().into_iter().any(|cand| {
            cand.contains(&key)
                || (key.len() >= 5 && edit_distance_at_most_one(&cand, &key))
        })
    }

    pub fn review(&self) -> String {
        if cfg!(windows) {
            format!("Close the {} window? Check for unsaved work.", self.label)
        } else {
            format!(
                "Quit {} and close its windows? Check for unsaved work.",
                self.label
            )
        }
    }

    pub(super) fn can_close(&self) -> Result<()> {
        let mut protected = self.candidate_names().into_iter().any(|c| {
            is_protected_app_name(c.as_str()) || is_protected_app_name(canonical(&c))
        });
        if !protected && let Some(leaf) = image_leaf(&self.image) {
            let leaf_name = name(leaf);
            protected = is_protected_app_name(&leaf_name)
                || is_protected_app_name(canonical(&leaf_name));
        }
        if self.pid <= 1
            || self.pid as u32 == std::process::id()
            || self.image.is_empty()
            || self.born == 0
            || !safe(&self.label)
            || protected
        {
            return Err("I can't safely close that application.".into());
        }
        Ok(())
    }
}

/// Choose a running close target across all foreground and background apps.
/// Exact/alias/bundle-stem matches take priority over unique phonetic matches,
/// followed by unique substring/typo matches. Ambiguous distinct apps are
/// returned for disambiguation instead of guessing.
pub(super) fn select_close_target(
    wanted: &str,
    reference: Option<&Running>,
    front: Option<&Running>,
    running: &[Running],
) -> CloseSelection {
    if let Some(prior) = reference {
        return running
            .iter()
            .find(|app| *app == prior && app.matches(wanted))
            .cloned()
            .map_or(CloseSelection::StaleReference, CloseSelection::Matched);
    }
    let pick = |matches: Vec<&Running>| -> CloseSelection {
        let mut distinct: Vec<Running> = Vec::new();
        let mut keys: Vec<String> = Vec::new();
        for app in &matches {
            let key = app.logical_key();
            if let Some(pos) = keys.iter().position(|k| k == &key) {
                if front.is_some_and(|f| f == *app) {
                    distinct[pos] = (*app).clone();
                }
            } else {
                keys.push(key);
                distinct.push((*app).clone());
            }
        }
        match distinct.len() {
            0 => CloseSelection::NotRunning,
            1 => CloseSelection::Matched(distinct.swap_remove(0)),
            _ => CloseSelection::Ambiguous(distinct),
        }
    };
    for tier in [0u8, 1, 2] {
        let matches: Vec<&Running> = running
            .iter()
            .filter(|app| match tier {
                0 => app.matches(wanted),
                1 => app.matches_phonetic(wanted),
                _ => app.matches_partial(wanted),
            })
            .collect();
        if !matches.is_empty() {
            return pick(matches);
        }
    }
    CloseSelection::NotRunning
}

/// A launch callback may arrive before the foreground changes. Never
/// reactivate the app or follow whatever happens to be in front. Only a
/// fresh observation of the returned identity can settle a launch task.
pub(super) fn verify_launch(
    label: String,
    started: Option<Running>,
    stop: &AtomicBool,
    mut foreground: impl FnMut() -> Option<Running>,
    mut wait: impl FnMut(std::time::Duration),
) -> Result<Outcome> {
    let Some(expected) = started else {
        return Ok(Outcome::Unconfirmed(label, None));
    };
    let start = std::time::Instant::now();
    for delay in [0, 60, 200, 600, 1500] {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if delay > 0 {
            wait(std::time::Duration::from_millis(delay));
        }
        if stop.load(Ordering::Acquire)
            || start.elapsed() >= std::time::Duration::from_millis(2600)
        {
            break;
        }
        if let Some(front) = foreground()
            && front.pid == expected.pid
            && front.pid > 1
            && expected.born != 0
            && expected.born == front.born
            && (expected.image.is_empty() || expected.image == front.image)
            && front.matches(&label)
            && !stop.load(Ordering::Acquire)
        {
            return Ok(Outcome::Opened(label, Some(front)));
        }
    }
    Ok(Outcome::Unconfirmed(label, Some(expected.pid)))
}

pub(super) const CHANGED: &str = "The app changed. I didn't send a close request.";
pub(super) const UNCERTAIN: &str =
    "I asked the app to close, but couldn't confirm it. Check for a save prompt.";

pub(super) fn guarded_close(
    expected: &Running,
    actual: &Running,
    stop: &AtomicBool,
    send: impl FnOnce() -> Result<()>,
    mut gone: impl FnMut() -> bool,
) -> Result<Outcome> {
    expected.can_close()?;
    if expected != actual || stop.load(Ordering::Acquire) {
        return Err(CHANGED.into());
    }
    send()?;
    let started = std::time::Instant::now();
    loop {
        if gone() {
            return Ok(Outcome::Closed(expected.label.clone()));
        }
        if stop.load(Ordering::Acquire) || started.elapsed() >= std::time::Duration::from_secs(5) {
            return Err(UNCERTAIN.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(35));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launch_acceptance_does_not_imply_the_intended_app_has_focus() -> Result<()> {
        let app = Running {
            label: "Calculator".into(),
            image: "calc".into(),
            pid: 321,
            born: 2,
            #[cfg(windows)]
            window: 55,
        };
        let other = Running {
            pid: 58,
            label: "Chat".into(),
            ..app.clone()
        };
        let replaced = Running {
            born: 3,
            ..app.clone()
        };
        let stop = AtomicBool::new(false);
        let mut reads = 0;
        let late = verify_launch(
            "Calculator".into(),
            Some(app.clone()),
            &stop,
            || {
                reads += 1;
                Some(if reads < 3 {
                    other.clone()
                } else {
                    app.clone()
                })
            },
            |_| {},
        )?;
        assert!(matches!(late,Outcome::Opened(_,Some(r)) if r==app) && reads == 3);
        let mut reads = 0;
        let wrong = verify_launch(
            "Calculator".into(),
            Some(app.clone()),
            &stop,
            || {
                reads += 1;
                Some(replaced.clone())
            },
            |_| {},
        )?;
        assert!(matches!(wrong, Outcome::Unconfirmed(_, Some(321))) && reads == 5);
        let pid_only = verify_launch(
            "Calculator".into(),
            Some(Running::inspection_only(app.pid)),
            &stop,
            || Some(app.clone()),
            |_| {},
        )?;
        assert!(matches!(pid_only, Outcome::Unconfirmed(_, _)));
        let unbound = verify_launch(
            "Calculator".into(),
            None,
            &stop,
            || panic!("no process"),
            |_| {},
        )?;
        assert!(matches!(unbound, Outcome::Unconfirmed(_, None)));
        let stale = verify_launch(
            "Calculator".into(),
            Some(app.clone()),
            &stop,
            || {
                stop.store(true, Ordering::Release);
                Some(app.clone())
            },
            |_| panic!("stop takes priority"),
        )?;
        assert!(matches!(stale, Outcome::Unconfirmed(_, Some(321))));
        Ok(())
    }

    #[test]
    fn a_reused_pid_or_a_cancelled_turn_cannot_close_another_app() {
        let original = Running {
            label: "Editor".into(),
            pid: 42424,
            image: "Editor".into(),
            born: 18,
            #[cfg(windows)]
            window: 8,
        };
        let changed = Running {
            born: 19,
            ..original.clone()
        };
        assert!(original.is_request_for("Editor", Some(&original)));
        assert!(!changed.is_request_for("Editor", Some(&original)));
        assert!(Running::inspection_only(original.pid).can_close().is_err());
        let stop = AtomicBool::new(false);
        assert!(
            guarded_close(
                &original,
                &changed,
                &stop,
                || panic!("stale delivery"),
                || true
            )
            .is_err()
        );
        stop.store(true, Ordering::Release);
        assert!(
            guarded_close(
                &original,
                &original,
                &stop,
                || panic!("cancelled delivery"),
                || true
            )
            .is_err()
        );
        stop.store(false, Ordering::Release);
        let r = guarded_close(
            &original,
            &original,
            &stop,
            || {
                stop.store(true, Ordering::Release);
                Ok(())
            },
            || false,
        );
        assert!(matches!(r,Err(e) if e.to_string()==UNCERTAIN));
    }

    #[test]
    fn matches_bundle_stem_and_reverse_aliases_for_launch_and_close() -> Result<()> {
        // macOS VS Code often reports localizedName "Code" while bundleURL is Visual Studio Code.app.
        let vscode = Running {
            label: "Code".into(),
            pid: 510,
            image: "/Applications/Visual Studio Code.app".into(),
            born: 900,
            #[cfg(windows)]
            window: 11,
        };
        assert!(vscode.matches("Visual Studio Code"));
        assert!(vscode.matches("VS Code"));
        assert!(vscode.matches("Code"));

        // Reverse alias: running label "Excel" should match spoken "Microsoft Excel".
        let excel = Running {
            label: "Excel".into(),
            pid: 511,
            image: "/Applications/Microsoft Excel.app".into(),
            born: 901,
            #[cfg(windows)]
            window: 12,
        };
        assert!(excel.matches("Excel"));
        assert!(excel.matches("Microsoft Excel"));

        // Launch verification must succeed when localizedName differs from .app bundle stem.
        let stop = AtomicBool::new(false);
        let verified = verify_launch(
            "Visual Studio Code".into(),
            Some(vscode.clone()),
            &stop,
            || Some(vscode.clone()),
            |_| {},
        )?;
        assert!(matches!(verified, Outcome::Opened(ref label, Some(ref r)) if label == "Visual Studio Code" && r == &vscode));
        Ok(())
    }

    #[test]
    fn select_close_target_finds_background_apps_and_handles_edge_cases() {
        let mk = |label: &str, pid: i32, born: u64, image: &str| Running {
            label: label.into(),
            pid,
            image: image.into(),
            born,
            #[cfg(windows)]
            window: pid as usize,
        };
        let finder = mk("Finder", 10, 1, "/System/Library/CoreServices/Finder.app");
        let safari = mk(
            "Safari",
            20,
            2,
            "/System/Cryptexes/App/System/Applications/Safari.app",
        );
        let calc = mk("Calculator", 30, 3, "/System/Applications/Calculator.app");
        let grok = mk("Grok Bot", 40, 4, "/Applications/Grok Bot.app");
        let discord = mk("Discord", 50, 5, "/Applications/Discord.app");
        let discord_beta = mk("Discord Beta", 51, 6, "/Applications/Discord Beta.app");
        let chrome_bg = mk("Google Chrome", 60, 7, "/Applications/Google Chrome.app");
        let chrome_front = mk("Google Chrome", 61, 8, "/Applications/Google Chrome.app");
        let running = vec![
            finder.clone(),
            safari.clone(),
            calc.clone(),
            grok.clone(),
            discord.clone(),
            discord_beta.clone(),
            chrome_bg.clone(),
            chrome_front.clone(),
        ];

        // Background close succeeds even when Finder is frontmost.
        assert_eq!(
            select_close_target("Safari", None, Some(&finder), &running),
            CloseSelection::Matched(safari.clone())
        );
        assert_eq!(
            select_close_target("calc", None, Some(&finder), &running),
            CloseSelection::Matched(calc.clone())
        );

        // Phonetic close matches background Grok Bot.
        assert_eq!(
            select_close_target("Groc Bot", None, Some(&finder), &running),
            CloseSelection::Matched(grok.clone())
        );

        // Exact "Discord" wins over partial "Discord Beta".
        assert_eq!(
            select_close_target("Discord", None, Some(&finder), &running),
            CloseSelection::Matched(discord.clone())
        );

        // Ambiguous partial match ("Disco") returns both distinct apps.
        assert_eq!(
            select_close_target("Disco", None, Some(&finder), &running),
            CloseSelection::Ambiguous(vec![discord.clone(), discord_beta.clone()])
        );

        // Multiple instances of the same app prefer the frontmost one.
        assert_eq!(
            select_close_target("Chrome", None, Some(&chrome_front), &running),
            CloseSelection::Matched(chrome_front.clone())
        );
        // When another app is frontmost, picks the first running instance (Z-order).
        assert_eq!(
            select_close_target("Chrome", None, Some(&finder), &running),
            CloseSelection::Matched(chrome_bg.clone())
        );

        // Reference ("Close it") still finds background app after focus moved to Finder.
        assert_eq!(
            select_close_target("Safari", Some(&safari), Some(&finder), &running),
            CloseSelection::Matched(safari.clone())
        );
        // Stale reference (reused PID / different born timestamp) is rejected.
        let stale = Running {
            born: 999,
            ..safari.clone()
        };
        assert_eq!(
            select_close_target("Safari", Some(&stale), Some(&finder), &running),
            CloseSelection::StaleReference
        );

        // Absent app returns NotRunning.
        assert_eq!(
            select_close_target("Photoshop", None, Some(&finder), &running),
            CloseSelection::NotRunning
        );

        // Protected system apps and self PID are still blocked by can_close().
        assert!(finder.can_close().is_err());
        let own = mk("Notes", std::process::id() as i32, 99, "/System/Applications/Notes.app");
        assert!(own.can_close().is_err());
        let burnos = mk("BurnOS", 70, 10, "/Applications/BurnOS.app");
        assert!(burnos.can_close().is_err());
        assert!(safari.can_close().is_ok());
    }

    #[test]
    fn windows_exe_label_maps_common_apps_and_matches_by_exe_path() {
        for (stem, expected) in [
            ("winword", "Microsoft Word"),
            ("POWERPNT", "Microsoft PowerPoint"),
            ("excel", "Microsoft Excel"),
            ("olk", "Microsoft Outlook"),
            ("ms-teams", "Microsoft Teams"),
            ("notepad", "Notepad"),
            ("SystemSettings", "System Settings"),
            ("wt", "Windows Terminal"),
            ("obs64", "OBS Studio"),
            ("taskmgr", "Task Manager"),
        ] {
            assert_eq!(windows_exe_label(stem), expected, "{stem}");
        }
        let word = Running {
            label: "Microsoft Word".into(),
            pid: 900,
            image: r"C:\Program Files\Microsoft Office\root\Office16\WINWORD.EXE".into(),
            born: 1234,
            #[cfg(windows)]
            window: 77,
        };
        assert!(word.matches("Word"));
        assert!(word.matches("Microsoft Word"));
        assert!(word.matches("winword"));
    }

    #[test]
    fn can_close_blocks_localized_protected_apps_uwp_frame_host_and_burnos() {
        let mk = |label: &str, pid: i32, image: &str| Running {
            label: label.into(),
            pid,
            image: image.into(),
            born: 42,
            #[cfg(windows)]
            window: pid as usize,
        };
        for blocked in [
            // Non-English localized macOS system apps matched by .app bundle stem
            mk(
                "Kontrollzentrum",
                1001,
                "/System/Library/CoreServices/ControlCenter.app",
            ),
            mk(
                "Mitteilungszentrale",
                1002,
                "/System/Library/CoreServices/NotificationCenter.app",
            ),
            mk("Leiste", 1003, "/System/Library/CoreServices/Dock.app"),
            // Localized BurnOS label backed by BurnOS bundle or binary
            mk("Voice Assistant", 1004, "/Applications/BurnOS.app"),
            mk("Voice Assistant", 1005, "/Applications/BurnOS 2.app"),
            mk("Assistant", 1006, "/usr/local/bin/burnos"),
            // Windows UWP host and localized File Explorer
            mk(
                "ApplicationFrameHost",
                1007,
                r"C:\Windows\System32\ApplicationFrameHost.exe",
            ),
            mk(
                "Calculator Frame",
                1008,
                r"C:\Windows\System32\ApplicationFrameHost.exe",
            ),
            mk("Datei-Explorer", 1009, r"C:\Windows\explorer.exe"),
        ] {
            assert!(
                blocked.can_close().is_err(),
                "expected protected block for {blocked:?}"
            );
        }

        // Ordinary user apps remain closable.
        assert!(
            mk("Notizen", 1010, "/System/Applications/Notes.app")
                .can_close()
                .is_ok()
        );
        assert!(
            mk(
                "Calculator",
                1011,
                r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator\CalculatorApp.exe"
            )
            .can_close()
            .is_ok()
        );
    }
}
