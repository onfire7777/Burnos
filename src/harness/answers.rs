//! Immediate answers to fully specified questions. No inference, app control,
//! transcript or memory writes. Unresolved requests keep their normal route.
use super::{Card, Harness, Reply, commands, number};
use std::time::{Duration, Instant};

pub(super) fn build_request(plain: &str) -> bool {
    matches!(
        plain,
        "about burnos"
            | "about burn os"
            | "show build info"
            | "show version"
            | "which build is running"
            | "what build is running"
            | "what build are you"
            | "what version are you"
            | "what version am i running"
            | "what version of burnos am i running"
            | "what version of burn os am i running"
            | "what version of burnos is running"
            | "what version of burn os is running"
            | "which version of burnos is running"
            | "which version of burn os is running"
            | "what build of burnos am i running"
            | "what build of burn os am i running"
            | "which burnos build is this"
            | "which burn os build is this"
    )
}

pub(super) fn build_info(build: Option<crate::platform::build::Build<'_>>) -> Reply {
    let version = env!("CARGO_PKG_VERSION");
    let platform = if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(windows) {
        "Windows"
    } else {
        std::env::consts::OS
    };
    let mut rows = vec![
        ("Version", version.to_owned()),
        ("Platform", platform.to_owned()),
    ];
    let speech = if let Some(build) = build {
        rows.push(("Build", build.number.to_string()));
        rows.push(("Revision", build.revision.chars().take(10).collect()));
        format!(
            "You’re running BurnOS build {} on {platform}.",
            build.number
        )
    } else {
        rows.push(("Build", "Unnumbered".into()));
        "This copy of BurnOS has no embedded build number.".to_owned()
    };
    #[cfg(target_os = "macos")]
    if let Ok(exe) = std::env::current_exe()
        && let Some(label) = client_location(
            &exe,
            std::env::var_os("HOME")
                .as_deref()
                .map(std::path::Path::new),
        )
    {
        rows.push(("Location", label));
    }
    let body = rows
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut reply = Reply::new(Card::Caption, body);
    reply.spoken = speech;
    reply.view = super::View::Facts {
        rows,
        hint: "This running copy · Checked locally",
    };
    reply
}

#[cfg(target_os = "macos")]
pub(super) fn accessibility_status() -> Reply {
    // Check this process. Never ask the OS to prompt or inspect another app.
    let mut r = if crate::platform::ax::trusted() {
        Reply::new(
            Card::Settings,
            "macOS allows this copy of BurnOS to use Accessibility.",
        )
    } else {
        Reply::error(format!(
            "{} Say “open accessibility settings” to prompt macOS.",
            crate::platform::ax::AxError::PermissionDenied {
                message: String::new(),
            }
        ))
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(label) = client_location(
            &exe,
            std::env::var_os("HOME")
                .as_deref()
                .map(std::path::Path::new),
        )
    {
        r.text.push('\n');
        r.text.push_str(&label);
    }
    r
}

#[cfg(target_os = "macos")]
pub(crate) fn accessibility_check(plain: &str) -> bool {
    matches!(
        plain,
        "check accessibility"
            | "check accessibility status"
            | "accessibility status"
            | "check accessibility permission"
            | "check accessibility permissions"
            | "do you have accessibility access"
            | "do you have accessibility permission"
            | "is accessibility enabled"
            | "can you control my mac"
    )
}

#[cfg(target_os = "macos")]
pub(crate) fn accessibility_open(plain: &str) -> bool {
    matches!(
        plain,
        "open accessibility settings"
            | "open system accessibility settings"
            | "show accessibility settings"
            | "open accessibility"
            | "accessibility settings"
            | "request accessibility"
            | "request accessibility permission"
            | "enable accessibility"
            | "turn on accessibility"
            | "grant accessibility"
            | "fix accessibility"
            | "fix accessibility permission"
            | "fix accessibility permissions"
    )
}

#[cfg(target_os = "macos")]
pub(super) fn request_accessibility() -> Reply {
    let mut r = if crate::platform::ax::trusted() {
        let _ = crate::platform::ax::open_accessibility_settings();
        Reply::new(
            Card::Settings,
            "macOS already allows this copy of BurnOS to use Accessibility.",
        )
    } else if crate::platform::ax::request_access() {
        Reply::new(
            Card::Settings,
            "macOS allows this copy of BurnOS to use Accessibility.",
        )
    } else {
        let opened = crate::platform::ax::open_accessibility_settings().is_ok();
        let message = if opened {
            "I asked macOS for Accessibility permission and opened Privacy & Security, Accessibility. Turn on BurnOS there (if an older entry is already on, remove it with minus and add this copy), then say “check accessibility”."
        } else {
            "I asked macOS for Accessibility permission. Open System Settings, go to Privacy & Security, Accessibility, and turn on BurnOS."
        };
        Reply::new(Card::Settings, message)
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(label) = client_location(
            &exe,
            std::env::var_os("HOME")
                .as_deref()
                .map(std::path::Path::new),
        )
    {
        r.text.push('\n');
        r.text.push_str(&label);
    }
    r
}

#[cfg(any(test, target_os = "macos"))]
fn client_location(exe: &std::path::Path, home: Option<&std::path::Path>) -> Option<String> {
    // Don't put arbitrary directory names into the UI or readback queue.
    if !exe.ends_with("BurnOS.app/Contents/MacOS/BurnOS") {
        return None;
    }
    let parent = exe.ancestors().nth(4)?;
    if home.is_some_and(|h| parent == h.join("Applications")) {
        return Some("~/Applications/BurnOS.app".into());
    }
    if parent == std::path::Path::new("/Applications") {
        return Some("/Applications/BurnOS.app".into());
    }
    let build = parent.file_name()?.to_str()?;
    (parent.parent()?.ends_with("dist")
        && (1..=10).contains(&build.len())
        && build.bytes().all(|b| b.is_ascii_digit()))
    .then(|| format!("…/dist/{build}/BurnOS.app"))
}

#[cfg(target_os = "macos")]
fn local_clock() -> Option<(u16, u16)> {
    let now: libc::time_t = crate::store::now().try_into().ok()?;
    let mut parts = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r writes the caller's tm buffer on success and never
    // shares the static storage of localtime with our other threads.
    let parts = unsafe {
        if libc::localtime_r(&now, parts.as_mut_ptr()).is_null() {
            return None;
        }
        parts.assume_init()
    };
    Some((
        parts.tm_hour.try_into().ok()?,
        parts.tm_min.try_into().ok()?,
    ))
}

#[cfg(windows)]
fn local_clock() -> Option<(u16, u16)> {
    let mut now = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: GetLocalTime receives one writable SYSTEMTIME.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now) };
    Some((now.wHour, now.wMinute))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn local_clock() -> Option<(u16, u16)> {
    None
}

fn time_reply(clock: Option<(u16, u16)>) -> Reply {
    let Some((hour @ 0..=23, minute @ 0..=59)) = clock else {
        return Reply::error("I couldn't read the local clock.");
    };
    let h = (hour + 11) % 12 + 1;
    let half = if hour < 12 { "AM" } else { "PM" };
    let mut reply = Reply::new(Card::Caption, format!("It’s {h}:{minute:02} {half}."));
    let minute = match minute {
        0 => String::new(),
        1..=9 => format!(" oh {minute}"),
        _ => format!(" {minute}"),
    };
    reply.spoken = format!("It’s {h}{minute} {half}.");
    reply
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Expression {
    pub left: u32,
    pub op: char,
    pub right: u32,
}

impl Expression {
    pub fn parse(s: &str) -> Option<Self> {
        let integer = |value: &str| {
            let value = value.trim();
            if value.len() > 96
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b' '))
            {
                return None;
            }
            u32::try_from(number(value)?).ok().filter(|n| *n <= 999_999)
        };
        for (separator, op) in [
            (" plus ", '+'),
            (" minus ", '-'),
            (" times ", '*'),
            (" multiplied by ", '*'),
            (" divided by ", '/'),
            ("+", '+'),
            ("−", '-'),
            (" - ", '-'),
            ("×", '*'),
            ("*", '*'),
            ("÷", '/'),
            ("/", '/'),
        ] {
            if let Some((l, r)) = s.split_once(separator) {
                return Some(Self {
                    left: integer(l)?,
                    op,
                    right: integer(r)?,
                });
            }
        }
        None
    }
    pub fn answer(self) -> Option<i64> {
        let (a, b) = (i64::from(self.left), i64::from(self.right));
        match self.op {
            '+' => Some(a + b),
            '-' => Some(a - b),
            '*' => Some(a * b),
            '/' if b != 0 && a % b == 0 => Some(a / b),
            _ => None,
        }
    }
}

pub(super) struct NextWord {
    word: String,
    turn: u64,
    expires: Instant,
}

fn question_word(line: &str) -> Option<&str> {
    let word = ["remember the word ", "remember ", "keep the word "]
        .iter()
        .find_map(|start| line.strip_prefix(start))?;
    let word = [
        " for my next question",
        " for the next question",
        " just for this question",
    ]
    .iter()
    .find_map(|end| word.strip_suffix(end))?;
    (word.len() <= 48 && !word.is_empty() && word.chars().all(char::is_alphabetic)).then_some(word)
}

enum Direct {
    Clock,
    ZeroDivisor,
    Integer(i64),
}

fn parse_direct(plain: &str) -> Option<Direct> {
    if matches!(
        plain,
        "what time is it"
            | "what time is it here"
            | "what time is it right now"
            | "whats the time"
            | "what is the time"
            | "what is the current time"
            | "whats the current time"
            | "tell me the time"
            | "tell me what time it is"
    ) {
        return Some(Direct::Clock);
    }
    let question = [
        "what is ",
        "whats ",
        "how much is ",
        "calculate ",
        "compute ",
        "tell me what is ",
    ]
    .iter()
    .find_map(|prefix| plain.strip_prefix(prefix))?;
    let expr = Expression::parse(question)?;
    if expr.op == '/' && expr.right == 0 {
        return Some(Direct::ZeroDivisor);
    }
    Some(Direct::Integer(expr.answer()?))
}

/// The harness resolves these requests before consulting a prediction.
/// This only saves an encoder pass. All wake, privacy and review checks
/// still run on the original transcript.
pub(crate) fn without_prediction(line: &str) -> bool {
    let plain = commands::polite(line);
    #[cfg(target_os = "macos")]
    if accessibility_check(plain) || accessibility_open(plain) {
        return true;
    }
    commands::settings(line)
        || commands::require_name(line)
        || build_request(plain)
        || crate::voice::health::requested(line)
        || super::model_picker::picker_request(plain)
        || question_word(plain).is_some()
        || parse_direct(plain).is_some()
}

impl Harness {
    pub(super) fn instant_answer(&mut self, line: &str) -> Option<Reply> {
        let plain = commands::polite(line);
        let previous = self
            .next_word
            .take()
            .filter(|w| self.memory.turn == w.turn + 1 && w.expires > Instant::now());
        if let Some(word) = question_word(plain) {
            self.next_word = Some(NextWord {
                word: word.into(),
                turn: self.memory.turn,
                expires: Instant::now() + Duration::from_secs(300),
            });
            return Some(Reply::new(
                Card::Memory,
                format!("I’ll keep “{word}” for your next question."),
            ));
        }
        if let Some(previous) = previous {
            let w = previous.word;
            let result = match plain {
                "what was the word"
                | "what is the word"
                | "whats the word"
                | "what word did i say"
                | "what word did i give you"
                | "what word did i tell you"
                | "what word did i ask you to remember"
                | "what did i just ask you to remember"
                | "what did i ask you to remember"
                | "what did i tell you to remember"
                | "what word did i tell you to remember"
                | "do you remember the word" => Some(format!("The word was “{w}”.")),
                "how many letters are in that word" | "how many letters does it have" => {
                    Some(format!("“{w}” has {} letters.", w.chars().count()))
                }
                "spell it" | "spell that word" | "spell the word" => Some(
                    w.chars()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                _ => None,
            };
            if let Some(answer) = result {
                return Some(Reply::new(Card::Memory, answer));
            }
        }
        Some(match parse_direct(plain)? {
            Direct::Clock => time_reply(local_clock()),
            Direct::ZeroDivisor => Reply::new(Card::Caption, "You can’t divide by zero."),
            Direct::Integer(value) => Reply::new(Card::Caption, format!("That’s {value}.")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_reports_the_embedded_release_without_speaking_a_path_or_a_revision() {
        let rev = "13579bdf2468ace013579bdf2468ace013579bdf";
        let reply = build_info(Some(crate::platform::build::Build {
            number: 20456,
            revision: rev,
        }));
        assert!(reply.text.contains("Build 20456") && reply.text.contains(&rev[..10]));
        assert!(reply.spoken.contains("20456") && !reply.spoken.contains(&rev[..6]));
        assert!(!reply.spoken.contains('/') && !reply.text.contains("/Users/"));
        assert!(!build_info(None).text.contains("Revision"));
        assert!(!build_request("what version of rust is running"));
        assert!(!build_request("open the latest build"));
    }

    #[test]
    fn access_check_exposes_only_known_install_locations() {
        use std::path::Path;
        let home = Path::new("/Users/private");
        let label = |parent: &str| {
            client_location(
                &Path::new(parent).join("BurnOS.app/Contents/MacOS/BurnOS"),
                Some(home),
            )
        };
        assert_eq!(
            label("/Users/private/Applications").as_deref(),
            Some("~/Applications/BurnOS.app")
        );
        assert_eq!(
            label("/Applications").as_deref(),
            Some("/Applications/BurnOS.app")
        );
        assert_eq!(
            label("/secret/dist/20031").as_deref(),
            Some("…/dist/20031/BurnOS.app")
        );
        for p in [
            "/secret/20031",
            "/secret/dist/untrusted",
            "/Users/other/Applications",
            "/secret/dist/20031 long",
        ] {
            assert_eq!(label(p), None);
        }
        assert_eq!(
            client_location(
                Path::new("/Users/private/Else.app/Contents/MacOS/BurnOS"),
                Some(home)
            ),
            None
        );
    }

    #[test]
    fn only_complete_local_questions_and_existing_controls_bypass_the_encoder() {
        for input in [
            "what time is it",
            "what is five plus three",
            "what is 2 + 2",
            "remember the word maple for my next question",
            "show models",
            "use agent model one",
            "only respond when i say your name",
            "open settings",
        ] {
            assert!(without_prediction(input), "{input}");
        }
        for input in [
            "what time is it in tokyo",
            "what is five plus",
            "what is 5 divided by 3",
            "what is five plus three in hex",
            "remember maple",
            "use agent model",
            "open settings for safari",
            "open discord",
            "list the files",
            "i have been thinking about telescopes lately",
            "tell another agent to open settings",
        ] {
            assert!(!without_prediction(input), "{input}");
        }
    }

    #[test]
    fn clock_handles_rollover_and_uses_a_spoken_minute() {
        assert_eq!(time_reply(Some((0, 0))).text, "It’s 12:00 AM.");
        assert_eq!(time_reply(Some((12, 5))).spoken, "It’s 12 oh 5 PM.");
        assert_eq!(time_reply(Some((23, 59))).text, "It’s 11:59 PM.");
        assert_eq!(time_reply(None).card, Card::Error);
        assert_eq!(time_reply(Some((28, 0))).card, Card::Error);
    }

    #[test]
    fn parse_only_one_complete_operation() {
        for (plain, n) in [
            ("two plus two", 4),
            ("five plus three", 8),
            ("23 + 19", 42),
            ("twenty-three plus nineteen", 42),
            ("2 minus five", -3),
            ("six divided by 2", 3),
            ("2×10", 20),
        ] {
            assert_eq!(
                Expression::parse(plain).and_then(Expression::answer),
                Some(n)
            );
        }
        for bad in [
            "type 2 plus 2",
            "2 + 2 and save it",
            "2.1 plus 1",
            "-1 + 2",
            "1 + 2 + 3",
            "3/2",
            "1/0",
            "12345678 * 98",
        ] {
            assert_eq!(
                Expression::parse(bad).and_then(Expression::answer),
                None,
                "{bad}"
            );
        }
    }
}
