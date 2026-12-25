//! The first action is decoded against the actual tool vocabulary. Frink
//! checks token pieces as bytes, including partial UTF-8. These are
//! structural constraints only. All tool arguments are untrusted.
use super::{Brain, CALL_START, Result};
use frink_inference::models::grammar::{Grammar, candidates::accepts_token};

// Keep the compact shapes shown in AGENT. A model can ask for a missing
// detail, but there is no rule for a permission, role or tool result.
const RULES: &str = r#"
root ::= start body ws "}"
initial ::= start (body | delegate) ws "}"
later ::= start (body | observation | delegate) ws "}"
start ::= ws "{" ws "\"tool\"" colon
observation ::= "\"read_observation\"" sep "\"number\"" colon number sep "\"offset\"" colon number
delegate ::= "\"delegate\"" sep "\"goal\"" colon str
body ::= ls | read | search | mkdir | edit | patch | run | computer | native | site | web-search | extract | snapshot | click | open-app | close-app | x-search | video | gateway | schedule | board | team | paperclip | updater | office-read | office-search | office-edit | pdf-sources | ocr | tool-catalog | settings | tasks | clipboard | continuity | memory | ask | plan
ls ::= "\"list\"" path
read ::= "\"read\"" path
path ::= sep "\"path\"" colon str
search ::= "\"find\"" text
mkdir ::= "\"mkdir\"" sep "\"name\"" colon str
edit ::= "\"write\"" path sep "\"content\"" colon str
patch ::= "\"patch\"" path sep "\"old\"" colon str sep "\"new\"" colon str
run ::= "\"terminal\"" sep "\"command\"" colon str (sep "\"workdir\"" colon str)? (sep "\"timeout\"" colon number)? (sep "\"pty\"" colon bool)? (sep "\"background\"" colon bool)? (sep "\"follow_up\"" colon ("\"explain_failures\"" | "\"summarize\"" | "\"explain\""))?
native ::= "\"desktop\"" action str
computer ::= "\"computer_use\"" action (capture | focus | close | press | type | move | tap)
capture ::= "\"capture\"" (sep "\"mode\"" colon "\"som\"")?
focus ::= "\"focus_app\"" sep "\"app\"" colon str after
close ::= "\"close_app\"" sep "\"app\"" colon str
tap ::= "\"click\"" sep "\"element\"" colon number after
move ::= "\"scroll\"" sep "\"direction\"" colon ("\"up\"" | "\"down\"") after
press ::= "\"key\"" sep "\"keys\"" colon str after
type ::= "\"type\"" text after
after ::= (sep "\"capture_after\"" colon bool)?
site ::= "\"browser_navigate\"" url
web-search ::= "\"web_search\"" sep "\"query\"" colon str (sep "\"engine\"" colon str)?
extract ::= "\"web_extract\"" url (sep "\"include_links\"" colon bool)?
url ::= sep "\"url\"" colon str
snapshot ::= "\"browser_snapshot\""
click ::= "\"browser_click\"" sep "\"selector\"" colon str
open-app ::= "\"open_app\"" sep "\"app\"" colon str
close-app ::= "\"close_app\"" sep "\"app\"" colon str
x-search ::= "\"x_search\"" sep "\"query\"" colon str (sep "\"mode\"" colon str)?
video ::= "\"video\"" action str (sep "\"target\"" colon str)?
gateway ::= "\"gateway\"" action str (sep "\"channel\"" colon str)? (sep "\"message\"" colon str)?
schedule ::= "\"schedule\"" action str (sep "\"spec\"" colon str)?
board ::= "\"board\"" action str (sep "\"topic\"" colon str)?
team ::= "\"team\"" action str (sep "\"name\"" colon str)? (sep "\"goal\"" colon str)?
paperclip ::= "\"paperclip\"" action str (sep "\"goal\"" colon str)?
updater ::= "\"updater\"" action str
office-read ::= "\"office_read\"" path
office-search ::= "\"office_search\"" sep "\"query\"" colon str path?
office-edit ::= "\"office_edit\"" path sep "\"old\"" colon str sep "\"new\"" colon str
pdf-sources ::= "\"pdf_sources\"" path
ocr ::= "\"ocr\"" path
tool-catalog ::= "\"tool_catalog\"" action ("\"all\"" | "\"tools\"" | "\"skills\"" | "\"describe\"" | "\"search\"") (sep "\"query\"" colon str)?
settings ::= "\"settings\"" action ("\"volume_up\"" | "\"volume_down\"" | "\"set_volume\"" | "\"speed_up\"" | "\"speed_down\"" | "\"set_speed\"" | "\"approval_status\"" | "\"set_approval\"" | "\"orb_smaller\"" | "\"orb_larger\"" | "\"open\"" | "\"voices\"" | "\"mute\"" | "\"unmute\"") (sep "\"value\"" colon str)?
tasks ::= "\"tasks\"" action ("\"list\"" | "\"clear\"" | "\"status\"")
clipboard ::= "\"clipboard\""
continuity ::= "\"continuity\"" sep "\"command\"" colon str
memory ::= "\"remember\"" text
plan ::= "\"todo\"" action ("\"create\"" sep "\"title\"" colon str (sep "\"priority\"" colon ("\"low\"" | "\"medium\"" | "\"high\""))? | "\"list\"" | "\"update\"" sep "\"id\"" colon str sep "\"status\"" colon ("\"pending\"" | "\"in_progress\"" | "\"completed\""))
ask ::= "\"clarify\"" sep "\"question\"" colon str (sep "\"choices\"" colon "[" ws (str (sep str)? (sep str)? (sep str)?)? ws "]")?
action ::= sep "\"action\"" colon
text ::= sep "\"text\"" colon str
str ::= "\"" ([^"\\\x00-\x1f] | "\\" (["\\/bfnrt] | "u" hex hex hex hex))* "\""
hex ::= [0-9a-fA-F]
number ::= "0" | [1-9] [0-9]*
bool ::= "true" | "false"
colon ::= ws ":" ws
sep ::= ws "," ws
ws ::= [ \t\r\n]*
"#;
pub(super) fn initial() -> Result<Grammar> {
    let mut g = Grammar::from_str_with_root(RULES, "root")?;
    g.accept_str(CALL_START)?;
    Ok(g)
}
impl Brain {
    /// If the free-form agent chooses a tool, constrain that JSON too.
    /// Plain answers after a read stay unconstrained. `read_observation` is
    /// only permitted once at least one prior observation exists.
    pub(super) fn next_choice(&self, id: usize, allow_observation: bool) -> Result<Option<Grammar>> {
        let bytes = self.tokens.decode_bytes(&[id as u32]);
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
            let rule = if allow_observation {
                "later"
            } else {
                "initial"
            };
            return Ok(Some(Grammar::from_str_with_root(RULES, rule)?));
        }
        Ok(None)
    }

    // Only decode token bytes if we actually need them. On the common
    // path the model's prediction is valid and no vocabulary scan is
    // needed. Otherwise try candidates in descending score order. Never
    // truncate to a top-k list that can exclude required punctuation.
    pub(super) fn constrained_token(
        &self,
        g: &mut Grammar,
        id: usize,
        logits: &[f32],
    ) -> Result<usize> {
        let candidate = |id: usize| -> Result<Option<Vec<u8>>> {
            if self.stop.contains(id) {
                return Ok(None);
            }
            let bytes = self.tokens.decode_bytes(&[id as u32]);
            if bytes.first().is_none_or(|v| *v == 0) || !accepts_token(g, id as u32, &bytes)? {
                return Ok(None);
            }
            Ok(Some(bytes))
        };
        if let Some(bytes) = candidate(id)? {
            g.accept_token(id as u32, &bytes)?;
            return Ok(id);
        }
        let mut order = (0..logits.len())
            .filter(|&i| logits[i].is_finite() && i != id)
            .collect::<Vec<_>>();
        let cmp = |a: &usize, b: &usize| logits[*b].total_cmp(&logits[*a]).then_with(|| b.cmp(a));
        let mut rest = order.as_mut_slice();
        let mut count = 32;
        while !rest.is_empty() {
            if rest.len() > count {
                rest.select_nth_unstable_by(count, cmp);
            }
            let (best, tail) = rest.split_at_mut(count.min(rest.len()));
            best.sort_unstable_by(cmp);
            for &token in best.iter() {
                if let Some(bytes) = candidate(token)? {
                    g.accept_token(token as u32, &bytes)?;
                    return Ok(token);
                }
            }
            rest = tail;
            count *= 4;
        }
        Err("No valid next token".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_step_accepts_the_advertised_tools_and_never_a_grant() -> Result<()> {
        let samples = [
            r#"{"tool":"list","path":""}"#,
            r#"{"tool":"read","path":"notes.md"}"#,
            r#"{"tool":"find","text":"TODO"}"#,
            r#"{"tool":"read_observation","number":1,"offset":1000}"#,
            r#"{"tool":"terminal","command":"cargo test --locked"}"#,
            r#"{"tool":"terminal","command":"cargo test --locked","pty":true}"#,
            r#"{"tool":"terminal","command":"cargo test --locked","follow_up":"explain_failures"}"#,
            r#"{"tool":"write","path":"draft.md","content":"hello"}"#,
            r#"{"tool":"patch","path":"src/main.rs","old":"a","new":"b"}"#,
            r#"{"tool":"desktop","action":"click save"}"#,
            r#"{"tool":"computer_use","action":"focus_app","app":"Calculator","capture_after":true}"#,
            r#"{"tool":"computer_use","action":"close_app","app":"Calculator"}"#,
            r#"{"tool":"computer_use","action":"capture","mode":"som"}"#,
            r#"{"tool":"browser_navigate","url":"https://example.org/"}"#,
            r#"{"tool":"web_search","query":"rust audio","engine":"google"}"#,
            r#"{"tool":"web_extract","url":"https://example.org/","include_links":true}"#,
            r#"{"tool":"browser_snapshot"}"#,
            r#"{"tool":"browser_click","selector":"e1"}"#,
            r#"{"tool":"open_app","app":"Calculator"}"#,
            r#"{"tool":"close_app","app":"Calculator"}"#,
            r#"{"tool":"x_search","query":"rust release","mode":"latest"}"#,
            r#"{"tool":"video","action":"summarize","target":"https://example.org/watch"}"#,
            r#"{"tool":"gateway","action":"send","channel":"slack","message":"hello"}"#,
            r#"{"tool":"schedule","action":"list"}"#,
            r#"{"tool":"schedule","action":"create","spec":"every morning at 8"}"#,
            r#"{"tool":"board","action":"convene","topic":"Q4 roadmap"}"#,
            r#"{"tool":"team","action":"create","name":"research","goal":"compare crates"}"#,
            r#"{"tool":"paperclip","action":"status","goal":"ship release"}"#,
            r#"{"tool":"updater","action":"check"}"#,
            r#"{"tool":"office_read","path":"report.docx"}"#,
            r#"{"tool":"office_search","query":"budget"}"#,
            r#"{"tool":"office_edit","path":"report.docx","old":"Q3","new":"Q4"}"#,
            r#"{"tool":"pdf_sources","path":"handbook.pdf"}"#,
            r#"{"tool":"ocr","path":"diagram.png"}"#,
            r#"{"tool":"tool_catalog","action":"tools"}"#,
            r#"{"tool":"settings","action":"volume_down"}"#,
            r#"{"tool":"settings","action":"approval_status"}"#,
            r#"{"tool":"settings","action":"set_approval","value":"auto"}"#,
            r#"{"tool":"tasks","action":"clear"}"#,
            r#"{"tool":"clipboard"}"#,
            r#"{"tool":"continuity","command":"show jobs"}"#,
            r#"{"tool":"delegate","goal":"count files"}"#,
            r#"{"tool":"remember","text":"prefers concise replies"}"#,
            r#"{"tool":"mkdir","name":"Drafts"}"#,
            r#"{"tool":"todo","action":"create","title":"Call mom","priority":"high"}"#,
            r#"{"tool":"todo","action":"update","id":"2","status":"completed"}"#,
            r#"{"tool":"clarify","question":"Which project should I inspect?"}"#,
        ];
        for call in samples
            .into_iter()
            .chain(crate::brain::AGENT.lines().filter(|s| s.starts_with('{')))
        {
            let mut later = Grammar::from_str_with_root(RULES, "later")?;
            later.accept_str(call)?;
            assert!(
                later.allows_eog() && crate::brain::Tool::parse(call).is_ok(),
                "{call}"
            );
            let mut initial_free = Grammar::from_str_with_root(RULES, "initial")?;
            if call.contains("\"read_observation\"") {
                assert!(initial_free.accept_str(call).is_err(), "{call}");
                continue;
            }
            initial_free.accept_str(call)?;
            assert!(initial_free.allows_eog(), "{call}");
            if call.contains("\"delegate\"") {
                continue;
            }
            let mut g = initial()?;
            g.accept_str(call.strip_prefix(CALL_START).unwrap())
                .map_err(|err| format!("{call}: {err}"))?;
            assert!(g.allows_eog(), "{call}");
            assert!(crate::brain::Tool::parse(call).is_ok(), "{call}");
        }
        for suffix in [
            r#"confirm"}"#,
            r#"list","path":"","permission":true}"#,
            r#"read","path":"x"}{}"#,
        ] {
            assert!(initial()?.accept_str(suffix).is_err(), "{suffix}");
        }
        // Compact schema-first AGENT prompt must not leak legacy concrete attractors.
        for attractor in [
            "Read release notes",
            "\"the note\"",
            "What would you like me to focus on?",
        ] {
            assert!(
                !crate::brain::AGENT.contains(attractor),
                "AGENT prompt still contains attractor: {attractor}"
            );
        }
        Ok(())
    }
}
