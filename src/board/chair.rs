//! Chair voice command parser for BurnOS 2.0's Grok Bot style Voice Board of Directors.
//!
//! Designed for 100% screen-free hands-free control by Chair Jake, with clean
//! context gating so short in-session controls (`"yield"`, `"summarize"`,
//! `"hold on"`) never steal unrelated BurnOS commands when no board is active.

use super::deliberation::{DirectorSeat, VoteStance, clean_seat_query, resolve_director};
use crate::tools::{normal, number};

/// Parsed Chair voice command for the Voice Board of Directors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardCommand {
    /// Convene a new board session on `topic`, optionally selecting a subset of seats.
    Convene { topic: String, seats: Vec<String> },
    /// Ask one named director to take the voice floor next.
    AskDirector {
        target: String,
        prompt: Option<String>,
    },
    /// Queue a full sequential round across all seated directors.
    RunRound { prompt: Option<String> },
    /// Advance to the next queued director on the voice floor.
    NextSpeaker,
    /// Release the current speaker and advance to the next queued speaker.
    Yield,
    /// Immediately silence the active speaker and return the floor to the Chair.
    Interrupt { note: Option<String> },
    /// Call a formal vote across all seated directors.
    CallVote { motion: Option<String> },
    /// Read out the current or latest vote tally.
    TallyVote,
    /// Record the Chair's own vote (including tie-breaking votes).
    ChairVote {
        stance: VoteStance,
        rationale: Option<String>,
    },
    /// Add a custom director seat to the persistent board roster.
    AddDirector {
        name: String,
        mandate: Option<String>,
        voice_hint: Option<String>,
        model_hint: Option<String>,
    },
    /// Remove a director seat from the persistent board roster.
    RemoveDirector { target: String },
    /// Restore the default five Grok Bot executive board seats.
    ResetDirectors,
    /// Read back the seated directors and their voice hints.
    ListDirectors,
    /// Report active topic, current speaker, queue, and session state.
    BoardStatus,
    /// Ask the Chair to synthesize and summarize the deliberation so far.
    Summarize,
    /// Pause the active deliberation without losing queue or transcript state.
    Pause,
    /// Resume a paused deliberation.
    Resume,
    /// Adjourn the session, synthesize final takeaway, and persist a decision record.
    Adjourn { decision: Option<String> },
    /// Recall past persisted board decisions, optionally filtered by query or limit.
    PastDecisions {
        query: Option<String>,
        limit: Option<usize>,
    },
}

/// Parse a natural spoken utterance into a [`BoardCommand`].
///
/// Accepts all Chair controls (both out-of-session board commands and concise
/// in-session floor controls). Use [`parse_voice_command_with_context`] when
/// integrating into a global router that also handles non-board commands.
pub fn parse_voice_command(input: &str) -> Option<BoardCommand> {
    parse_voice_command_with_context(input, &[], true)
}

/// Parse a spoken utterance using the live director roster and whether a board
/// session is currently active or paused.
///
/// When `session_active` is `false`, ambiguous short commands like `"pause"`,
/// `"summarize"`, `"yield"`, `"hold on"`, or `"next"` are ignored so they stay
/// available for other BurnOS subsystems.
pub fn parse_voice_command_with_context(
    input: &str,
    roster: &[DirectorSeat],
    session_active: bool,
) -> Option<BoardCommand> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }

    let cleaned = strip_politeness_and_wake(raw);
    if cleaned.is_empty() {
        return None;
    }
    let norm = normal(&cleaned);
    if norm.is_empty() {
        return None;
    }

    // Reject negated mutations and meta help questions.
    if is_negated_or_meta_question(&norm) {
        return None;
    }

    // 1. Past board decisions (always allowed, even outside an active session).
    if let Some(cmd) = parse_past_decisions(&cleaned, &norm) {
        return Some(cmd);
    }

    // 2. Roster management (always allowed).
    if let Some(cmd) = parse_reset_directors(&norm) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_add_director(&cleaned, &norm) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_remove_director(&cleaned, &norm, roster, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_list_directors(&norm) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_board_status(&norm, session_active) {
        return Some(cmd);
    }

    // 3. Convene a board session (always allowed).
    if let Some(cmd) = parse_convene(&cleaned, &norm, roster) {
        return Some(cmd);
    }

    // 4. Pause / Resume / Adjourn.
    if let Some(cmd) = parse_adjourn(&cleaned, &norm, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_pause(&norm, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_resume(&norm, session_active) {
        return Some(cmd);
    }

    // 5. Voting & tally controls.
    if let Some(cmd) = parse_chair_vote(&cleaned, &norm, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_tally_vote(&norm, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_call_vote(&cleaned, &norm, session_active) {
        return Some(cmd);
    }

    // 6. Summarize / synthesize.
    if let Some(cmd) = parse_summarize(&norm, session_active) {
        return Some(cmd);
    }

    // 7. Full round / ask everyone.
    if let Some(cmd) = parse_run_round(&cleaned, &norm, session_active) {
        return Some(cmd);
    }

    // 8. Interrupt / Yield / Next speaker.
    if let Some(cmd) = parse_interrupt(&cleaned, &norm, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_yield(&norm, session_active) {
        return Some(cmd);
    }
    if let Some(cmd) = parse_next_speaker(&norm, session_active) {
        return Some(cmd);
    }

    // 9. Ask a specific director (default seats or custom roster names).
    if let Some(cmd) = parse_ask_director(&cleaned, &norm, roster, session_active) {
        return Some(cmd);
    }

    None
}

fn strip_politeness_and_wake(raw: &str) -> String {
    let mut text = raw.trim().to_owned();
    loop {
        let lower = text.to_ascii_lowercase();
        let mut stripped = None;
        for prefix in [
            "hey burnos",
            "hey burn os",
            "hey burn-os",
            "burnos",
            "burn os",
            "hey grok bot",
            "grok bot",
            "hey board",
            "hey",
            "um",
            "uh",
            "okay",
            "ok",
            "alright",
            "all right",
            "please",
            "can you please",
            "could you please",
            "would you please",
            "can you",
            "could you",
            "would you",
            "will you",
            "go ahead and",
            "i want you to",
            "just",
            "let's",
            "lets",
            "let us",
            "i want to",
            "i'd like to",
            "id like to",
            "i would like to",
        ] {
            if let Some(rest) = strip_prefix_word_ci(&text, &lower, prefix) {
                stripped = Some(rest.trim_start_matches([',', ':', ';', ' ']).to_owned());
                break;
            }
        }
        match stripped {
            Some(next) if next != text => text = next,
            _ => break,
        }
    }

    loop {
        let trimmed = text.trim_end_matches(['.', '!', '?', ' ']).to_owned();
        let lower = trimmed.to_ascii_lowercase();
        let mut cut = None;
        for suffix in [" please", " right now", " for me", " thank you", " thanks"] {
            if lower.ends_with(suffix) {
                let end = trimmed.len() - suffix.len();
                cut = Some(trimmed[..end].trim_end_matches([',', ' ']).to_owned());
                break;
            }
        }
        match cut {
            Some(next) if next != trimmed => text = next,
            _ => {
                text = trimmed;
                break;
            }
        }
    }

    text.trim().to_owned()
}

fn strip_prefix_word_ci<'a>(orig: &'a str, lower: &str, prefix: &str) -> Option<&'a str> {
    if !lower.starts_with(prefix) {
        return None;
    }
    let rest = &orig[prefix.len()..];
    match rest.chars().next() {
        None => Some(rest),
        Some(c) if !c.is_alphanumeric() => Some(rest),
        _ => None,
    }
}

fn is_negated_or_meta_question(norm: &str) -> bool {
    for neg in [
        "dont ",
        "do not ",
        "never ",
        "shouldnt ",
        "should not ",
        "wont ",
        "will not ",
        "cant ",
        "cannot ",
    ] {
        if norm.starts_with(neg) {
            return true;
        }
    }
    for meta in [
        "how do i ",
        "how can i ",
        "how to ",
        "what is a board",
        "whats a board",
        "explain what the board",
        "tell me about the board feature",
    ] {
        if norm.starts_with(meta) {
            return true;
        }
    }
    false
}

fn parse_past_decisions(cleaned: &str, norm: &str) -> Option<BoardCommand> {
    let explicit_exact = matches!(
        norm,
        "past board decisions"
            | "show past board decisions"
            | "show board decisions"
            | "list board decisions"
            | "read board decisions"
            | "read past board decisions"
            | "board decisions"
            | "board decision history"
            | "show board decision history"
            | "board history"
            | "show board history"
            | "read board history"
            | "board minutes"
            | "show board minutes"
            | "read board minutes"
            | "previous board decisions"
            | "what did the board decide"
            | "what has the board decided"
            | "recall board decisions"
            | "last board decision"
            | "latest board decision"
            | "show the last board decision"
            | "read the last board decision"
    );
    if explicit_exact {
        let limit = if norm.contains("last board decision") || norm.contains("latest board decision")
        {
            Some(1)
        } else {
            None
        };
        return Some(BoardCommand::PastDecisions { query: None, limit });
    }

    // "read/show the last N board decisions [about X]"
    for lead in [
        "show the last ",
        "read the last ",
        "list the last ",
        "show last ",
        "read last ",
        "last ",
    ] {
        if let Some(rest) = norm.strip_prefix(lead)
            && let Some((count_part, tail)) = rest.split_once(" board decision")
            && let Some(n) = number(count_part.trim()).and_then(|v| usize::try_from(v).ok())
            && n > 0
        {
            let tail = tail
                .trim_start_matches('s')
                .trim()
                .trim_start_matches("on ")
                .trim_start_matches("about ")
                .trim_start_matches("for ")
                .trim();
            let query = (!tail.is_empty()).then(|| tail.to_owned());
            return Some(BoardCommand::PastDecisions {
                query,
                limit: Some(n),
            });
        }
    }

    for prefix in [
        "what did the board decide about ",
        "what did the board decide on ",
        "what has the board decided about ",
        "what has the board decided on ",
        "show past board decisions about ",
        "show past board decisions on ",
        "show board decisions about ",
        "show board decisions on ",
        "past board decisions about ",
        "past board decisions on ",
        "board decisions about ",
        "board decisions on ",
        "search board decisions for ",
        "recall board decisions about ",
        "recall board decisions on ",
        "board history about ",
        "board history on ",
    ] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix) {
            let query = rest.trim();
            return Some(BoardCommand::PastDecisions {
                query: (!query.is_empty()).then(|| query.to_owned()),
                limit: None,
            });
        }
    }

    None
}

fn parse_reset_directors(norm: &str) -> Option<BoardCommand> {
    if matches!(
        norm,
        "reset directors"
            | "reset the directors"
            | "reset board seats"
            | "reset the board seats"
            | "reset board roster"
            | "reset the board roster"
            | "restore default directors"
            | "restore the default directors"
            | "restore default board"
            | "restore default board seats"
    ) {
        return Some(BoardCommand::ResetDirectors);
    }
    None
}

fn parse_add_director(cleaned: &str, norm: &str) -> Option<BoardCommand> {
    let mut body: Option<String> = None;
    for prefix in [
        "add a new director named ",
        "add a director named ",
        "add director named ",
        "add a new director called ",
        "add a director called ",
        "add director called ",
        "add a director ",
        "add director ",
        "seat a new director named ",
        "seat a new director called ",
        "seat a director named ",
        "seat a director called ",
        "seat director ",
        "create a director named ",
        "create director ",
    ] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix) {
            body = Some(rest);
            break;
        }
    }

    if body.is_none() {
        for lead in ["add ", "seat ", "bring ", "put "] {
            if let Some(rest) = strip_after_phrase(cleaned, lead) {
                let lower_rest = rest.to_ascii_lowercase();
                if lower_rest.contains(" to the board")
                    || lower_rest.contains(" onto the board")
                    || lower_rest.contains(" on the board")
                    || lower_rest.contains(" as a director")
                    || lower_rest.contains(" as director")
                    || lower_rest.contains(" director")
                {
                    body = Some(rest);
                    break;
                }
            }
        }
    }

    let raw_body = body?;
    let mut work = raw_body.trim().to_owned();
    let mut voice_hint = None;
    let mut model_hint = None;
    let mut mandate = None;

    // Extract optional voice hint ("with voice George", "using voice Emma", "voice 7").
    for marker in [" with voice ", " using voice ", " voice "] {
        if let Some((before, after)) = split_once_ci(&work, marker) {
            let (val, remainder) = split_next_modifier(after);
            if !val.is_empty() {
                voice_hint = Some(val);
            }
            work = join_segments(before, remainder);
            break;
        }
    }

    // Extract optional model hint ("using model claude", "with model qwen3", "model gpt-4o").
    for marker in [" using model ", " with model ", " model "] {
        if let Some((before, after)) = split_once_ci(&work, marker) {
            let (val, remainder) = split_next_modifier(after);
            if !val.is_empty() {
                model_hint = Some(val);
            }
            work = join_segments(before, remainder);
            break;
        }
    }

    // Extract optional mandate ("focused on ...", "with mandate ...", "mandate ...", "to focus on ...").
    for marker in [
        " focused on ",
        " focusing on ",
        " to focus on ",
        " with mandate ",
        " mandate ",
        " covering ",
        " responsible for ",
    ] {
        if let Some((before, after)) = split_once_ci(&work, marker) {
            let val = after.trim();
            if !val.is_empty() {
                mandate = Some(val.to_owned());
            }
            work = before.trim().to_owned();
            break;
        }
    }

    // Strip structural suffixes like "to the board", "as a director".
    for suffix in [
        " to the board of directors",
        " onto the board of directors",
        " on the board of directors",
        " to the board",
        " onto the board",
        " on the board",
        " as a director",
        " as director",
        " to board",
        " director",
        " seat",
    ] {
        let lower = work.to_ascii_lowercase();
        if lower.ends_with(suffix) {
            work = work[..work.len() - suffix.len()].trim().to_owned();
        }
    }

    for article in ["a ", "an ", "the ", "new "] {
        let lower = work.to_ascii_lowercase();
        if let Some(rest) = strip_prefix_word_ci(&work, &lower, article.trim()) {
            work = rest.trim().to_owned();
        }
    }

    // Guard against accidentally matching non-board phrases when norm has no board/director signal.
    if work.is_empty() || (!norm.contains("director") && !norm.contains("board")) {
        return None;
    }

    Some(BoardCommand::AddDirector {
        name: work,
        mandate,
        voice_hint,
        model_hint,
    })
}

fn split_next_modifier(after: &str) -> (String, &str) {
    let markers = [
        " with voice ",
        " using voice ",
        " voice ",
        " using model ",
        " with model ",
        " model ",
        " focused on ",
        " focusing on ",
        " to focus on ",
        " with mandate ",
        " mandate ",
        " covering ",
        " responsible for ",
    ];
    let lower = after.to_ascii_lowercase();
    let mut earliest: Option<usize> = None;
    for marker in markers {
        if let Some(pos) = lower.find(marker) {
            earliest = Some(earliest.map_or(pos, |cur| cur.min(pos)));
        }
    }
    match earliest {
        Some(pos) => (after[..pos].trim().to_owned(), &after[pos..]),
        None => (after.trim().to_owned(), ""),
    }
}

fn join_segments(before: &str, after: &str) -> String {
    let b = before.trim();
    let a = after.trim();
    if b.is_empty() {
        a.to_owned()
    } else if a.is_empty() {
        b.to_owned()
    } else {
        format!("{b} {a}")
    }
}

fn parse_remove_director(
    cleaned: &str,
    norm: &str,
    roster: &[DirectorSeat],
    session_active: bool,
) -> Option<BoardCommand> {
    let mut target: Option<String> = None;
    let mut explicit_board_context = norm.contains("director") || norm.contains("board");

    for prefix in [
        "remove director ",
        "remove the director ",
        "dismiss director ",
        "drop director ",
        "unseat director ",
        "unseat ",
        "remove ",
        "dismiss ",
        "drop ",
        "kick ",
    ] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix) {
            let mut candidate = rest.trim().to_owned();
            for suffix in [
                " from the board of directors",
                " off the board of directors",
                " from the board",
                " off the board",
                " from board",
                " director",
                " seat",
            ] {
                let lower = candidate.to_ascii_lowercase();
                if lower.ends_with(suffix) {
                    if suffix != " seat" {
                        explicit_board_context = true;
                    }
                    candidate = candidate[..candidate.len() - suffix.len()]
                        .trim()
                        .to_owned();
                }
            }
            if !candidate.is_empty() {
                target = Some(candidate);
            }
            break;
        }
    }

    let candidate = target?;
    // Prevent "dismiss the board" from matching remove_director; that is Adjourn.
    let cand_norm = normal(&candidate);
    if matches!(
        cand_norm.as_str(),
        "board" | "the board" | "meeting" | "the meeting" | "session" | "the session"
    ) {
        return None;
    }

    let known_seat = is_known_director_name(&cand_norm, roster);
    if explicit_board_context || (session_active && (known_seat || norm.starts_with("unseat "))) {
        return Some(BoardCommand::RemoveDirector { target: candidate });
    }
    None
}

fn parse_list_directors(norm: &str) -> Option<BoardCommand> {
    if matches!(
        norm,
        "who is on the board"
            | "whos on the board"
            | "who are the directors"
            | "who is seated on the board"
            | "list directors"
            | "list the directors"
            | "list board directors"
            | "list board seats"
            | "list the board seats"
            | "show directors"
            | "show the directors"
            | "show board seats"
            | "show the board seats"
            | "show the board roster"
            | "board roster"
            | "directors list"
    ) {
        return Some(BoardCommand::ListDirectors);
    }
    None
}

fn parse_board_status(norm: &str, session_active: bool) -> Option<BoardCommand> {
    if matches!(
        norm,
        "board status"
            | "status of the board"
            | "what is the board discussing"
            | "whats the board discussing"
            | "what is the board topic"
            | "whats the board topic"
            | "current board topic"
            | "who has the board floor"
    ) {
        return Some(BoardCommand::BoardStatus);
    }
    if session_active
        && matches!(
            norm,
            "who has the floor"
                | "who is speaking"
                | "whos speaking"
                | "whos in the queue"
                | "who is in the queue"
                | "whos up next"
                | "who is up next"
                | "status"
        )
    {
        return Some(BoardCommand::BoardStatus);
    }
    None
}

fn parse_convene(cleaned: &str, norm: &str, roster: &[DirectorSeat]) -> Option<BoardCommand> {
    // 1. Standard board convene openings.
    for prefix in [
        "convene the board of directors on ",
        "convene the board of directors about ",
        "convene the board of directors to discuss ",
        "convene the board of directors for ",
        "convene the board on ",
        "convene the board about ",
        "convene the board to discuss ",
        "convene the board for ",
        "convene board on ",
        "convene board about ",
        "convene a board meeting on ",
        "convene a board meeting about ",
        "convene a board meeting to discuss ",
        "convene a grok bot board on ",
        "convene the grok bot board on ",
        "call a board meeting on ",
        "call a board meeting about ",
        "call a board meeting to discuss ",
        "call the board to order on ",
        "call the board to order about ",
        "call the board on ",
        "call the board about ",
        "start the board of directors on ",
        "start a board of directors on ",
        "start the board on ",
        "start the board about ",
        "start a board meeting on ",
        "start a board meeting about ",
        "start a board session on ",
        "open the board on ",
        "open the board about ",
        "open a board session on ",
        "open a grok bot board session on ",
        "open a grok bot board on ",
        "assemble the board on ",
        "assemble the board about ",
        "assemble the board to discuss ",
        "bring in the board on ",
        "bring in the board about ",
        "bring in the board to discuss ",
        "bring the board together on ",
        "bring the board together about ",
        "bring the board together to discuss ",
    ] {
        if let Some(topic) = strip_after_phrase(cleaned, prefix) {
            return Some(BoardCommand::Convene {
                topic: topic.trim().to_owned(),
                seats: Vec::new(),
            });
        }
    }

    // 2. Convene with specific named seats: "convene strategist and skeptic on pricing"
    if let Some(rest) = strip_after_phrase(cleaned, "convene ") {
        for sep in [" on ", " about ", " to discuss ", " for "] {
            if let Some((seat_part, topic_part)) = split_once_ci(&rest, sep) {
                let seat_norm = normal(seat_part);
                if matches!(
                    seat_norm.as_str(),
                    "board" | "the board" | "the board of directors" | "board of directors"
                ) {
                    return Some(BoardCommand::Convene {
                        topic: topic_part.trim().to_owned(),
                        seats: Vec::new(),
                    });
                }
                let seats = extract_seat_list(seat_part, roster);
                if !seats.is_empty() {
                    return Some(BoardCommand::Convene {
                        topic: topic_part.trim().to_owned(),
                        seats,
                    });
                }
            }
        }
    }

    // 3. Topic-less convene so Chair can be prompted verbally.
    if matches!(
        norm,
        "convene the board"
            | "convene board"
            | "convene the board of directors"
            | "call a board meeting"
            | "call the board to order"
            | "start the board"
            | "start the board of directors"
            | "open the board"
            | "assemble the board"
            | "bring in the board"
    ) {
        return Some(BoardCommand::Convene {
            topic: String::new(),
            seats: Vec::new(),
        });
    }

    None
}

fn extract_seat_list(raw: &str, roster: &[DirectorSeat]) -> Vec<String> {
    let cleaned = raw
        .replace(" and ", ",")
        .replace(" & ", ",")
        .replace(" plus ", ",");
    let mut seats = Vec::new();
    for piece in cleaned.split(',') {
        let trimmed = piece.trim();
        let piece_norm = normal(trimmed);
        if piece_norm.is_empty() {
            continue;
        }
        if is_known_director_name(&piece_norm, roster) {
            seats.push(trimmed.to_owned());
        }
    }
    seats
}

fn parse_adjourn(cleaned: &str, norm: &str, session_active: bool) -> Option<BoardCommand> {
    for prefix in [
        "adjourn the board with decision ",
        "adjourn the board and record decision ",
        "adjourn with decision ",
        "adjourn and record decision ",
        "adjourn and decide ",
        "adjourn decision ",
        "end the board with decision ",
        "close the board with decision ",
        "wrap up the board with decision ",
    ] {
        if let Some(decision) = strip_after_phrase(cleaned, prefix) {
            let d = decision.trim();
            return Some(BoardCommand::Adjourn {
                decision: (!d.is_empty()).then(|| d.to_owned()),
            });
        }
    }

    let explicit = matches!(
        norm,
        "adjourn"
            | "adjourn the board"
            | "adjourn board"
            | "adjourn the meeting"
            | "adjourn the session"
            | "end the board"
            | "end the board meeting"
            | "end board meeting"
            | "close the board"
            | "close the board meeting"
            | "wrap up the board"
            | "wrap up the board meeting"
            | "dismiss the board"
    );
    if explicit || (session_active && matches!(norm, "end meeting" | "end the meeting" | "wrap up"))
    {
        return Some(BoardCommand::Adjourn { decision: None });
    }
    None
}

fn parse_pause(norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit = matches!(
        norm,
        "pause the board"
            | "pause board"
            | "pause deliberation"
            | "pause the deliberation"
            | "pause the board meeting"
            | "put the board on hold"
            | "call a recess"
            | "recess"
            | "recess the board"
            | "board recess"
            | "take a recess"
    );
    if explicit || (session_active && matches!(norm, "pause" | "pause the meeting")) {
        return Some(BoardCommand::Pause);
    }
    None
}

fn parse_resume(norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit = matches!(
        norm,
        "resume the board"
            | "resume board"
            | "resume deliberation"
            | "resume the deliberation"
            | "resume the board meeting"
            | "unpause the board"
            | "unpause board"
            | "reconvene the board"
            | "call the board back to order"
            | "back in session"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "resume" | "unpause" | "resume the meeting" | "continue the meeting"
            ))
    {
        return Some(BoardCommand::Resume);
    }
    None
}

fn parse_chair_vote(cleaned: &str, norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit_chair = norm.starts_with("chair votes ")
        || norm.starts_with("chair vote ")
        || norm.starts_with("break the tie ");
    if !explicit_chair && !session_active {
        return None;
    }

    for prefix in [
        "chair votes ",
        "chair vote ",
        "break the tie with ",
        "break the tie ",
        "cast my vote as ",
        "cast my vote ",
        "my vote is ",
        "i vote ",
    ] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix) {
            let (stance, rationale) = parse_vote_stance_and_rationale(&rest)?;
            return Some(BoardCommand::ChairVote { stance, rationale });
        }
    }
    None
}

fn parse_vote_stance_and_rationale(rest: &str) -> Option<(VoteStance, Option<String>)> {
    let trimmed = rest.trim();
    let lower = trimmed.to_ascii_lowercase();
    let patterns: [(&str, VoteStance); 12] = [
        ("yes with conditions", VoteStance::Conditional),
        ("approve with conditions", VoteStance::Conditional),
        ("conditional", VoteStance::Conditional),
        ("approve", VoteStance::Approve),
        ("yes", VoteStance::Approve),
        ("aye", VoteStance::Approve),
        ("for", VoteStance::Approve),
        ("reject", VoteStance::Reject),
        ("no", VoteStance::Reject),
        ("nay", VoteStance::Reject),
        ("against", VoteStance::Reject),
        ("abstain", VoteStance::Abstain),
    ];
    for (kw, stance) in patterns {
        if let Some(after) = strip_prefix_word_ci(trimmed, &lower, kw) {
            let rationale = after
                .trim_start_matches([',', ':', '-', ' '])
                .trim_start_matches("because ")
                .trim();
            return Some((stance, (!rationale.is_empty()).then(|| rationale.to_owned())));
        }
    }
    None
}

fn parse_tally_vote(norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit = matches!(
        norm,
        "tally the vote"
            | "tally the votes"
            | "tally vote"
            | "tally votes"
            | "count the votes"
            | "board vote tally"
            | "read the vote tally"
            | "whats the vote tally"
            | "what is the vote tally"
            | "vote tally"
            | "vote results"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "tally" | "whats the tally" | "what is the tally" | "read the vote" | "show the vote"
            ))
    {
        return Some(BoardCommand::TallyVote);
    }
    None
}

fn parse_call_vote(cleaned: &str, norm: &str, session_active: bool) -> Option<BoardCommand> {
    for prefix in [
        "call a board vote on ",
        "call a vote on ",
        "call the vote on ",
        "take a board vote on ",
        "take a vote on ",
        "have the board vote on ",
        "let the board vote on ",
        "ask the board to vote on ",
        "board vote on ",
        "put it to a vote on ",
        "vote on ",
        "motion to ",
    ] {
        if let Some(motion) = strip_after_phrase(cleaned, prefix) {
            let needs_session = prefix == "vote on " || prefix == "motion to ";
            if needs_session && !session_active {
                continue;
            }
            let m = motion.trim();
            return Some(BoardCommand::CallVote {
                motion: (!m.is_empty()).then(|| m.to_owned()),
            });
        }
    }

    // "put <motion> to a vote"
    if let Some(rest) = strip_after_phrase(cleaned, "put ") {
        let lower = rest.to_ascii_lowercase();
        if lower.ends_with(" to a vote") {
            let inner = rest[..rest.len() - " to a vote".len()].trim();
            let motion = if matches!(inner.to_ascii_lowercase().as_str(), "it" | "this" | "that") {
                None
            } else {
                Some(inner.to_owned())
            };
            return Some(BoardCommand::CallVote { motion });
        }
    }

    let explicit = matches!(
        norm,
        "call a vote"
            | "call the vote"
            | "call a board vote"
            | "take a vote"
            | "take a board vote"
            | "have the board vote"
            | "let the board vote"
            | "ask the board to vote"
            | "put it to a vote"
            | "board vote"
            | "poll the vote"
    );
    if explicit || (session_active && matches!(norm, "vote" | "vote now" | "vote on this")) {
        return Some(BoardCommand::CallVote { motion: None });
    }
    None
}

fn parse_summarize(norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit = matches!(
        norm,
        "summarize the board"
            | "summarize board"
            | "summarize the board discussion"
            | "summarize the deliberation"
            | "board summary"
            | "give me a board summary"
            | "chair summary"
            | "chair synthesis"
            | "synthesize the board"
            | "synthesize the deliberation"
            | "recap the board"
            | "recap the deliberation"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "summarize"
                    | "summarize the discussion"
                    | "summary"
                    | "give me a summary"
                    | "recap"
                    | "recap the discussion"
                    | "synthesize"
                    | "where do we stand"
            ))
    {
        return Some(BoardCommand::Summarize);
    }
    None
}

fn parse_run_round(cleaned: &str, norm: &str, session_active: bool) -> Option<BoardCommand> {
    for prefix in [
        "ask all directors about ",
        "ask all directors on ",
        "ask all directors ",
        "ask the whole board about ",
        "ask the whole board ",
        "poll the board on ",
        "poll the board about ",
        "ask everyone about ",
        "ask everyone on ",
        "ask everyone ",
        "let everyone weigh in on ",
        "go around the table on ",
        "go around the table about ",
    ] {
        if let Some(prompt) = strip_after_phrase(cleaned, prefix) {
            let needs_session = prefix.starts_with("ask everyone")
                || prefix.starts_with("let everyone");
            if needs_session && !session_active {
                continue;
            }
            let p = prompt.trim();
            return Some(BoardCommand::RunRound {
                prompt: (!p.is_empty()).then(|| p.to_owned()),
            });
        }
    }

    let explicit = matches!(
        norm,
        "poll the board"
            | "hear from the whole board"
            | "hear from all directors"
            | "go around the board"
            | "run a board round"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "go around the table"
                    | "around the table"
                    | "hear from everyone"
                    | "ask everyone"
                    | "run a round"
                    | "next round"
                    | "start another round"
            ))
    {
        return Some(BoardCommand::RunRound { prompt: None });
    }
    None
}

fn parse_interrupt(cleaned: &str, norm: &str, session_active: bool) -> Option<BoardCommand> {
    let lower = cleaned.to_ascii_lowercase();
    for (kw, explicit) in [
        ("chair interrupt", true),
        ("point of order", true),
        ("interrupt the board", true),
        ("interrupt", false),
        ("hold on", false),
        ("wait a second", false),
    ] {
        if let Some(rest) = strip_prefix_word_ci(cleaned, &lower, kw) {
            if !explicit && !session_active {
                continue;
            }
            let n = rest.trim_start_matches([',', ':', ';', '-', '—', ' ']).trim();
            if !n.is_empty() {
                return Some(BoardCommand::Interrupt {
                    note: Some(n.to_owned()),
                });
            }
        }
    }

    let explicit = matches!(
        norm,
        "chair interrupt"
            | "point of order"
            | "chair takes the floor"
            | "interrupt the board"
            | "silence the board"
            | "stop the speaker"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "interrupt"
                    | "hold on"
                    | "wait a second"
                    | "hold everything"
                    | "stop talking"
                    | "stop speaking"
                    | "take the floor"
            ))
    {
        return Some(BoardCommand::Interrupt { note: None });
    }
    None
}

fn parse_yield(norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit = matches!(
        norm,
        "yield the floor" | "yield speaker" | "skip this speaker" | "skip speaker" | "pass the floor"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "yield" | "skip" | "pass" | "move on" | "cut them off"
            ))
    {
        return Some(BoardCommand::Yield);
    }
    None
}

fn parse_next_speaker(norm: &str, session_active: bool) -> Option<BoardCommand> {
    let explicit = matches!(
        norm,
        "next director"
            | "go to the next director"
            | "next seat"
            | "next board seat"
            | "next board speaker"
            | "next in queue"
            | "next board member"
    );
    if explicit
        || (session_active
            && matches!(
                norm,
                "next speaker"
                    | "go to the next speaker"
                    | "advance the speaker"
                    | "next"
                    | "next person"
                    | "next please"
                    | "keep going"
                    | "continue"
            ))
    {
        return Some(BoardCommand::NextSpeaker);
    }
    None
}

fn starts_with_non_director_entity(tail: &str) -> bool {
    let first = tail
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    matches!(
        first.as_str(),
        "team" | "teams" | "agent" | "agents" | "task" | "tasks"
    )
}

fn target_is_non_director_entity(target_norm: &str) -> bool {
    let stripped = target_norm.strip_prefix("the ").unwrap_or(target_norm).trim();
    if stripped == "red team" {
        return false;
    }
    stripped.split_whitespace().any(|w| {
        matches!(
            w,
            "team" | "teams" | "agent" | "agents" | "task" | "tasks"
        )
    })
}

fn parse_ask_director(
    cleaned: &str,
    norm: &str,
    roster: &[DirectorSeat],
    session_active: bool,
) -> Option<BoardCommand> {
    // Require an active board session for generic director aliases so Teams,
    // Paperclip, and ordinary chat are never hijacked when no board is active.
    let explicit_board_context = norm.contains("director") || norm.contains("board");
    if !session_active && !explicit_board_context {
        return None;
    }

    // Pattern A: "what does <seat> think [about <prompt>]" / "what does <seat> say [about <prompt>]"
    for prefix in ["what does ", "what do "] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix) {
            for verb in [" think", " say", " recommend", " advise"] {
                if let Some((seat_part, tail)) = split_once_ci(&rest, verb) {
                    let target = seat_part.trim();
                    let target_norm = normal(target);
                    if !target_norm.is_empty()
                        && !target_is_non_director_entity(&target_norm)
                        && is_known_director_name(&target_norm, roster)
                    {
                        let prompt = clean_optional_prompt(tail);
                        return Some(BoardCommand::AskDirector {
                            target: target.to_owned(),
                            prompt,
                        });
                    }
                }
            }
        }
    }

    // Pattern B: "let <seat> speak [about <prompt>]" / "have <seat> weigh in [on <prompt>]"
    for prefix in ["let ", "have "] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix) {
            for verb in [" speak", " weigh in", " respond", " answer", " go next", " go"] {
                if let Some((seat_part, tail)) = split_once_ci(&rest, verb) {
                    let target = seat_part.trim();
                    let target_norm = normal(target);
                    if !target_norm.is_empty()
                        && !target_is_non_director_entity(&target_norm)
                        && is_known_director_name(&target_norm, roster)
                    {
                        let prompt = clean_optional_prompt(tail);
                        return Some(BoardCommand::AskDirector {
                            target: target.to_owned(),
                            prompt,
                        });
                    }
                }
            }
        }
    }

    // Pattern C: "ask <seat> [prompt]", "hear from <seat> [prompt]", "call on <seat> [prompt]", "turn to <seat> [prompt]", "over to <seat> [prompt]"
    for prefix in [
        "ask ",
        "hear from ",
        "call on ",
        "turn to ",
        "over to ",
        "check with ",
    ] {
        if let Some(rest) = strip_after_phrase(cleaned, prefix)
            && let Some((target, prompt)) = split_target_and_prompt(&rest, roster)
        {
            return Some(BoardCommand::AskDirector { target, prompt });
        }
    }

    // Pattern D: Direct roster address when a session is active ("skeptic what could go wrong", "legal weigh in on contracts")
    if session_active {
        let candidates = known_director_aliases(roster);
        for alias in candidates {
            if alias.is_empty() {
                continue;
            }
            let stripped_cleaned =
                strip_after_phrase(cleaned, "the ").unwrap_or_else(|| cleaned.to_owned());
            let stripped_norm = norm.strip_prefix("the ").unwrap_or(norm);
            if stripped_norm == alias {
                return Some(BoardCommand::AskDirector {
                    target: alias,
                    prompt: None,
                });
            }
            if let Some(rest) = strip_after_phrase(&stripped_cleaned, &format!("{alias} ")) {
                if starts_with_non_director_entity(&rest) {
                    continue;
                }
                let tail = rest
                    .trim_start_matches([',', ':', '-', ' '])
                    .trim_start_matches("your turn")
                    .trim_start_matches("go ahead")
                    .trim();
                let prompt = (!tail.is_empty()).then(|| tail.to_owned());
                return Some(BoardCommand::AskDirector {
                    target: alias,
                    prompt,
                });
            }
            if let Some(rest) = strip_after_phrase(&stripped_cleaned, &format!("{alias},")) {
                if starts_with_non_director_entity(&rest) {
                    continue;
                }
                let tail = rest.trim();
                let prompt = (!tail.is_empty()).then(|| tail.to_owned());
                return Some(BoardCommand::AskDirector {
                    target: alias,
                    prompt,
                });
            }
        }
    }

    None
}

fn split_target_and_prompt(
    rest: &str,
    roster: &[DirectorSeat],
) -> Option<(String, Option<String>)> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Check explicit separators first ("the skeptic about ...", "legal on ...", "engineer whether ...").
    for sep in [
        " about ",
        " on ",
        " whether ",
        " what ",
        " how ",
        " why ",
        " if ",
        " to ",
        " for ",
    ] {
        if let Some((target_part, tail)) = split_once_ci(trimmed, sep) {
            let target = target_part.trim();
            let target_norm = normal(target);
            if !target_is_non_director_entity(&target_norm)
                && is_known_director_name(&target_norm, roster)
            {
                let prompt_text = if matches!(sep, " what " | " how " | " why " | " whether " | " if ")
                {
                    format!("{}{}", sep.trim_start(), tail.trim())
                } else {
                    tail.trim().to_owned()
                };
                return Some((
                    target.to_owned(),
                    (!prompt_text.is_empty()).then_some(prompt_text),
                ));
            }
        }
    }

    // Exact or known seat name without prompt ("ask the skeptic", "hear from Legal").
    let norm_all = normal(trimmed);
    if !target_is_non_director_entity(&norm_all) && is_known_director_name(&norm_all, roster) {
        return Some((trimmed.to_owned(), None));
    }

    // Match longest known seat prefix followed by free-form prompt ("ask the skeptic can we ship").
    let stripped_the = strip_after_phrase(trimmed, "the ").unwrap_or_else(|| trimmed.to_owned());
    let known = known_director_aliases(roster);
    for alias in known {
        if let Some(after) = strip_after_phrase(&stripped_the, &format!("{alias} ")) {
            if starts_with_non_director_entity(&after) {
                continue;
            }
            let prompt = after.trim();
            return Some((
                alias,
                (!prompt.is_empty()).then(|| prompt.to_owned()),
            ));
        }
    }

    None
}

fn known_director_aliases(roster: &[DirectorSeat]) -> Vec<String> {
    let mut known: Vec<String> = if roster.is_empty() {
        default_director_aliases()
    } else {
        Vec::new()
    };
    for seat in roster {
        known.push(normal(&seat.name));
        known.push(seat.id.replace('-', " "));
        for alias in &seat.aliases {
            known.push(normal(alias));
        }
    }
    known.sort_by_key(|k| std::cmp::Reverse(k.len()));
    known.dedup();
    known
}

fn clean_optional_prompt(tail: &str) -> Option<String> {
    let mut s = tail.trim().trim_start_matches([',', ':', '-', ' ']).trim();
    for lead in ["about ", "on ", "regarding ", "for "] {
        if let Some(rest) = strip_after_phrase(s, lead) {
            return (!rest.trim().is_empty()).then(|| rest.trim().to_owned());
        }
    }
    s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

fn default_director_aliases() -> Vec<String> {
    vec![
        "chief strategist".into(),
        "principal engineer".into(),
        "head of product".into(),
        "devils advocate".into(),
        "devil advocate".into(),
        "product lead".into(),
        "strategist".into(),
        "strategy".into(),
        "engineer".into(),
        "engineering".into(),
        "architect".into(),
        "skeptic".into(),
        "critic".into(),
        "operator".into(),
        "operations".into(),
        "product".into(),
        "red team".into(),
        "vision".into(),
        "risk".into(),
        "tech".into(),
        "ops".into(),
        "cto".into(),
        "coo".into(),
        "pm".into(),
    ]
}

fn is_known_director_name(norm_target: &str, roster: &[DirectorSeat]) -> bool {
    let stripped = clean_seat_query(norm_target);
    if stripped.is_empty() {
        return false;
    }
    if resolve_director(roster, &stripped).is_some() {
        return true;
    }
    roster.is_empty() && default_director_aliases().iter().any(|a| a == &stripped)
}

fn strip_after_phrase(text: &str, phrase_lower: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with(phrase_lower) {
        Some(text[phrase_lower.len()..].to_owned())
    } else {
        None
    }
}

fn split_once_ci<'a>(text: &'a str, needle_lower: &str) -> Option<(&'a str, &'a str)> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find(needle_lower)?;
    Some((&text[..idx], &text[idx + needle_lower.len()..]))
}
