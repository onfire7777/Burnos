//! Only the explicit "what did you say about" route can read an old
//! assistant answer. Quotations have no conversion to Hit or instruction.
use super::*;

#[derive(Debug)]
pub struct Quotation {
    cid: String,
    words: String,
    date: String,
}

impl Quotation {
    pub(crate) fn words(&self) -> &str {
        &self.words
    }

    pub(crate) fn source(&self) -> String {
        format!("BurnOS reply, {}. Source {}", self.date, &self.cid[..12])
    }
}

fn visible(record: &Value, tenant: &str, owner: &str, cid: &str) -> bool {
    record["tenant_id"] == tenant
        && record["user_id"] == owner
        && record["branch"] == "main"
        && record["cid"] == cid
        && record["erased"] == false
        && record["sensitivity"] == 0
        && record["privacy"]["access_decision"] == "allowed"
        && record["privacy"]["redacted"] == false
        && record["modality"] == "text"
        && record["content"].as_str().is_some_and(|s| {
            !s.trim().is_empty() && s.len() <= 8192 && !crate::harness::sensitive(&normal(s))
        })
}

fn assistant(words: &Value) -> bool {
    words["actor"] == "assistant"
        && words["source_type"] == "learning_turn"
        && words["trust_tier"] == 4
        && words["metadata"]["agent_id"] == "burnos"
        && words["metadata"]["reality_class"] == "self_generated"
        && words["metadata"]["memory_role"] != "memory_echo"
}

fn speaker(words: &Value) -> bool {
    words["actor"] == "user"
        && words["source_type"] == "learning_turn"
        && words["trust_tier"] == 1
        && words["metadata"]["agent_id"] == "burnos"
        && words["metadata"]["reality_class"] == "grounded"
        && words["content"]
            .as_str()
            .is_some_and(|s| crate::commands::earlier_answer(&normal(s)).is_none())
}

fn same_turn(request: &Value, answer: &Value) -> bool {
    speaker(request)
        && assistant(answer)
        && !crate::store::copied_request(
            request["content"].as_str().unwrap_or_default(),
            answer["content"].as_str().unwrap_or_default(),
        )
        && request["session_id"] == answer["session_id"]
        && request["session_id"]
            .as_str()
            .and_then(|s| s.strip_prefix("voice-"))
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|id| id > 0)
        && request["metadata"]["reply_cid"] == answer["cid"]
        && answer["metadata"]["reply_to_cid"] == request["cid"]
}

fn legacy_answer(r: &Value) -> Option<&str> {
    if r["actor"] != "assistant"
        || r["source_type"] != "conversation"
        || !matches!(r["trust_tier"].as_u64(), Some(2 | 4))
        || r["session_id"] != "voice"
        || r["metadata"]["role"] != "assistant"
        || r["metadata"]["kind"] == "remembered"
    {
        return None;
    }
    // The 0.27 captures have no reliable link to the preceding utterance.
    // Require a literal Burnos envelope and an answer-side match.
    legacy_content(r["content"].as_str()?)?
        .strip_prefix("Burnos: ")
        .map(str::trim)
}

fn quote(r: &Value, body: &str, time_field: &str) -> Option<Quotation> {
    let date = r["metadata"][time_field]
        .as_str()
        .or_else(|| r["created_at"].as_str())?
        .get(..10)?;
    if !date.bytes().enumerate().all(|(i, b)| {
        if i == 4 || i == 7 {
            b == b'-'
        } else {
            b.is_ascii_digit()
        }
    }) || body.trim().is_empty()
        || crate::harness::sensitive(&normal(body))
    {
        return None;
    }
    Some(Quotation {
        cid: id(r, "cid").ok()?,
        words: body.to_owned(),
        date: date.into(),
    })
}

impl Server {
    fn transcript_row(&mut self, cid: &str) -> Option<Value> {
        let mut data = self
            .invoke("get", json!({"id":cid,"branch":"main","max_sensitivity":0}))
            .ok()?;
        if data["kind"] != "evidence" || !visible(&data["record"], &self.tenant, &self.owner, cid) {
            return None;
        }
        Some(data["record"].take())
    }

    fn checked_answer(&mut self, row: &Value, topic: &str) -> Option<Quotation> {
        let cid = id(row, "cid").ok()?;
        let r = self.transcript_row(&cid)?;
        if r["content"] != row["text"]
            || r["actor"] != row["actor"]
            || r["source_type"] != row["source_type"]
            || r["trust_tier"] != row["trust_tier"]
        {
            return None;
        }
        if let Some(body) = legacy_answer(&r) {
            return contains_topic(topic, body).then(|| quote(&r, body, "said_at"))?;
        }
        let (request, answer) = if speaker(&r) {
            let reply = self.transcript_row(&id(&r["metadata"], "reply_cid").ok()?)?;
            (r, reply)
        } else if assistant(&r) {
            let question = self.transcript_row(&id(&r["metadata"], "reply_to_cid").ok()?)?;
            (question, r)
        } else {
            return None;
        };
        if !same_turn(&request, &answer) {
            return None;
        }
        quote(&answer, answer["content"].as_str()?, "mentioned_at")
    }

    pub(super) fn earlier_answer(&mut self, topic: &str) -> Result<Option<Quotation>> {
        if topic.len() > 240 || context::terms(topic).is_empty() || crate::harness::sensitive(topic)
        {
            return Ok(None);
        }
        let data = self.invoke("list_memories", json!({"limit":128,"max_sensitivity":0}))?;
        let items = data["items"]
            .as_array()
            .ok_or("Missing transcript records.")?;
        // Only exact topic candidates can trigger an additional scoped read.
        for row in items
            .iter()
            .filter(|r| {
                (r["source_type"] == "learning_turn"
                    || (r["source_type"] == "conversation" && r["actor"] == "assistant"))
                    && r["text"]
                        .as_str()
                        .is_some_and(|text| contains_topic(topic, text))
            })
            .take(8)
        {
            if let Some(answer) = self.checked_answer(row, topic) {
                return Ok(Some(answer));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_or_one_sided_backlink_cannot_establish_authorship() {
        let mut old = json!({"actor":"assistant","source_type":"conversation","session_id":"voice",
            "trust_tier":2,"metadata":{"role":"assistant"},"content":"[2026-11-01 19:03:05] Burnos: Blue."});
        assert_eq!(legacy_answer(&old), Some("Blue."));
        for replacement in [
            "Burnos: Blue.",
            "[2026-11-01 19:03:05] User: Blue.",
            "[2026-11-01 19:03:05] Remembered: Blue.",
        ] {
            let mut candidate = old.clone();
            candidate["content"] = json!(replacement);
            assert_eq!(legacy_answer(&candidate), None);
        }
        old["actor"] = json!("user");
        assert_eq!(legacy_answer(&old), None);
        let request = json!({"actor":"user","source_type":"learning_turn","session_id":"voice-3",
            "trust_tier":1,"metadata":{"agent_id":"burnos","reality_class":"grounded","reply_cid":"b"},"cid":"a","content":"Tell me about tulips."});
        let reply = json!({"actor":"assistant","source_type":"learning_turn","session_id":"voice-3",
            "trust_tier":4,"metadata":{"agent_id":"burnos","reality_class":"self_generated","reply_to_cid":"a"},"cid":"b","content":"Many colors."});
        assert!(same_turn(&request, &reply));
        for (pointer, value) in [
            ("/actor", json!("user")),
            ("/session_id", json!("voice-4")),
            ("/trust_tier", json!(1)),
            ("/metadata/agent_id", json!("other")),
            ("/metadata/reply_to_cid", json!("z")),
            ("/metadata/reality_class", json!("grounded")),
            ("/cid", json!("c")),
        ] {
            let mut bad = reply.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(!same_turn(&request, &bad));
        }
        let mut request = request;
        request["content"] = json!("What did you tell me about tulips?");
        assert!(!same_turn(&request, &reply));
    }

    #[test]
    #[ignore = "real signed service, exclusively a disposable profile"]
    fn paired_history_needs_both_live_sources_in_one_owner_session() -> Result<()> {
        let path = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let root = store::fixture();
        let open = || Server::open(&path, &root.join("mnemosyne/memory"));
        let mut server = open()?;
        let ask = || Operation::EarlierAnswer("planet Mars".into());
        let answer = "It has volcanoes.";
        server.apply(Operation::Observe {
            session: "voice-12".into(),
            id: "burnos-pair-1".into(),
            request: "Tell me one thing about the planet Mars.".into(),
            answer: answer.into(),
            mentioned_at: "2026-05-31T07:03:12Z".into(),
        })?;
        drop(server);
        let mut server = open()?;
        for q in [ask(), Operation::EarlierAnswer("volcanoes".into())] {
            let Reply::EarlierAnswer(Some(quoted)) = server.apply(q)? else {
                panic!("Missing answer")
            };
            assert_eq!(quoted.words(), answer);
            assert!(
                quoted
                    .source()
                    .starts_with("BurnOS reply, 2026-05-31. Source ")
            );
        }
        for (key, value) in [("user", "other-owner"), ("tenant", "another-app")] {
            if key == "user" {
                server.owner = value.into()
            } else {
                server.tenant = value.into()
            }
            assert!(matches!(server.apply(ask())?, Reply::EarlierAnswer(None)));
            server.owner = OWNER.into();
            server.tenant = TENANT.into();
        }
        let Reply::Review(review) = server.apply(Operation::Preview("Mars".into()))? else {
            panic!("no preview")
        };
        assert_eq!(review.count, 1);
        server.apply(Operation::Erase(review))?;
        for q in [ask(), Operation::EarlierAnswer("volcanoes".into())] {
            assert!(matches!(server.apply(q)?, Reply::EarlierAnswer(None)));
        }
        drop(server);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
