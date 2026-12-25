//! Keep short local commands available when offline, asleep, or in dictation.
//! No fuzzy matching for permissions, actions, or literal dictated words.
use crate::tools::normal;

/// Consume the whole utterance. A negation, a sentence containing "stop",
/// a terminal payload or a named task is not a global stop.
pub(crate) fn urgent_stop(line: &str) -> bool {
    let line = line.trim_end_matches(['!', '?', '.']);
    if matches!(line, "cancel that" | "stop that" | "stop it") {
        return true;
    }
    let mut saw_stop = false;
    for (n, word) in line.split_whitespace().enumerate() {
        if n >= 12 {
            return false;
        }
        match word.trim_end_matches(['!', '?', '.']) {
            "no" | "please" | "now" => {}
            "stop" => saw_stop = true,
            _ => return false,
        }
    }
    saw_stop
}

pub(crate) fn address<'a>(line: &'a str, wake: Option<&str>) -> Option<&'a str> {
    match wake {
        None | Some("hey burnos" | "hey burn os") => {
            let after_hey = name_prefix(line, "hey");
            let candidates: &[&str] = if after_hey.is_some() {
                &[
                    "burnos",
                    "burn os",
                    "burn-os",
                    "burn o.s.",
                    "burn o.s",
                    "burn o s",
                    "bern os",
                    "bern-os",
                ]
            } else {
                &[
                    "burnos",
                    "burn os",
                    "burn-os",
                    "burn o.s.",
                    "burn o.s",
                    "burn o s",
                ]
            };
            let rest = after_hey.unwrap_or(line);
            candidates.iter().find_map(|name| name_prefix(rest, name))
        }
        Some(name) => name_prefix(line, name),
    }
}

/// Apply before changing the foreground turn, cancelling work or consulting
/// the intent model. Dictation deliberately accepts unaddressed literal text.
pub(crate) fn accepts_turn(line: &str, wake: Option<&str>, require_name: bool) -> bool {
    if let Some(rest) = address(line, wake) {
        return !addressed_elsewhere(rest, wake);
    }
    if addressed_elsewhere(line, wake) {
        return false;
    }
    !require_name
        || urgent_stop(line)
        || mute(line)
        || matches!(
            line,
            "stop everything"
                | "emergency stop"
                | "force stop"
                | "stop talking"
                | "stop speaking"
                | "be quiet"
                | "turn off microphone"
                | "turn off the microphone"
        )
}

/// A name may occupy one complete recognition result. Only the immediately
/// following utterance can finish the request, based on when speech started.
/// The window cannot be extended by decoder load or a slow model.
#[derive(Clone, Copy)]
pub(crate) struct Captured {
    pub started: std::time::Instant,
    pub ended: std::time::Instant,
    pub stream: u64,
}

pub(crate) const NAME_PAUSE: std::time::Duration = std::time::Duration::from_millis(2750);

#[derive(Default)]
pub(crate) struct NameWindow(Option<(Captured, Option<String>)>);

impl NameWindow {
    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }

    /// True only for the second half. Explicit addresses and emergency
    /// controls continue through their usual checks unchanged.
    pub(crate) fn follows(&mut self, line: &str, wake: Option<&str>, capture: Captured) -> bool {
        let previous = self.0.take();
        if address(line, wake) == Some("") {
            self.0 = Some((capture, wake.map(str::to_owned)));
            return false;
        }
        let Some((name, saved)) = previous else {
            return false;
        };
        saved.as_deref() == wake
            && name.stream == capture.stream
            && capture
                .started
                .checked_duration_since(name.ended)
                .is_some_and(|gap| gap <= NAME_PAUSE)
            && !line.is_empty()
            && address(line, wake).is_none()
            && !addressed_elsewhere(line, wake)
            && !accepts_turn(line, wake, true)
            && !line.starts_with("confirm ")
            && !matches!(line, "approve" | "confirm" | "yes" | "allow" | "do it")
    }
}

/// A direct address is evidence about whom this turn is for. A discussion
/// *about* a different assistant remains ordinary conversation.
pub(crate) fn addressed_elsewhere(line: &str, wake: Option<&str>) -> bool {
    if wake.is_some_and(|name| name_prefix(line, name).is_some()) {
        return false;
    }
    let direct = line
        .strip_prefix("hey ")
        .or_else(|| line.strip_prefix("okay "))
        .or_else(|| line.strip_prefix("ok "))
        .unwrap_or(line);
    if direct == line
        && ["skydive", "sky dive", "siri", "alexa"].iter().any(|name| {
            name_prefix(line, name).is_some_and(|rest| {
                ["is ", "was ", "can ", "has ", "seems ", "does ", "did "]
                    .iter()
                    .any(|p| rest.starts_with(p))
            })
        })
    {
        return false;
    }
    [
        "skydive",
        "sky dive",
        "siri",
        "alexa",
        "hey google",
        "hey chatgpt",
    ]
    .iter()
    .any(|name| name_prefix(direct, name).is_some() || name_prefix(line, name).is_some())
}

/// A deictic request with no action or object cannot ground a new job.
/// An existing approval or numbered choice is resolved by its owner first.
pub(crate) fn unspecified_goal(line: &str) -> bool {
    let plain = polite(line);
    let plain = plain.strip_suffix(" for me").unwrap_or(plain);
    matches!(
        plain,
        "do it"
            | "do this"
            | "do that"
            | "do that thing"
            | "handle it"
            | "handle that"
            | "take care of that"
            | "take care of it"
            | "do so"
            | "go ahead"
            | "go ahead with that"
            | "help me with that"
    )
}

pub fn polite(line: &str) -> &str {
    let mut s = lead(line);
    for _ in 0..4 {
        let next = s
            .strip_suffix(" please")
            .or_else(|| s.strip_suffix(" right now"))
            .or_else(|| s.strip_suffix(" now"))
            .or_else(|| s.strip_suffix(" for me"));
        match next {
            Some(trimmed) if !trimmed.is_empty() => s = trimmed,
            _ => break,
        }
    }
    s
}
/// Preserve trailing words inside a literal payload such as terminal input.
pub(crate) fn lead(line: &str) -> &str {
    let mut s = line;
    for options in [
        &[
            "hey burnos ",
            "hey burn os ",
            "hey burn-os ",
            "hey ",
            "okay ",
            "ok ",
            "um ",
            "uh ",
            "uhm ",
        ][..],
        &["please "],
        &[
            "could you ",
            "can you ",
            "will you ",
            "would you ",
            "lets ",
            "i want to ",
            "i want you to ",
            "i need you to ",
            "id like to ",
            "id like you to ",
            "i would like to ",
            "i would like you to ",
        ],
        &["please ", "just "],
        &["go ahead and ", "just "],
    ] {
        if let Some(rest) = options.iter().find_map(|p| s.strip_prefix(p)) {
            s = rest;
        }
    }
    s
}
fn activity(s: &str) -> bool {
    let mut s = s.strip_suffix(" mode").unwrap_or(s);
    for options in [
        ["the ", "my ", "our ", "this "],
        ["current ", "continuous ", "ongoing ", "voice "],
    ] {
        if let Some(rest) = options.iter().find_map(|p| s.strip_prefix(p)) {
            s = rest
        }
    }
    matches!(
        s,
        "transcription" | "transcribing" | "dictation" | "dictating" | "typing"
    )
}
pub fn stops_typing(line: &str) -> bool {
    let s = polite(line);
    if let Some(rest) = s.strip_suffix(" off")
        && activity(rest)
    {
        return true;
    }
    if let Some(rest) = ["turn ", "switch ", "shut "]
        .iter()
        .find_map(|p| s.strip_prefix(p))
    {
        return rest
            .strip_prefix("off ")
            .or_else(|| rest.strip_suffix(" off"))
            .is_some_and(activity);
    }
    for p in [
        "stop ",
        "end ",
        "finish up ",
        "finish ",
        "quit ",
        "exit ",
        "cancel ",
        "disable ",
        "halt ",
        "no more ",
    ] {
        if s.strip_prefix(p).is_some_and(activity) {
            return true;
        }
    }
    let s = ["im ", "i am ", "were ", "we are ", "thats ", "that is "]
        .iter()
        .find_map(|p| s.strip_prefix(p))
        .unwrap_or(s);
    [
        "done ",
        "done with ",
        "finished ",
        "finished with ",
        "enough ",
        "enough of ",
        "all for ",
        "all of ",
    ]
    .iter()
    .any(|p| s.strip_prefix(p).is_some_and(activity))
}
pub(crate) fn require_name(line: &str) -> bool {
    matches!(
        line,
        "only respond when i say your name"
            | "only listen when i say your name"
            | "only respond when i say hey burnos"
            | "only respond when i say hey burn os"
            | "require your name every time"
            | "require wake word every turn"
            | "require my wake word every time"
            | "require the wake word every time"
    )
}

pub fn settings(line: &str) -> bool {
    let s = polite(line);
    let s = s
        .strip_prefix("burnos ")
        .or_else(|| s.strip_prefix("hey "))
        .unwrap_or(s);
    let s = s
        .strip_prefix("open ")
        .or_else(|| s.strip_prefix("show "))
        .unwrap_or(s);
    let s = s.strip_prefix("the ").unwrap_or(s);
    let s = s
        .strip_prefix("app ")
        .or_else(|| s.strip_prefix("application "))
        .unwrap_or(s);
    matches!(s, "setting" | "settings" | "settings menu" | "preferences")
}
pub fn starts_typing(s: &str) -> bool {
    matches!(
        polite(s),
        "start transcription"
            | "start dictation"
            | "begin dictation"
            | "begin transcription"
            | "turn transcription on"
            | "turn on transcription"
            | "take dictation"
            | "turn dictation on"
            | "turn on dictation"
            | "start transcribing"
            | "start dictating"
            | "enable dictation"
            | "enable transcription"
    )
}
pub fn unmute(s: &str) -> bool {
    matches!(
        polite(s),
        "unmute"
            | "unmute yourself"
            | "start listening"
            | "resume listening"
            | "begin listening"
            | "on mute"
            | "listen again"
    )
}
pub fn mute(s: &str) -> bool {
    matches!(
        polite(s),
        "mute"
            | "mute yourself"
            | "stop listening"
            | "go on mute"
            | "go on mute for a bit"
            | "go silent"
    )
}
pub fn read_back(s: &str) -> bool {
    matches!(
        polite(s),
        "read that back"
            | "read last transcription back"
            | "repeat my dictation"
            | "read back my dictation"
            | "read the last transcription back"
            | "read my dictation back"
            | "read back my last dictation"
    )
}
pub fn name_prefix<'a>(line: &'a str, wake: &str) -> Option<&'a str> {
    line.strip_prefix(wake).and_then(|s| {
        if s.is_empty() {
            Some("")
        } else {
            s.strip_prefix([' ', '.', '!', '?', ':', ','])
                .map(str::trim_start)
        }
    })
}
/// Used only to decide whether a second *audio* decode is worthwhile. This
/// never turns a fuzzy text match into an action by itself.
pub fn ambiguous_stop(original: &str, wake: &str) -> Option<String> {
    let s = normal(original);
    let (prefix, object) = s.rsplit_once(' ')?;
    if !matches!(object, "transcription" | "dictation" | "typing") {
        return None;
    }
    let (name, verb) = prefix.rsplit_once(' ')?;
    if !verb.bytes().all(|b| b.is_ascii_alphabetic())
        || !(3..=9).contains(&verb.len())
        || !matches!(
            &verb[..2],
            "st" | "en" | "fi" | "qu" | "ex" | "ca" | "di" | "ha"
        )
        || matches!(
            verb,
            "start"
                | "begin"
                | "enable"
                | "activate"
                | "enter"
                | "resume"
                | "stop"
                | "end"
                | "finish"
                | "quit"
                | "exit"
                | "cancel"
                | "disable"
                | "halt"
        )
    {
        return None;
    }
    let compact = |s: &str| {
        s.to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<Vec<_>>()
    };
    let (candidate, wake) = (compact(name), compact(wake));
    let n = wake.len();
    let bound = 2.max(n / 3);
    if !(4..=40).contains(&n) || candidate.len() + 1 < n || candidate.len() > n + bound {
        return None;
    }
    let mut row = (0..=n).collect::<Vec<_>>();
    for (i, c) in candidate.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for j in 1..=n {
            let cell = (prev + usize::from(*c != wake[j - 1])).min(1 + row[j - 1].min(row[j]));
            prev = std::mem::replace(&mut row[j], cell);
        }
    }
    (row[n] <= bound).then(|| object.to_owned())
}
/// Identify an explicit request for the assistant's earlier words. Also
/// excludes answers to older history probes from becoming the source.
pub(crate) fn earlier_answer(line: &str) -> Option<&str> {
    let line = polite(line);
    let line = line
        .strip_prefix("do you remember ")
        .or_else(|| line.strip_prefix("tell me "))
        .or_else(|| line.strip_prefix("remind me "))
        .unwrap_or(line);
    [
        "what did you say about ",
        "what you said about ",
        "what did you tell me about ",
        "what you told me about ",
        "what was your answer about ",
        "what was your reply about ",
        "what did you recommend for ",
        "what you recommended for ",
        "what did you suggest for ",
        "what you suggested for ",
        "what did you say earlier about ",
        "what did you say last time about ",
        "what did you tell me earlier about ",
        "what did you tell me last time about ",
        "repeat your answer about ",
        "repeat what you said about ",
    ]
    .iter()
    .find_map(|start| line.strip_prefix(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguish_requests_from_mentions() {
        for s in [
            "I'm done dictating.",
            "That’s enough typing.",
            "Turn my dictation off.",
            "No more typing.",
            "Could you please stop typing?",
            "I'm finished with the transcription.",
        ] {
            assert!(stops_typing(&normal(s)), "{s}")
        }
        for s in [
            "The words stop typing",
            "She said stop transcription",
            "Do not stop typing",
            "I am not done dictating",
            "That is enough typing practice",
            "Should I stop typing?",
        ] {
            assert!(!stops_typing(&normal(s)), "{s}")
        }
    }
    #[test]
    fn suffix_is_only_a_request_for_verification() {
        assert_eq!(
            ambiguous_stop("Silver Carmet, STARP transcription.", "silver comet").as_deref(),
            Some("transcription")
        );
        for s in [
            "Silver comet, start transcription",
            "Silver comet, do not stop transcription",
            "Wrong name Starp transcription",
            "She said Silver comet, stop transcription",
        ] {
            assert!(ambiguous_stop(s, "silver comet").is_none(), "{s}")
        }
    }
    #[test]
    fn polite_and_lead_strip_conversational_fillers_without_dropping_negations() {
        for (input, expected) in [
            ("hey can you close safari for me", "close safari"),
            ("please quit notes right now", "quit notes"),
            ("hey burnos can you please go ahead and open safari for me please", "open safari"),
            ("okay could you just scroll down right now", "scroll down"),
            ("um can you pull up youtube.com for me", "pull up youtube.com"),
            ("i want you to open calculator now", "open calculator"),
            ("dont close safari", "dont close safari"),
            ("do not stop typing", "do not stop typing"),
            ("never open terminal", "never open terminal"),
            ("please", "please"),
            ("hey", "hey"),
        ] {
            assert_eq!(polite(input), expected, "{input}");
        }
        assert_eq!(
            lead("hey please type hello right now"),
            "type hello right now"
        );
    }
}
