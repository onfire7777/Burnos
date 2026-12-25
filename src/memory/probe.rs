//! Content-level verification for a staged memory migration.
//! Pages through every record and authoritative profile entry over the
//! existing Mnemosyne MCP connection and returns only counts and digests.
use super::*;
use sha2::Digest;
use std::collections::BTreeSet;

const PROBE_PAGE_LIMIT: u64 = 128;

/// Privacy-preserving verification summary of a staged memory store.
/// Holds only counts and SHA-256 digests of record identity, content,
/// origin and authoritative profile entries, never raw memory contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub records: u64,
    pub authoritative: usize,
    records_digest: String,
    authoritative_digest: String,
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        None => hasher.update([0u8]),
        Some(s) => {
            hasher.update([1u8]);
            hash_bytes(hasher, s.as_bytes());
        }
    }
}

fn hash_opt_u64(hasher: &mut Sha256, value: Option<u64>) {
    match value {
        None => hasher.update([0u8]),
        Some(n) => {
            hasher.update([1u8]);
            hasher.update(n.to_le_bytes());
        }
    }
}

fn hash_canonical_json(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hasher.update([0u8]),
        Value::Bool(b) => hasher.update([1u8, u8::from(*b)]),
        Value::Number(n) => {
            hasher.update([2u8]);
            hash_bytes(hasher, n.to_string().as_bytes());
        }
        Value::String(s) => {
            hasher.update([3u8]);
            hash_bytes(hasher, s.as_bytes());
        }
        Value::Array(items) => {
            hasher.update([4u8]);
            hasher.update((items.len() as u64).to_le_bytes());
            for item in items {
                hash_canonical_json(hasher, item);
            }
        }
        Value::Object(map) => {
            hasher.update([5u8]);
            hasher.update((map.len() as u64).to_le_bytes());
            let mut entries = map.iter().collect::<Vec<_>>();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in entries {
                hash_bytes(hasher, k.as_bytes());
                hash_canonical_json(hasher, v);
            }
        }
    }
}

fn hash_opt_json(hasher: &mut Sha256, value: Option<&Value>) {
    match value {
        None | Some(Value::Null) => hasher.update([0u8]),
        Some(v) => {
            hasher.update([1u8]);
            hash_canonical_json(hasher, v);
        }
    }
}

fn hash_remaining_keys(
    hasher: &mut Sha256,
    obj: &serde_json::Map<String, Value>,
    known: &[&str],
) {
    let mut extra = obj
        .iter()
        .filter(|(k, _)| !known.contains(&k.as_str()))
        .collect::<Vec<_>>();
    extra.sort_by(|a, b| a.0.cmp(b.0));
    hasher.update((extra.len() as u64).to_le_bytes());
    for (k, v) in extra {
        hash_bytes(hasher, k.as_bytes());
        hash_canonical_json(hasher, v);
    }
}

fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err("Invalid memory response".into()),
    }
}

fn optional_u64(value: &Value, key: &str) -> Result<Option<u64>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| "Invalid memory response".into()),
    }
}

fn ensure_not_erased(value: &Value) -> Result<()> {
    for key in ["erased", "deleted"] {
        match value.get(key) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => {
                return Err("Deleted memory record returned during verification.".into());
            }
            Some(_) => return Err("Invalid memory erasure status.".into()),
        }
    }
    if let Some(status) = optional_string(value, "status")?
        && matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "erased" | "deleted" | "retracted"
        )
    {
        return Err("Deleted memory record returned during verification.".into());
    }
    Ok(())
}

fn validate_privacy(value: &Value) -> Result<()> {
    match value.get("privacy") {
        None | Some(Value::Null) => Ok(()),
        Some(privacy) if privacy.is_object() => {
            if !identity_matches(privacy) {
                return Err("Unable to verify memory owner.".into());
            }
            match privacy.get("redacted") {
                None | Some(Value::Null) | Some(Value::Bool(_)) => {}
                Some(_) => return Err("Invalid memory privacy status.".into()),
            }
            optional_string(privacy, "access_decision")?;
            Ok(())
        }
        Some(_) => Err("Invalid memory privacy metadata.".into()),
    }
}

fn validate_metadata<'a>(value: &'a Value, owner_err: &'static str) -> Result<Option<&'a Value>> {
    match value.get("metadata") {
        None | Some(Value::Null) => Ok(None),
        Some(meta) if meta.is_object() => {
            if !identity_matches(meta) {
                return Err(owner_err.into());
            }
            ensure_not_erased(meta)?;
            validate_privacy(meta)?;
            Ok(Some(meta))
        }
        Some(_) => Err("Invalid memory metadata".into()),
    }
}

fn record_fingerprint(item: &Value) -> Result<(String, String)> {
    const KNOWN_RECORD_KEYS: &[&str] = &[
        "cid",
        "text",
        "actor",
        "trust_tier",
        "source_type",
        "source_identity",
        "session_id",
        "branch",
        "created_at",
        "sensitivity",
        "status",
        "kind",
        "metadata",
    ];
    let Some(obj) = item.as_object() else {
        return Err("Unable to verify memory record owner.".into());
    };
    if !identity_matches(item) {
        return Err("Unable to verify memory record owner.".into());
    }
    ensure_not_erased(item)?;
    validate_privacy(item)?;
    let metadata = validate_metadata(item, "Unable to verify memory record owner.")?;

    let cid = id(item, "cid")?;
    let canonical_cid = cid.to_ascii_lowercase();
    let text = item
        .get("text")
        .and_then(Value::as_str)
        .ok_or("Missing memory content")?;
    let actor = string(item, "actor")?;
    let trust_tier = item
        .get("trust_tier")
        .and_then(Value::as_u64)
        .ok_or("Missing memory trust tier")?;
    let source_type = optional_string(item, "source_type")?;
    let source_identity = optional_string(item, "source_identity")?;
    let session_id = optional_string(item, "session_id")?;
    let branch = optional_string(item, "branch")?;
    let created_at = optional_string(item, "created_at")?;
    let sensitivity = optional_u64(item, "sensitivity")?;
    let status = optional_string(item, "status")?;
    let kind = optional_string(item, "kind")?;

    let mut hasher = Sha256::new();
    hasher.update(b"burnos-memory-record-v1\0");
    hash_bytes(&mut hasher, cid.as_bytes());
    hash_bytes(&mut hasher, text.as_bytes());
    hash_bytes(&mut hasher, actor.as_bytes());
    hasher.update(trust_tier.to_le_bytes());
    hash_opt_str(&mut hasher, source_type);
    hash_opt_str(&mut hasher, source_identity);
    hash_opt_str(&mut hasher, session_id);
    hash_opt_str(&mut hasher, branch);
    hash_opt_str(&mut hasher, created_at);
    hash_opt_u64(&mut hasher, sensitivity);
    hash_opt_str(&mut hasher, status);
    hash_opt_str(&mut hasher, kind);
    hash_opt_json(&mut hasher, metadata);
    hash_remaining_keys(&mut hasher, obj, KNOWN_RECORD_KEYS);
    Ok((canonical_cid, hex_digest(hasher.finalize())))
}

fn authoritative_fingerprint(entry: &Value) -> Result<String> {
    const KNOWN_AUTHORITATIVE_KEYS: &[&str] = &[
        "id",
        "kind",
        "status",
        "statement",
        "valid_from",
        "valid_to",
        "source_evidence_cids",
        "scope",
        "confidence",
        "metadata",
    ];
    let Some(obj) = entry.as_object() else {
        return Err("Unable to verify profile entry owner.".into());
    };
    if !identity_matches(entry) {
        return Err("Unable to verify profile entry owner.".into());
    }
    ensure_not_erased(entry)?;
    validate_privacy(entry)?;
    let metadata = validate_metadata(entry, "Unable to verify profile entry owner.")?;

    let statement = entry
        .get("statement")
        .and_then(Value::as_str)
        .ok_or("Missing profile statement")?;
    let entry_id = optional_string(entry, "id")?;
    let kind = optional_string(entry, "kind")?;
    let status = optional_string(entry, "status")?;
    let valid_from = optional_string(entry, "valid_from")?;
    let valid_to = optional_string(entry, "valid_to")?;
    let source_cids = match entry.get("source_evidence_cids") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut list = Vec::with_capacity(arr.len());
            for v in arr {
                list.push(v.as_str().ok_or("Invalid profile evidence reference")?);
            }
            list.sort_unstable();
            Some(list)
        }
        Some(_) => return Err("Invalid profile evidence references".into()),
    };

    if let Some(scope) = entry.get("scope")
        && scope.is_object()
        && !identity_matches(scope)
    {
        return Err("Unable to verify profile entry owner.".into());
    }

    let mut hasher = Sha256::new();
    hasher.update(b"burnos-profile-entry-v1\0");
    hash_opt_str(&mut hasher, entry_id);
    hash_opt_str(&mut hasher, kind);
    hash_opt_str(&mut hasher, status);
    hash_bytes(&mut hasher, statement.as_bytes());
    hash_opt_str(&mut hasher, valid_from);
    hash_opt_str(&mut hasher, valid_to);
    match source_cids {
        None => hasher.update([0u8]),
        Some(list) => {
            hasher.update([1u8]);
            hasher.update((list.len() as u64).to_le_bytes());
            for cid in list {
                hash_bytes(&mut hasher, cid.as_bytes());
            }
        }
    }
    hash_opt_json(&mut hasher, entry.get("scope"));
    hash_opt_json(&mut hasher, entry.get("confidence"));
    hash_opt_json(&mut hasher, metadata);
    hash_remaining_keys(&mut hasher, obj, KNOWN_AUTHORITATIVE_KEYS);
    Ok(hex_digest(hasher.finalize()))
}

fn probe_records(server: &mut Server, page_limit: u64) -> Result<(u64, String)> {
    let mut cursor: Option<String> = None;
    let mut seen_cursors = BTreeSet::new();
    let mut expected_total: Option<u64> = None;
    let mut seen_cids = BTreeSet::new();
    let mut fingerprints: Vec<(String, String)> = Vec::new();

    loop {
        let args = match cursor.as_deref() {
            Some(c) => json!({"limit": page_limit, "cursor": c}),
            None => json!({"limit": page_limit}),
        };
        let data = server.invoke("list_memories", args)?;
        if !identity_matches(&data) {
            return Err("Unable to verify memory owner.".into());
        }
        let total = data["total"].as_u64().ok_or("Missing memory count")?;
        match expected_total {
            None => expected_total = Some(total),
            Some(prev) if prev != total => {
                return Err("Memory count changed while reading pages.".into());
            }
            _ => {}
        }
        let items = data["items"].as_array().ok_or("Missing memory list")?;
        if items.is_empty() {
            if fingerprints.len() as u64 != total {
                return Err("Incomplete memory listing.".into());
            }
            break;
        }
        for item in items {
            let (cid, fp) = record_fingerprint(item)?;
            if !seen_cids.insert(cid.clone()) {
                return Err("Duplicate memory record while paging.".into());
            }
            fingerprints.push((cid, fp));
        }
        if fingerprints.len() as u64 > total {
            return Err("Memory listing exceeded reported total.".into());
        }
        let next_cursor = match data.get("next_cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(_) => return Err("Invalid memory pagination cursor.".into()),
        };
        match next_cursor {
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err("Duplicate memory cursor while paging.".into());
                }
                cursor = Some(next);
            }
            None => {
                if fingerprints.len() as u64 != total {
                    return Err("Incomplete memory listing.".into());
                }
                break;
            }
        }
    }

    fingerprints.sort();
    let mut hasher = Sha256::new();
    hasher.update(b"burnos-memory-probe-records-v1\0");
    hasher.update((fingerprints.len() as u64).to_le_bytes());
    for (cid, fp) in &fingerprints {
        hash_bytes(&mut hasher, cid.as_bytes());
        hash_bytes(&mut hasher, fp.as_bytes());
    }
    Ok((expected_total.unwrap_or(0), hex_digest(hasher.finalize())))
}

fn probe_authoritative(server: &mut Server) -> Result<(usize, String)> {
    let packet = server.invoke("profile_context", json!({}))?;
    if !identity_matches(&packet) {
        return Err("Unable to verify profile owner.".into());
    }
    let entries = packet["authoritative"]
        .as_array()
        .ok_or("Missing profile data")?;
    let mut fingerprints = Vec::with_capacity(entries.len());
    for entry in entries {
        fingerprints.push(authoritative_fingerprint(entry)?);
    }
    fingerprints.sort();
    let mut hasher = Sha256::new();
    hasher.update(b"burnos-memory-probe-authoritative-v1\0");
    hasher.update((fingerprints.len() as u64).to_le_bytes());
    for fp in &fingerprints {
        hash_bytes(&mut hasher, fp.as_bytes());
    }
    Ok((entries.len(), hex_digest(hasher.finalize())))
}

/// Check a staged migration through the supported API without returning
/// private records, inside the same fixed identity the app will use.
/// Pages through all records and hashes identity, content, origin and
/// authoritative profile entries for exact comparison across restarts.
pub fn probe(dir: &Path, root: &Path) -> Result<Probe> {
    let mut server = Server::open(dir, root)?;
    let (records, records_digest) = probe_records(&mut server, PROBE_PAGE_LIMIT)?;
    let (authoritative, authoritative_digest) = probe_authoritative(&mut server)?;
    Ok(Probe {
        records,
        authoritative,
        records_digest,
        authoritative_digest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_record(cid_char: char) -> Value {
        json!({
            "cid": cid_char.to_string().repeat(64),
            "text": "The telescope is on the porch.",
            "actor": "user",
            "trust_tier": 0,
            "source_type": "conversation",
            "source_identity": "burnos",
            "session_id": "voice",
            "branch": "main",
            "created_at": "2026-09-30T15:53:11Z",
            "metadata": {"kind": "explicit", "app": "BurnOS"}
        })
    }

    #[test]
    fn record_fingerprint_distinguishes_identity_content_origin_and_rejects_deleted() -> Result<()> {
        let base = sample_record('a');
        let (cid, fp) = record_fingerprint(&base)?;
        assert_eq!(cid, "a".repeat(64));

        // Reordered metadata keys produce the exact same fingerprint.
        let mut reordered = base.clone();
        reordered["metadata"] = json!({"app": "BurnOS", "kind": "explicit"});
        assert_eq!(record_fingerprint(&reordered)?.1, fp);

        // Changing identity, content, or any origin field changes the fingerprint.
        for (field, value) in [
            ("cid", json!("b".repeat(64))),
            ("text", json!("The telescope is in the shed.")),
            ("actor", json!("assistant")),
            ("trust_tier", json!(2)),
            ("source_type", json!("burnos_approved_proposal")),
            ("source_identity", json!("other-client")),
            ("session_id", json!("voice-9")),
            ("branch", json!("alternate")),
            ("metadata", json!({"kind": "approved_proposal", "app": "BurnOS"})),
        ] {
            let mut mutated = base.clone();
            mutated[field] = value;
            assert_ne!(
                record_fingerprint(&mutated)?.1,
                fp,
                "mutation of {field} must change fingerprint"
            );
        }

        // Deleted / erased records and wrong owners are rejected immediately.
        for bad in [
            {
                let mut v = base.clone();
                v["erased"] = json!(true);
                v
            },
            {
                let mut v = base.clone();
                v["status"] = json!("deleted");
                v
            },
            {
                let mut v = base.clone();
                v["metadata"]["erased"] = json!(true);
                v
            },
            {
                let mut v = base.clone();
                v["tenant_id"] = json!("other");
                v
            },
            {
                let mut v = base.clone();
                v["user_id"] = json!("someone-else");
                v
            },
        ] {
            assert!(record_fingerprint(&bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn authoritative_fingerprint_distinguishes_statement_evidence_and_status() -> Result<()> {
        let c1 = "1".repeat(64);
        let c2 = "2".repeat(64);
        let base = json!({
            "id": "pref-1",
            "tenant_id": TENANT,
            "user_id": OWNER,
            "kind": "explicit_preference",
            "status": "active",
            "statement": "I prefer stories written in cobalt ink.",
            "valid_from": "2026-09-30T15:53:11Z",
            "valid_to": null,
            "source_evidence_cids": [c1, c2]
        });
        let fp = authoritative_fingerprint(&base)?;

        // Evidence CID ordering is canonicalized.
        let mut swapped = base.clone();
        swapped["source_evidence_cids"] = json!([c2, c1]);
        assert_eq!(authoritative_fingerprint(&swapped)?, fp);

        for (field, value) in [
            ("statement", json!("I prefer stories written in crimson ink.")),
            ("status", json!("retired")),
            ("kind", json!("inferred_preference")),
            ("valid_to", json!("2026-10-01T00:00:00Z")),
            ("source_evidence_cids", json!(["3".repeat(64)])),
        ] {
            let mut mutated = base.clone();
            mutated[field] = value;
            assert_ne!(
                authoritative_fingerprint(&mutated)?,
                fp,
                "mutation of {field} must change authoritative fingerprint"
            );
        }

        let mut wrong_owner = base.clone();
        wrong_owner["user_id"] = json!("other");
        assert!(authoritative_fingerprint(&wrong_owner).is_err());
        Ok(())
    }

    #[test]
    fn record_fingerprint_rejects_malformed_and_tracks_privacy_and_extra_fields() -> Result<()> {
        let mut base = sample_record('a');
        base["privacy"] = json!({"redacted": false, "access_decision": "allowed"});
        let (cid, fp) = record_fingerprint(&base)?;
        assert_eq!(cid, "a".repeat(64));

        // Key order inside privacy and extra nested objects is canonicalized.
        let mut reordered = base.clone();
        reordered["privacy"] = json!({"access_decision": "allowed", "redacted": false});
        assert_eq!(record_fingerprint(&reordered)?.1, fp);

        // Uppercase CID normalizes to lowercase for deduplication while changing the digest.
        let mut upper_cid = base.clone();
        upper_cid["cid"] = json!("A".repeat(64));
        let (upper_canonical, upper_fp) = record_fingerprint(&upper_cid)?;
        assert_eq!(upper_canonical, "a".repeat(64));
        assert_ne!(upper_fp, fp);

        // Mutating privacy or any unenumerated field must change the digest.
        for (field, value) in [
            (
                "privacy",
                json!({"redacted": true, "access_decision": "denied"}),
            ),
            ("superseded_by", json!("9".repeat(64))),
            ("modality", json!("audio")),
            ("erased", json!(false)),
            ("deleted", json!(false)),
        ] {
            let mut mutated = base.clone();
            mutated[field] = value;
            assert_ne!(
                record_fingerprint(&mutated)?.1,
                fp,
                "mutation of {field} must change fingerprint"
            );
        }

        // Malformed records, deleted flags, and bad privacy/metadata shapes are rejected.
        for bad in [
            json!("not-an-object"),
            {
                let mut v = base.clone();
                v["cid"] = json!("short");
                v
            },
            {
                let mut v = base.clone();
                v["cid"] = json!("z".repeat(64));
                v
            },
            {
                let mut v = base.clone();
                v.as_object_mut().unwrap().remove("text");
                v
            },
            {
                let mut v = base.clone();
                v["actor"] = json!("");
                v
            },
            {
                let mut v = base.clone();
                v["trust_tier"] = json!("zero");
                v
            },
            {
                let mut v = base.clone();
                v["source_type"] = json!(123);
                v
            },
            {
                let mut v = base.clone();
                v["sensitivity"] = json!("high");
                v
            },
            {
                let mut v = base.clone();
                v["metadata"] = json!("not-an-object");
                v
            },
            {
                let mut v = base.clone();
                v["metadata"]["tenant_id"] = json!("other");
                v
            },
            {
                let mut v = base.clone();
                v["metadata"]["deleted"] = json!(true);
                v
            },
            {
                let mut v = base.clone();
                v["deleted"] = json!(true);
                v
            },
            {
                let mut v = base.clone();
                v["deleted"] = json!("yes");
                v
            },
            {
                let mut v = base.clone();
                v["erased"] = json!("no");
                v
            },
            {
                let mut v = base.clone();
                v["status"] = json!("RETRACTED");
                v
            },
            {
                let mut v = base.clone();
                v["privacy"] = json!("denied");
                v
            },
            {
                let mut v = base.clone();
                v["privacy"] = json!({"redacted": "yes"});
                v
            },
            {
                let mut v = base.clone();
                v["privacy"] = json!({"access_decision": 42});
                v
            },
            {
                let mut v = base.clone();
                v["privacy"] = json!({"tenant_id": "other", "redacted": false});
                v
            },
            {
                let mut v = base.clone();
                v["metadata"]["privacy"] = json!("invalid");
                v
            },
        ] {
            assert!(
                record_fingerprint(&bad).is_err(),
                "expected rejection for malformed/deleted record: {bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn authoritative_fingerprint_rejects_erased_retracted_and_metadata_wrong_owner() -> Result<()> {
        let mut base = json!({
            "id": "pref-1",
            "tenant_id": TENANT,
            "user_id": OWNER,
            "kind": "explicit_preference",
            "status": "active",
            "statement": "I prefer stories written in cobalt ink.",
            "valid_from": "2026-09-30T15:53:11Z",
            "valid_to": null,
            "source_evidence_cids": ["1".repeat(64)],
            "privacy": {"redacted": false, "access_decision": "allowed"},
            "metadata": {"source": "voice"}
        });
        let fp = authoritative_fingerprint(&base)?;

        // Mutating privacy or unenumerated fields on an authoritative entry changes the digest.
        for (field, value) in [
            (
                "privacy",
                json!({"redacted": true, "access_decision": "denied"}),
            ),
            ("superseded_by", json!("pref-2")),
            ("erased", json!(false)),
        ] {
            let mut mutated = base.clone();
            mutated[field] = value;
            assert_ne!(
                authoritative_fingerprint(&mutated)?,
                fp,
                "mutation of {field} must change authoritative fingerprint"
            );
        }

        // Reject erased/deleted/retracted entries, bad metadata owners, and malformed fields.
        for bad in [
            {
                let mut v = base.clone();
                v["erased"] = json!(true);
                v
            },
            {
                let mut v = base.clone();
                v["deleted"] = json!(true);
                v
            },
            {
                let mut v = base.clone();
                v["erased"] = json!("yes");
                v
            },
            {
                let mut v = base.clone();
                v["status"] = json!("retracted");
                v
            },
            {
                let mut v = base.clone();
                v["status"] = json!("deleted");
                v
            },
            {
                let mut v = base.clone();
                v["status"] = json!("erased");
                v
            },
            {
                let mut v = base.clone();
                v["metadata"] = json!({"tenant_id": "other", "user_id": "someone-else"});
                v
            },
            {
                let mut v = base.clone();
                v["metadata"] = json!({"erased": true});
                v
            },
            {
                let mut v = base.clone();
                v["metadata"] = json!({"status": "retracted"});
                v
            },
            {
                let mut v = base.clone();
                v["metadata"] = json!("not-an-object");
                v
            },
            {
                let mut v = base.clone();
                v["scope"] = json!({"tenant_id": "other"});
                v
            },
            {
                let mut v = base.clone();
                v["privacy"] = json!("denied");
                v
            },
        ] {
            assert!(
                authoritative_fingerprint(&bad).is_err(),
                "expected rejection for authoritative entry: {bad}"
            );
        }

        // Ensure adding metadata key order variations keeps the same digest.
        base["metadata"] = json!({"a": 1, "b": 2});
        let fp_meta = authoritative_fingerprint(&base)?;
        base["metadata"] = json!({"b": 2, "a": 1});
        assert_eq!(authoritative_fingerprint(&base)?, fp_meta);
        Ok(())
    }

    #[test]
    fn probe_debug_never_contains_memory_content() {
        let canary = "canary-secret-phrase-cobalt-7319";
        let record = json!({
            "cid": "c".repeat(64),
            "text": canary,
            "actor": "user",
            "trust_tier": 0,
            "source_type": "conversation"
        });
        let (_, rec_fp) = record_fingerprint(&record).unwrap();
        let entry = json!({
            "tenant_id": TENANT,
            "user_id": OWNER,
            "kind": "explicit_preference",
            "status": "active",
            "statement": canary,
            "source_evidence_cids": ["c".repeat(64)]
        });
        let auth_fp = authoritative_fingerprint(&entry).unwrap();
        let summary = Probe {
            records: 1,
            authoritative: 1,
            records_digest: rec_fp,
            authoritative_digest: auth_fp,
        };
        let rendered = format!("{summary:?}");
        assert!(!rendered.contains(canary));
    }

    fn snapshot_tree(root: &Path) -> Result<BTreeMap<PathBuf, String>> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) -> Result<()> {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let ty = entry.file_type()?;
                if ty.is_dir() {
                    walk(base, &path, out)?;
                } else if ty.is_file() {
                    let rel = path.strip_prefix(base)?.to_path_buf();
                    out.insert(rel, crate::hash_file(&path)?);
                }
            }
            Ok(())
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out)?;
        Ok(out)
    }

    fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
        store::private_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let path = entry.path();
            let target = dst.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_tree(&path, &target)?;
            } else if entry.file_type()?.is_file() {
                std::fs::copy(&path, &target)?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "needs BURNOS_TEST_MEMORY (data-free runtime), never the user's store"]
    fn probe_verifies_two_origins_deleted_record_and_preference_against_real_runtime() -> Result<()>
    {
        let runtime = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let root = store::fixture();
        assert!(!root.exists());
        let source = root.join("source");
        let source_mem = source.join("memory");

        let shared_text = "The telescope sits by the north window.";
        let deleted_text = "Temporary comet note scheduled for deletion.";
        let pref_text = "I prefer short summaries written in cobalt ink.";

        let mut server = Server::open(&runtime, &source_mem)?;
        let Reply::Saved(user_cid) = server.apply(Operation::Remember(shared_text.into()))? else {
            panic!("expected saved user statement");
        };
        let Reply::Saved(proposal_cid) = server.apply(Operation::Reviewed(shared_text.into()))?
        else {
            panic!("expected saved assistant proposal");
        };
        assert_ne!(
            user_cid, proposal_cid,
            "two origins with identical text must retain distinct identities"
        );

        let Reply::Saved(deleted_cid) = server.apply(Operation::Remember(deleted_text.into()))?
        else {
            panic!("expected saved record to erase");
        };
        let to_erase = server.source_record(&deleted_cid)?;
        assert!(matches!(
            server.apply(Operation::EraseOne(to_erase))?,
            Reply::Removed { verified: true, .. }
        ));

        let Reply::Preference {
            cid: pref_cid,
            active: true,
        } = server.apply(Operation::Remember(pref_text.into()))?
        else {
            panic!("expected active profile preference");
        };
        drop(server);

        let original_bytes = snapshot_tree(&source)?;
        let staged = root.join("staged");
        let staged_mem = staged.join("memory");
        copy_tree(&source, &staged)?;

        let first = probe(&runtime, &staged_mem)?;
        let second = probe(&runtime, &staged_mem)?;
        assert_eq!(first, second);
        assert_eq!(first.records, 3);
        assert_eq!(first.authoritative, 1);

        let mut check = Server::open(&runtime, &staged_mem)?;
        let Reply::Hits(recent) = check.apply(Operation::Recent)? else {
            panic!("expected recent hits");
        };
        assert!(
            recent
                .iter()
                .any(|h| h.id == user_cid && h.text == shared_text && h.kind == Origin::User)
        );
        let Reply::Hits(proposals) = check.apply(Operation::Proposals)? else {
            panic!("expected proposal hits");
        };
        assert!(proposals.iter().any(|h| {
            h.id == proposal_cid && h.text == shared_text && h.kind == Origin::Proposal
        }));
        let Reply::Hits(prefs) = check.apply(Operation::Preferences)? else {
            panic!("expected preferences");
        };
        assert!(prefs.iter().any(|h| h.id == pref_cid && h.text == pref_text));
        let Reply::Review(preview) = check.apply(Operation::Preview("comet".into()))? else {
            panic!("expected preview");
        };
        assert_eq!(preview.count, 0);
        // Mutating the staged copy must change the probe digest.
        let Reply::Saved(_) =
            check.apply(Operation::Remember("An extra note after staging.".into()))?
        else {
            panic!("expected saved extra note");
        };
        drop(check);
        assert_ne!(probe(&runtime, &staged_mem)?, first);

        // Original store bytes must remain completely untouched.
        assert_eq!(snapshot_tree(&source)?, original_bytes);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
