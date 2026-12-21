//! A correction is tied to the full source ID and the words that were
//! reviewed. Never ask the model to choose records or author a replacement.
use super::*;

#[derive(Clone, Debug)]
pub struct Revision {
    prior: Hit,
    replacement: String,
}

impl Revision {
    pub(crate) fn new(prior: Hit, replacement: String) -> Result<Self> {
        if prior.kind == Origin::Proposal
            || prior.text.ends_with('…')
            || prior.text.contains('\n')
            || !crate::harness::is_statement(&prior.text)
        {
            return Err("Choose a complete statement you made yourself.".into());
        }
        if !crate::harness::is_statement(&replacement)
            || replacement.chars().any(char::is_control)
            || replacement.len() > 240
            || replacement.starts_with('[')
        {
            return Err("Use a short statement without private details.".into());
        }
        if normal(&prior.text) == normal(&replacement) {
            return Err("That memory already says the same thing.".into());
        }
        Ok(Self { prior, replacement })
    }

    pub(crate) fn source(&self) -> &str {
        &self.prior.id
    }
    pub(crate) fn review(&self) -> String {
        format!(
            "Replace “{}” with “{}”? The old wording stays in history.",
            self.prior.text, self.replacement
        )
    }
}

impl Server {
    pub(super) fn source_record(&mut self, cid: &str) -> Result<Hit> {
        let data = self.invoke("get", json!({"id":cid,"branch":"main","max_sensitivity":0}))?;
        let r = &data["record"];
        if data["kind"] != "evidence"
            || r["tenant_id"] != self.tenant
            || r["user_id"] != self.owner
            || r["branch"] != "main"
            || r["actor"] != "user"
            || r["trust_tier"].as_u64().is_none_or(|t| t > 1)
            || r["sensitivity"] != 0
            || r["erased"] != false
            || !matches!(
                r["source_type"].as_str(),
                Some("conversation" | "learning_turn")
            )
            || id(r, "cid")? != cid
        {
            return Err("The source is unavailable for correction.".into());
        }
        let mut text = string(r, "content")?.trim();
        if crate::privacy::sensitive(text) || !super::record_scope_matches(r) {
            return Err("Choose another source for correction.".into());
        }
        if r["source_type"] == "conversation" {
            text = legacy_user_words(text).ok_or("Choose your own statement.")?;
        }
        Ok(Hit {
            id: cid.into(),
            text: text.into(),
            kind: Origin::User,
            created_at: string(r, "created_at")?.into(),
        })
    }

    /// Read the current scoped record again after a local task review.
    pub(super) fn verify_statement(&mut self, prior: Hit) -> Result<Hit> {
        if prior.kind == Origin::Proposal
            || !crate::harness::is_statement(&prior.text)
            || prior.id.len() != 64
            || !prior.id.bytes().all(|c| c.is_ascii_hexdigit())
            || prior.text.ends_with('…')
            || prior.text.chars().any(char::is_control)
        {
            return Err("Choose a complete statement you made.".into());
        }
        let hit = self.source_record(&prior.id)?;
        if hit.text != prior.text {
            return Err("The source changed. Choose the memory again.".into());
        }
        if prior.kind == Origin::Preference {
            return self
                .preferences()?
                .into_iter()
                .find(|p| p.id == prior.id && p.text == prior.text)
                .ok_or_else(|| "The preference changed. Ask for a fresh list.".into());
        }
        Ok(hit)
    }
    pub(super) fn set_preference(&mut self, cid: &str, text: &str) -> Result<bool> {
        let matches = |h: &Hit| h.id == cid && h.text == clip(text, 240);
        if self.preferences()?.iter().any(matches) {
            return Ok(true);
        }
        self.invoke(
            "profile_record_explicit",
            json!({"statement":text,"source_evidence_cids":[cid]}),
        )?;
        Ok(self.preferences()?.iter().any(matches))
    }

    pub(super) fn revise(&mut self, change: Revision) -> Result<Reply> {
        let Revision { prior, replacement } = change;
        if self.source_record(&prior.id)?.text != prior.text {
            return Err("The source changed. Ask for the memory again.".into());
        }
        let packet = self.invoke("profile_context", json!({}))?;
        let linked = packet["authoritative"]
            .as_array()
            .ok_or("Missing preference list")?
            .iter()
            .filter(|v| {
                v["source_evidence_cids"]
                    .as_array()
                    .is_some_and(|cids| cids.iter().any(|cid| *cid == prior.id))
            })
            .collect::<Vec<_>>();
        if linked.len() > 1
            || linked.iter().any(|entry| {
                entry["source_evidence_cids"] != json!([prior.id])
                    || preference(entry, &self.tenant, &self.owner).is_none_or(|p| {
                        !voice::same_words(&p.text, &prior.text) || p.text.ends_with('…')
                    })
            })
            || (prior.kind == Origin::Preference && linked.is_empty())
        {
            return Err("This preference needs a fresh review.".into());
        }
        let update_profile = !linked.is_empty() || voice::explicit(&replacement);
        let receipt = self.invoke(
            "supersede",
            json!({
                "id": prior.id, "content": replacement, "actor":"user","branch":"main"
            }),
        )?;
        let cid = id(&receipt, "id")?;
        if cid == prior.id
            || receipt["supersedes"] != prior.id
            || receipt["tenant_id"] != self.tenant
            || receipt["user_id"] != self.owner
            || receipt["branch"] != "main"
        {
            return Err("The correction could not be verified.".into());
        }
        let mut current = self.source_record(&cid)?;
        if current.text != replacement {
            return Err("The new wording could not be verified.".into());
        }
        // Mnemosyne drops unsupported preferences from active context when
        // evidence retires. Never close other entries by keyword or topic.
        let active = if update_profile {
            self.set_preference(&cid, &replacement)
                .and_then(|confirmed| {
                    Ok(confirmed && !self.preferences()?.iter().any(|p| p.id == prior.id))
                })
                .unwrap_or(false)
        } else {
            true
        };
        if active && update_profile {
            current.kind = Origin::Preference;
        }
        Ok(Reply::Revised {
            prior,
            current,
            active,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposals_questions_clipped_sources_and_secrets_are_ineligible() {
        let mut hit = Hit {
            id: "a".repeat(64),
            kind: Origin::User,
            text: "My cat is named Pepper.".into(),
            created_at: "2026-01-01".into(),
        };
        let new = "My cat is named Mango.";
        assert!(Revision::new(hit.clone(), new.into()).is_ok());
        for s in [
            "My cat is named Pepper",
            "What is my cat called?",
            "Confirm green silver",
            "My password is a secret.",
            "[wrong] User: my cat is named Amber.",
        ] {
            assert!(Revision::new(hit.clone(), s.into()).is_err(), "{s}");
        }
        hit.kind = Origin::Proposal;
        assert!(Revision::new(hit.clone(), new.into()).is_err());
        hit.kind = Origin::User;
        hit.text.push('…');
        assert!(Revision::new(hit, new.into()).is_err());
    }

    #[test]
    #[ignore = "requires BURNOS_TEST_MEMORY and only uses a new test profile"]
    fn correction_requires_the_exact_scoped_current_source() -> Result<()> {
        let root = store::fixture();
        let path = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let mut s = Server::open(&path, &root)?;
        let old = "My cat is named Pepper.";
        let new = "My cat is named Mango.";
        s.apply(Operation::Observe {
            session: "voice-1".into(),
            id: "turn-101".into(),
            mentioned_at: "2026-01-01T00:00:00Z".into(),
            request: old.into(),
            answer: "What does Pepper like to eat?".into(),
        })?;
        let Reply::Hits(hits) = s.apply(Operation::Recall("my cat".into()))? else {
            panic!()
        };
        let hit = hits.iter().find(|h| h.text == old).unwrap();
        let change = Revision::new(hit.clone(), new.into())?;
        let mut altered = change.clone();
        altered.prior.text = "My cat is named George.".into();
        assert!(s.verify_statement(altered.prior.clone()).is_err());
        assert!(s.revise(altered).is_err());
        s.owner = "elsewhere".into();
        assert!(s.verify_statement(hit.clone()).is_err());
        assert!(s.revise(change.clone()).is_err());
        s.owner = OWNER.into();
        s.tenant = "other-tenant".into();
        assert!(s.verify_statement(hit.clone()).is_err());
        assert!(s.revise(change.clone()).is_err());
        s.tenant = TENANT.into();
        assert_eq!(s.source_record(&hit.id)?.text, old);
        assert_eq!(s.verify_statement(hit.clone())?.text, old);
        let Reply::Revised {
            prior,
            current,
            active: true,
        } = s.revise(change.clone())?
        else {
            panic!()
        };
        assert_ne!(prior.id, current.id);
        assert_eq!(current.text, new);
        assert!(s.revise(change).is_err());
        assert!(s.source_record(&prior.id).is_err());
        assert!(s.verify_statement(hit.clone()).is_err());
        assert_eq!(s.verify_statement(current.clone())?.text, new);
        drop(s);
        let mut s = Server::open(&path, &root)?;
        let Reply::Hits(hits) = s.apply(Operation::Conversation {
            query: "my cat".into(),
            session: "voice-1".into(),
        })?
        else {
            panic!()
        };
        assert!(
            hits.iter().any(|h| h.id == current.id && h.text == new),
            "{hits:?}"
        );
        assert!(
            hits.iter()
                .all(|h| h.id != prior.id && !h.text.contains("Pepper")),
            "{hits:?}"
        );
        drop(s);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
