//! One reviewed source is different from all occurrences of a topic.
//! Validate the owner's exact evidence, then address only that full CID.
use super::*;

fn receipt(result: &Value) -> bool {
    result["erased"] == true
        && result.get("resolved_from").is_none()
        && result["branches_erased"]
            .as_array()
            .is_some_and(|v| v.iter().any(|b| b == "main"))
        && result
            .get("branches_still_holding")
            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
}

impl Server {
    fn has_source(&mut self, prior: &Hit) -> Result<bool> {
        // The dry run considers all branches and actors. A different source
        // with identical words is never included in the requested mutation.
        let scan = self.invoke(
            "forget_matching",
            json!({"query":prior.text,"dry_run":true}),
        )?;
        let matches = scan["matches"].as_array().ok_or("No source check")?;
        Ok(matches.iter().any(|row| row["cid"] == prior.id))
    }

    pub(super) fn erase_one(&mut self, prior: Hit) -> Result<Reply> {
        let prior = self.verify_statement(prior)?;
        if !self.has_source(&prior)? {
            return Err("The selected record was not found.".into());
        }
        let result = self.invoke(
            "forget",
            json!({"cid":prior.id,"branch":"main","all_branches":true}),
        )?;
        if !receipt(&result) {
            return Err("I couldn't confirm removal of the selected source.".into());
        }
        // The write has a positive receipt. Even if a follow-up read fails,
        // retire its cached local turns. Never retry an uncertain erasure.
        let verified = self.verify_absent(&prior).unwrap_or(false);
        Ok(Reply::Removed { prior, verified })
    }

    fn verify_absent(&mut self, prior: &Hit) -> Result<bool> {
        if self.has_source(prior)? {
            return Ok(false);
        }
        let profile = self.invoke("profile_context", json!({}))?;
        let active = profile["authoritative"]
            .as_array()
            .ok_or("Missing profile check")?;
        Ok(!active.iter().any(|p| {
            p["source_evidence_cids"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|cid| *cid == prior.id))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_positive_receipt_requires_the_original_branch_and_no_remaining_copies() {
        let verified = json!({"erased":true,"branches_erased":["main"]});
        assert!(receipt(&verified));
        for bad in [
            json!({"erased":false,"branches_erased":["main"]}),
            json!({"erased":true,"branches_erased":["other"]}),
            json!({"erased":true,"branches_erased":["main"],"branches_still_holding":["other"]}),
            json!({"erased":true,"branches_erased":["main"],"resolved_from":{"kind":"preference"}}),
        ] {
            assert!(!receipt(&bad));
        }
    }
    #[test]
    #[ignore = "requires the packaged service in BURNOS_TEST_MEMORY"]
    fn erase_only_exact_evidence_and_leave_nearby_facts() -> Result<()> {
        let root = store::fixture();
        let path = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let mut s = Server::open(&path, &root)?;
        let first = "My notebook is blue.";
        let second = "My notebook is blue and green.";
        let save = |s: &mut Server, text: &str| -> Result<Hit> {
            let Reply::Saved(cid) = s.apply(Operation::Remember(text.into()))? else {
                panic!()
            };
            s.source_record(&cid)
        };
        let one = save(&mut s, first)?;
        let two = save(&mut s, second)?;
        let mut wrong = one.clone();
        wrong.text = second.into();
        assert!(s.erase_one(wrong).is_err());
        let mut proposal = one.clone();
        proposal.kind = Origin::Proposal;
        assert!(s.erase_one(proposal).is_err());
        s.owner = "other".into();
        assert!(s.erase_one(one.clone()).is_err());
        s.owner = OWNER.into();
        assert!(s.has_source(&one)? && s.has_source(&two)?);
        let answer = s.erase_one(one.clone())?;
        assert!(
            matches!(answer, Reply::Removed { verified: true, .. }),
            "{answer:?}"
        );
        assert!(s.erase_one(one.clone()).is_err());
        assert!(!s.has_source(&one)? && s.has_source(&two)?);
        drop(s);
        let mut fresh = Server::open(&path, &root)?;
        assert!(fresh.source_record(&one.id).is_err());
        assert_eq!(fresh.source_record(&two.id)?.text, second);
        drop(fresh);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
