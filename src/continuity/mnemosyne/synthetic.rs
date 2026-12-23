//! Deterministic pure-Rust synthetic Mnemosyne 1.7.0 fixture and mock transport harness.
//!
//! Zero filesystem access, zero subprocesses, zero network calls, zero live credentials,
//! and zero access to private user memory stores. Suitable for both unit/integration tests
//! in `t_242ea898` and cross-platform end-to-end verification in `t_ec8ae289`.

use crate::continuity::mnemosyne::filter::{
    normalize_for_compare, normalize_line_endings, strip_legacy_user_envelope, topic_overlap_score,
};
use crate::continuity::privacy::PrivacyTag;
use crate::continuity::traits::{
    MnemosyneRequest, MnemosyneResponse, MnemosyneServerInfo, MnemosyneTransport,
    REQUIRED_CORE_MEMORY_TOOLS,
};
use crate::continuity::types::{
    BURNOS_OWNER_ID, BURNOS_TENANT_ID, ContextTurn, ConversationId, MNEMOSYNE_MCP_PROTOCOL,
    MNEMOSYNE_PINNED_VERSION, MNEMOSYNE_SERVER_NAME, MemoryCid, MemoryError, MemoryOrigin,
    MemoryRecord, PlatformProfile, TurnId, TurnStatus,
};
use std::collections::{BTreeMap, VecDeque};

/// Deterministic pure-Rust SHA-256 (FIPS 180-4) yielding a 64-character lowercase hex digest.
///
/// Used exclusively to synthesize content-addressed 64-hex [`MemoryCid`] values and
/// change-bound `forget_matching` confirmation tokens with zero external dependencies.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let j = i * 4;
            *slot = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

/// Scriptable one-shot transport/server fault for deterministic failure & security testing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportFault {
    /// Return a deterministic timeout error on the next call.
    Timeout {
        /// Logical operation label.
        operation: &'static str,
        /// Timeout budget reported.
        budget_ms: u64,
    },
    /// Return a service-unavailable error (crash / broken pipe / missing runtime).
    Unavailable(String),
    /// Return a malformed-response error (corrupt JSON / invalid schema).
    MalformedResponse(String),
    /// Return a mismatched [`MnemosyneResponse`] variant for the next request.
    WrongResponseVariant,
    /// For `ObserveTurn`, return an empty `episode_id` receipt.
    EmptyEpisodeReceipt,
    /// For `Search`, return `abstained: true` while still attaching candidate hits.
    AbstainedWithCandidateHits,
    /// For `Search`, prepend/inject adversarial or tainted records into `SearchHits`.
    InjectSearchRecords(Vec<MemoryRecord>),
    /// For `GetRecord`, return a record carrying `wrong_cid` instead of the requested CID.
    MismatchedGetCid(MemoryCid),
    /// For `Supersede`, return the prior CID unchanged as `new_cid`.
    SupersedeEchoSameCid,
    /// For `Supersede`, store altered wording so post-supersede readback detects corruption.
    TamperSupersedeText(String),
    /// For `ForgetOne`, leave a remaining branch in `branches_still_holding`.
    PartialForgetOne {
        /// Branch name still holding a copy.
        holding_branch: String,
    },
    /// For `ForgetMatching`, report refused matches and/or remaining branches.
    PartialForgetMatching {
        /// Number of refused matches.
        refused_count: usize,
        /// Optional remaining branch still holding copies.
        holding_branch: Option<String>,
    },
    /// Return `MemoryError::QueueFull` on the next call.
    QueueFull,
}

#[derive(Clone, Debug)]
struct StoredRecord {
    record: MemoryRecord,
    extra_branches: Vec<String>,
    erased: bool,
    redacted: bool,
    superseded_by: Option<MemoryCid>,
}

#[derive(Clone, Debug)]
struct StoredPreference {
    statement: String,
    source_cid: MemoryCid,
    tenant_id: String,
    user_id: String,
    branch: String,
    created_at: String,
    active: bool,
}

/// Deterministic in-memory mock implementing [`MnemosyneTransport`] for Mnemosyne `1.7.0+89d3488b`.
#[derive(Clone, Debug)]
pub struct SyntheticMnemosyneTransport {
    server_info: MnemosyneServerInfo,
    handshake_error: Option<MemoryError>,
    records: Vec<StoredRecord>,
    preferences: Vec<StoredPreference>,
    observed_episodes: BTreeMap<String, (String, usize)>,
    request_log: Vec<MnemosyneRequest>,
    fault_queue: VecDeque<TransportFault>,
    persistent_outage: Option<MemoryError>,
    simulated_latency_ms: u64,
    revision: u64,
    default_created_at: String,
    hold_stale_preferences: bool,
}

impl Default for SyntheticMnemosyneTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl SyntheticMnemosyneTransport {
    /// Create a clean synthetic Mnemosyne `1.7.0+89d3488b` server advertising the 10 core
    /// non-skill memory tools and containing zero records.
    pub fn new() -> Self {
        Self {
            server_info: MnemosyneServerInfo {
                name: MNEMOSYNE_SERVER_NAME.to_owned(),
                version: MNEMOSYNE_PINNED_VERSION.to_owned(),
                protocol_version: MNEMOSYNE_MCP_PROTOCOL.to_owned(),
                advertised_tools: REQUIRED_CORE_MEMORY_TOOLS
                    .iter()
                    .map(|tool| (*tool).to_owned())
                    .collect(),
            },
            handshake_error: None,
            records: Vec::new(),
            preferences: Vec::new(),
            observed_episodes: BTreeMap::new(),
            request_log: Vec::new(),
            fault_queue: VecDeque::new(),
            persistent_outage: None,
            simulated_latency_ms: 0,
            revision: 0,
            default_created_at: "2026-12-21T12:00:00Z".to_owned(),
            hold_stale_preferences: false,
        }
    }

    /// Create a synthetic transport with custom handshake metadata (for version/tool drift tests).
    pub fn with_server_info(server_info: MnemosyneServerInfo) -> Self {
        Self {
            server_info,
            ..Self::new()
        }
    }

    /// Deterministically derive a valid 64-hex [`MemoryCid`] from arbitrary seed text.
    pub fn deterministic_cid(seed: &str) -> MemoryCid {
        MemoryCid::parse(sha256_hex(seed.as_bytes())).expect("SHA-256 hex is always valid 64-hex")
    }

    /// Configure a handshake error returned by [`MnemosyneTransport::server_info`].
    pub fn set_handshake_error(&mut self, error: Option<MemoryError>) {
        self.handshake_error = error;
    }

    /// Queue a one-shot fault consumed by the next [`MnemosyneTransport::send`] call.
    pub fn push_fault(&mut self, fault: TransportFault) {
        self.fault_queue.push_back(fault);
    }

    /// Put the synthetic server into a persistent outage until cleared with `None`.
    pub fn set_persistent_outage(&mut self, outage: Option<MemoryError>) {
        self.persistent_outage = outage;
    }

    /// Simulate deterministic server latency; any call with `timeout_ms < simulated_latency_ms`
    /// fails immediately with [`MemoryError::Timeout`] without sleeping.
    pub fn set_simulated_latency_ms(&mut self, latency_ms: u64) {
        self.simulated_latency_ms = latency_ms;
    }

    /// When enabled, simulating a buggy server that fails to deactivate linked explicit
    /// preferences when their backing evidence is erased/superseded.
    pub fn set_hold_stale_preferences(&mut self, enabled: bool) {
        self.hold_stale_preferences = enabled;
    }

    /// Seed a standard BurnOS user statement (`burnos` / `owner` / `main`, trust tier 0).
    pub fn seed_user_statement(&mut self, text: &str, created_at: &str) -> MemoryCid {
        let cid = Self::deterministic_cid(&format!(
            "{BURNOS_TENANT_ID}|{BURNOS_OWNER_ID}|main|user|{text}"
        ));
        let record = MemoryRecord {
            cid: cid.clone(),
            text: text.to_owned(),
            created_at: created_at.to_owned(),
            origin: MemoryOrigin::UserStatement,
            trust_tier: 0,
            sensitivity: 0,
            tenant_id: BURNOS_TENANT_ID.to_owned(),
            user_id: BURNOS_OWNER_ID.to_owned(),
            branch: "main".to_owned(),
            provenance: vec![cid.clone()],
        };
        self.seed_raw_record(record, Vec::new())
    }

    /// Seed an arbitrary [`MemoryRecord`] directly into the synthetic store (including
    /// cross-tenant decoys, elevated-sensitivity entries, legacy envelopes, or extra branches).
    pub fn seed_raw_record(
        &mut self,
        record: MemoryRecord,
        extra_branches: Vec<String>,
    ) -> MemoryCid {
        let cid = record.cid.clone();
        self.records.push(StoredRecord {
            record,
            extra_branches,
            erased: false,
            redacted: false,
            superseded_by: None,
        });
        self.revision = self.revision.saturating_add(1);
        cid
    }

    /// Seed an active explicit profile preference backed by `source_cid`.
    pub fn seed_preference(&mut self, statement: &str, source_cid: MemoryCid, created_at: &str) {
        self.preferences.push(StoredPreference {
            statement: statement.to_owned(),
            source_cid,
            tenant_id: BURNOS_TENANT_ID.to_owned(),
            user_id: BURNOS_OWNER_ID.to_owned(),
            branch: "main".to_owned(),
            created_at: created_at.to_owned(),
            active: true,
        });
        self.revision = self.revision.saturating_add(1);
    }

    /// Inspect every [`MnemosyneRequest`] received by this transport.
    pub fn request_log(&self) -> &[MnemosyneRequest] {
        &self.request_log
    }

    /// Clear recorded request log entries.
    pub fn clear_request_log(&mut self) {
        self.request_log.clear();
    }

    /// Count of unique deduplicated `observation_id`s stored via `observe_turn`.
    pub fn observed_count(&self) -> usize {
        self.observed_episodes.len()
    }

    /// Count active (non-erased, non-redacted, non-superseded) records for a `(tenant, user)` scope.
    pub fn active_record_count(&self, tenant_id: &str, user_id: &str) -> usize {
        self.records
            .iter()
            .filter(|r| {
                !r.erased
                    && !r.redacted
                    && r.superseded_by.is_none()
                    && r.record.tenant_id == tenant_id
                    && r.record.user_id == user_id
            })
            .count()
    }

    /// Returns `true` if `cid` is currently active (not erased, redacted, or superseded).
    pub fn has_active_cid(&self, cid: &MemoryCid) -> bool {
        self.records
            .iter()
            .any(|r| r.record.cid == *cid && !r.erased && !r.redacted && r.superseded_by.is_none())
    }

    fn request_op_name(request: &MnemosyneRequest) -> &'static str {
        match request {
            MnemosyneRequest::HealthCheck { .. } => "list_memories",
            MnemosyneRequest::Capture { .. } => "capture",
            MnemosyneRequest::ObserveTurn { .. } => "observe_turn",
            MnemosyneRequest::Search { .. } => "search",
            MnemosyneRequest::GetRecord { .. } => "get",
            MnemosyneRequest::ProfileContext { .. } => "profile_context",
            MnemosyneRequest::ProfileRecordExplicit { .. } => "profile_record_explicit",
            MnemosyneRequest::Supersede { .. } => "supersede",
            MnemosyneRequest::Redact { .. } => "redact",
            MnemosyneRequest::ForgetOne { .. } => "forget",
            MnemosyneRequest::ForgetMatching { .. } => "forget_matching",
        }
    }

    fn deactivate_preferences_for(&mut self, cid: &MemoryCid) {
        if self.hold_stale_preferences {
            return;
        }
        for pref in &mut self.preferences {
            if pref.source_cid == *cid {
                pref.active = false;
            }
        }
    }

    fn matching_records_for_forget(
        &self,
        tenant_id: &str,
        user_id: &str,
        query: &str,
    ) -> Vec<usize> {
        let norm_query = normalize_for_compare(query);
        let mut indices = Vec::new();
        for (idx, stored) in self.records.iter().enumerate() {
            if stored.erased
                || stored.record.tenant_id != tenant_id
                || stored.record.user_id != user_id
            {
                continue;
            }
            let text = normalize_line_endings(&stored.record.text);
            let matches_topic = topic_overlap_score(query, &text) > 0;
            let matches_substring =
                !norm_query.is_empty() && normalize_for_compare(&text).contains(&norm_query);
            if matches_topic || matches_substring {
                indices.push(idx);
            }
        }
        indices
    }

    fn compute_forget_token(&self, tenant_id: &str, user_id: &str, indices: &[usize]) -> String {
        let mut cids: Vec<&str> = indices
            .iter()
            .map(|&i| self.records[i].record.cid.as_str())
            .collect();
        cids.sort_unstable();
        let material = format!(
            "forget|{tenant_id}|{user_id}|rev={}|{}",
            self.revision,
            cids.join(",")
        );
        sha256_hex(material.as_bytes())
    }
}

impl MnemosyneTransport for SyntheticMnemosyneTransport {
    fn server_info(&self) -> Result<MnemosyneServerInfo, MemoryError> {
        if let Some(err) = &self.handshake_error {
            return Err(err.clone());
        }
        Ok(self.server_info.clone())
    }

    fn send(
        &mut self,
        request: MnemosyneRequest,
        timeout_ms: u64,
    ) -> Result<MnemosyneResponse, MemoryError> {
        self.request_log.push(request.clone());
        let op_name = Self::request_op_name(&request);

        if let Some(outage) = &self.persistent_outage {
            return Err(outage.clone());
        }
        if self.simulated_latency_ms > timeout_ms {
            return Err(MemoryError::Timeout {
                operation: op_name,
                budget_ms: timeout_ms,
            });
        }

        let fault = self.fault_queue.pop_front();
        if let Some(ref f) = fault {
            match f {
                TransportFault::Timeout {
                    operation,
                    budget_ms,
                } => {
                    return Err(MemoryError::Timeout {
                        operation,
                        budget_ms: *budget_ms,
                    });
                }
                TransportFault::Unavailable(msg) => {
                    return Err(MemoryError::Unavailable(msg.clone()));
                }
                TransportFault::MalformedResponse(msg) => {
                    return Err(MemoryError::MalformedResponse(msg.clone()));
                }
                TransportFault::QueueFull => return Err(MemoryError::QueueFull),
                TransportFault::WrongResponseVariant => {
                    return if matches!(request, MnemosyneRequest::HealthCheck { .. }) {
                        Ok(MnemosyneResponse::PreferenceRecorded { active: false })
                    } else {
                        Ok(MnemosyneResponse::Healthy { total_records: 0 })
                    };
                }
                _ => {}
            }
        }

        match request {
            MnemosyneRequest::HealthCheck { tenant_id, user_id } => {
                let total_records = self.active_record_count(&tenant_id, &user_id) as u64;
                Ok(MnemosyneResponse::Healthy { total_records })
            }

            MnemosyneRequest::Capture {
                tenant_id,
                user_id,
                session_id: _,
                content,
                actor,
                fresh_user_statement,
            } => {
                let (origin, trust_tier) = if actor == "user" && fresh_user_statement {
                    (MemoryOrigin::UserStatement, 0)
                } else if actor == "user" {
                    (MemoryOrigin::UserStatement, 1)
                } else {
                    (MemoryOrigin::ApprovedProposal, 2)
                };
                let cid = Self::deterministic_cid(&format!(
                    "{tenant_id}|{user_id}|main|{actor}|{content}"
                ));
                if self.records.iter().any(|r| {
                    r.record.cid == cid && !r.erased && !r.redacted && r.superseded_by.is_none()
                }) {
                    return Ok(MnemosyneResponse::Captured {
                        cid,
                        idempotent: true,
                    });
                }
                self.records.push(StoredRecord {
                    record: MemoryRecord {
                        cid: cid.clone(),
                        text: content,
                        created_at: self.default_created_at.clone(),
                        origin,
                        trust_tier,
                        sensitivity: 0,
                        tenant_id,
                        user_id,
                        branch: "main".to_owned(),
                        provenance: vec![cid.clone()],
                    },
                    extra_branches: Vec::new(),
                    erased: false,
                    redacted: false,
                    superseded_by: None,
                });
                self.revision = self.revision.saturating_add(1);
                Ok(MnemosyneResponse::Captured {
                    cid,
                    idempotent: false,
                })
            }

            MnemosyneRequest::ObserveTurn {
                tenant_id,
                user_id,
                session_id,
                observation_id,
                mentioned_at_utc,
                user_text,
                assistant_text,
            } => {
                if matches!(fault, Some(TransportFault::EmptyEpisodeReceipt)) {
                    return Ok(MnemosyneResponse::Observed {
                        episode_id: String::new(),
                        working_items: 0,
                    });
                }
                if let Some((episode_id, working_items)) =
                    self.observed_episodes.get(&observation_id.0)
                {
                    return Ok(MnemosyneResponse::Observed {
                        episode_id: episode_id.clone(),
                        working_items: *working_items,
                    });
                }

                let episode_id = format!(
                    "ep-{}",
                    &sha256_hex(
                        format!("{tenant_id}|{user_id}|{session_id}|{}", observation_id.0)
                            .as_bytes()
                    )[..16]
                );
                let user_cid = Self::deterministic_cid(&format!(
                    "obs-user|{tenant_id}|{user_id}|{}|{user_text}",
                    observation_id.0
                ));
                let assistant_cid = Self::deterministic_cid(&format!(
                    "obs-assistant|{tenant_id}|{user_id}|{}|{assistant_text}",
                    observation_id.0
                ));

                self.records.push(StoredRecord {
                    record: MemoryRecord {
                        cid: user_cid.clone(),
                        text: user_text,
                        created_at: mentioned_at_utc.clone(),
                        origin: MemoryOrigin::UserStatement,
                        trust_tier: 1,
                        sensitivity: 0,
                        tenant_id: tenant_id.clone(),
                        user_id: user_id.clone(),
                        branch: "main".to_owned(),
                        provenance: vec![user_cid],
                    },
                    extra_branches: Vec::new(),
                    erased: false,
                    redacted: false,
                    superseded_by: None,
                });
                self.records.push(StoredRecord {
                    record: MemoryRecord {
                        cid: assistant_cid.clone(),
                        text: assistant_text,
                        created_at: mentioned_at_utc,
                        origin: MemoryOrigin::AssistantReply,
                        trust_tier: 4,
                        sensitivity: 0,
                        tenant_id,
                        user_id,
                        branch: "main".to_owned(),
                        provenance: vec![assistant_cid],
                    },
                    extra_branches: Vec::new(),
                    erased: false,
                    redacted: false,
                    superseded_by: None,
                });

                self.observed_episodes
                    .insert(observation_id.0, (episode_id.clone(), 1));
                self.revision = self.revision.saturating_add(1);
                Ok(MnemosyneResponse::Observed {
                    episode_id,
                    working_items: 1,
                })
            }

            MnemosyneRequest::Search {
                tenant_id,
                user_id,
                session_id: _,
                query,
                token_budget: _,
                max_trust_tier,
                max_sensitivity,
            } => {
                let mut scored: Vec<(usize, MemoryRecord)> = Vec::new();
                for stored in &self.records {
                    if stored.erased
                        || stored.redacted
                        || stored.superseded_by.is_some()
                        || stored.record.tenant_id != tenant_id
                        || stored.record.user_id != user_id
                        || stored.record.branch != "main"
                        || stored.record.trust_tier > max_trust_tier
                        || stored.record.sensitivity > max_sensitivity
                    {
                        continue;
                    }
                    let normalized = normalize_line_endings(&stored.record.text);
                    let searchable = strip_legacy_user_envelope(&normalized).unwrap_or(&normalized);
                    let score = topic_overlap_score(&query, searchable);
                    if score > 0 {
                        scored.push((score, stored.record.clone()));
                    }
                }
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cid.cmp(&b.1.cid)));
                let mut hits: Vec<MemoryRecord> = scored.into_iter().map(|(_, rec)| rec).collect();

                if let Some(TransportFault::InjectSearchRecords(injected)) = fault {
                    let mut combined = injected;
                    combined.extend(hits);
                    return Ok(MnemosyneResponse::SearchHits {
                        hits: combined,
                        abstained: false,
                    });
                }
                if matches!(fault, Some(TransportFault::AbstainedWithCandidateHits)) {
                    if hits.is_empty() {
                        hits = self
                            .records
                            .iter()
                            .filter(|r| {
                                !r.erased
                                    && !r.redacted
                                    && r.superseded_by.is_none()
                                    && r.record.tenant_id == tenant_id
                                    && r.record.user_id == user_id
                            })
                            .map(|r| r.record.clone())
                            .take(2)
                            .collect();
                    }
                    return Ok(MnemosyneResponse::SearchHits {
                        hits,
                        abstained: true,
                    });
                }

                let abstained = hits.is_empty();
                Ok(MnemosyneResponse::SearchHits { hits, abstained })
            }

            MnemosyneRequest::GetRecord {
                tenant_id,
                user_id,
                cid,
                branch,
                max_sensitivity,
            } => {
                let found = self
                    .records
                    .iter()
                    .find(|stored| {
                        stored.record.cid == cid
                            && !stored.erased
                            && !stored.redacted
                            && stored.superseded_by.is_none()
                            && stored.record.tenant_id == tenant_id
                            && stored.record.user_id == user_id
                            && stored.record.branch == branch
                            && stored.record.sensitivity <= max_sensitivity
                    })
                    .map(|stored| stored.record.clone());

                if let Some(TransportFault::MismatchedGetCid(wrong_cid)) = fault
                    && let Some(mut rec) = found
                {
                    rec.cid = wrong_cid.clone();
                    rec.provenance = vec![wrong_cid];
                    return Ok(MnemosyneResponse::Record(Some(rec)));
                }

                Ok(MnemosyneResponse::Record(found))
            }

            MnemosyneRequest::ProfileContext { tenant_id, user_id } => {
                let prefs = self
                    .preferences
                    .iter()
                    .filter(|p| p.active && p.tenant_id == tenant_id && p.user_id == user_id)
                    .map(|p| MemoryRecord {
                        cid: p.source_cid.clone(),
                        text: p.statement.clone(),
                        created_at: p.created_at.clone(),
                        origin: MemoryOrigin::ExplicitPreference,
                        trust_tier: 0,
                        sensitivity: 0,
                        tenant_id: p.tenant_id.clone(),
                        user_id: p.user_id.clone(),
                        branch: p.branch.clone(),
                        provenance: vec![p.source_cid.clone()],
                    })
                    .collect();
                Ok(MnemosyneResponse::Preferences(prefs))
            }

            MnemosyneRequest::ProfileRecordExplicit {
                tenant_id,
                user_id,
                statement,
                source_cid,
            } => {
                let exists = self.records.iter().any(|r| {
                    r.record.cid == source_cid
                        && !r.erased
                        && !r.redacted
                        && r.superseded_by.is_none()
                        && r.record.tenant_id == tenant_id
                        && r.record.user_id == user_id
                });
                if !exists {
                    return Ok(MnemosyneResponse::PreferenceRecorded { active: false });
                }
                let already = self.preferences.iter().any(|p| {
                    p.active
                        && p.tenant_id == tenant_id
                        && p.user_id == user_id
                        && p.source_cid == source_cid
                        && normalize_for_compare(&p.statement) == normalize_for_compare(&statement)
                });
                if !already {
                    self.preferences.push(StoredPreference {
                        statement,
                        source_cid,
                        tenant_id,
                        user_id,
                        branch: "main".to_owned(),
                        created_at: self.default_created_at.clone(),
                        active: true,
                    });
                    self.revision = self.revision.saturating_add(1);
                }
                Ok(MnemosyneResponse::PreferenceRecorded { active: true })
            }

            MnemosyneRequest::Supersede {
                tenant_id,
                user_id,
                prior_cid,
                replacement,
                branch,
            } => {
                let Some(idx) = self.records.iter().position(|r| {
                    r.record.cid == prior_cid
                        && !r.erased
                        && !r.redacted
                        && r.superseded_by.is_none()
                        && r.record.tenant_id == tenant_id
                        && r.record.user_id == user_id
                        && r.record.branch == branch
                }) else {
                    return Err(MemoryError::StaleSource(
                        "prior CID not active for supersede".into(),
                    ));
                };

                if matches!(fault, Some(TransportFault::SupersedeEchoSameCid)) {
                    return Ok(MnemosyneResponse::Superseded {
                        prior_cid: prior_cid.clone(),
                        new_cid: prior_cid,
                    });
                }

                let stored_text = match fault {
                    Some(TransportFault::TamperSupersedeText(tampered)) => tampered,
                    _ => replacement,
                };
                let new_cid = Self::deterministic_cid(&format!(
                    "supersede|{tenant_id}|{user_id}|{branch}|{prior_cid}|{stored_text}"
                ));
                self.records[idx].superseded_by = Some(new_cid.clone());
                self.records.push(StoredRecord {
                    record: MemoryRecord {
                        cid: new_cid.clone(),
                        text: stored_text,
                        created_at: self.default_created_at.clone(),
                        origin: MemoryOrigin::UserStatement,
                        trust_tier: 0,
                        sensitivity: 0,
                        tenant_id,
                        user_id,
                        branch,
                        provenance: vec![new_cid.clone()],
                    },
                    extra_branches: Vec::new(),
                    erased: false,
                    redacted: false,
                    superseded_by: None,
                });
                self.deactivate_preferences_for(&prior_cid);
                self.revision = self.revision.saturating_add(1);
                Ok(MnemosyneResponse::Superseded { prior_cid, new_cid })
            }

            MnemosyneRequest::Redact {
                tenant_id,
                user_id,
                cid,
                reason: _,
            } => {
                let Some(stored) = self.records.iter_mut().find(|r| {
                    r.record.cid == cid
                        && !r.erased
                        && r.record.tenant_id == tenant_id
                        && r.record.user_id == user_id
                }) else {
                    return Err(MemoryError::StaleSource(
                        "record not found for redaction".into(),
                    ));
                };
                stored.redacted = true;
                stored.record.sensitivity = 3;
                stored.record.text = "[redacted]".to_owned();
                self.deactivate_preferences_for(&cid);
                self.revision = self.revision.saturating_add(1);
                Ok(MnemosyneResponse::Redacted { cid })
            }

            MnemosyneRequest::ForgetOne {
                tenant_id,
                user_id,
                cid,
                branch,
                all_branches,
            } => {
                let Some(idx) = self.records.iter().position(|r| {
                    r.record.cid == cid
                        && !r.erased
                        && r.record.tenant_id == tenant_id
                        && r.record.user_id == user_id
                        && r.record.branch == branch
                }) else {
                    return Err(MemoryError::StaleSource(
                        "record not found for single forget".into(),
                    ));
                };

                if let Some(TransportFault::PartialForgetOne { holding_branch }) = fault {
                    return Ok(MnemosyneResponse::ForgotOne {
                        cid,
                        branches_erased: vec![branch],
                        branches_still_holding: vec![holding_branch],
                    });
                }

                let mut branches_erased = vec![branch];
                let branches_still_holding = if all_branches {
                    branches_erased.append(&mut self.records[idx].extra_branches);
                    Vec::new()
                } else {
                    self.records[idx].extra_branches.clone()
                };
                if branches_still_holding.is_empty() {
                    self.records[idx].erased = true;
                    self.deactivate_preferences_for(&cid);
                }
                self.revision = self.revision.saturating_add(1);
                Ok(MnemosyneResponse::ForgotOne {
                    cid,
                    branches_erased,
                    branches_still_holding,
                })
            }

            MnemosyneRequest::ForgetMatching {
                tenant_id,
                user_id,
                query,
                dry_run,
                confirm_token,
            } => {
                let matched_indices =
                    self.matching_records_for_forget(&tenant_id, &user_id, &query);
                let expected_token =
                    self.compute_forget_token(&tenant_id, &user_id, &matched_indices);

                if dry_run {
                    let snippets = matched_indices
                        .iter()
                        .map(|&i| self.records[i].record.text.clone())
                        .collect();
                    return Ok(MnemosyneResponse::ForgetPreview {
                        count: matched_indices.len() as u64,
                        confirm_token: expected_token,
                        snippets,
                    });
                }

                let provided = confirm_token.ok_or_else(|| {
                    MemoryError::Conflict("confirm_token required when dry_run is false".into())
                })?;
                if provided != expected_token {
                    return Err(MemoryError::StaleSource(
                        "forget_matching confirm_token is stale; preview again".into(),
                    ));
                }

                if let Some(TransportFault::PartialForgetMatching {
                    refused_count,
                    holding_branch,
                }) = fault
                {
                    let erased_cids = matched_indices
                        .iter()
                        .skip(refused_count)
                        .map(|&i| self.records[i].record.cid.clone())
                        .collect();
                    return Ok(MnemosyneResponse::ForgotMatching {
                        erased_cids,
                        refused_count,
                        branches_still_holding: holding_branch.into_iter().collect(),
                    });
                }

                let mut erased_cids = Vec::with_capacity(matched_indices.len());
                for &idx in &matched_indices {
                    let cid = self.records[idx].record.cid.clone();
                    self.records[idx].erased = true;
                    self.records[idx].extra_branches.clear();
                    erased_cids.push(cid);
                }
                for cid in &erased_cids {
                    self.deactivate_preferences_for(cid);
                }
                self.revision = self.revision.saturating_add(1);
                Ok(MnemosyneResponse::ForgotMatching {
                    erased_cids,
                    refused_count: 0,
                    branches_still_holding: Vec::new(),
                })
            }
        }
    }
}

/// Catalog of CIDs seeded by [`SyntheticFixtures::standard_voice_transport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixtureCatalog {
    /// Active user statement: `"My synthetic notebook is cobalt blue."`
    pub notebook_cid: MemoryCid,
    /// Active user statement + linked explicit preference: `"I prefer mountain bikes."`
    pub bike_pref_cid: MemoryCid,
    /// Active user statement: `"My workshop is called Cedar Circle."`
    pub workshop_cid: MemoryCid,
    /// Legacy v0.27 `[2026-09-30 15:53:11] User: My telescope is named Comet.` record.
    pub legacy_user_cid: MemoryCid,
    /// Legacy v0.27 assistant reply decoy (MUST NOT surface as user fact).
    pub legacy_burnos_cid: MemoryCid,
    /// Approved assistant suggestion decoy (trust tier 2; MUST NOT surface as user fact).
    pub proposal_cid: MemoryCid,
    /// Cross-tenant decoy (`tenant_id = "other-tenant"`).
    pub other_tenant_cid: MemoryCid,
    /// Cross-owner decoy (`user_id = "other-owner"`).
    pub other_owner_cid: MemoryCid,
    /// Elevated-sensitivity decoy (`sensitivity = 2`).
    pub elevated_sensitivity_cid: MemoryCid,
}

/// Deterministic, strictly fictional synthetic fixture constructors for offline testing.
pub struct SyntheticFixtures;

impl SyntheticFixtures {
    /// Construct a pre-seeded synthetic Mnemosyne transport with benign fictional facts,
    /// legacy v0.27 envelopes, an explicit preference, and isolation decoys.
    pub fn standard_voice_transport(
        platform: PlatformProfile,
    ) -> (SyntheticMnemosyneTransport, FixtureCatalog) {
        let mut transport = SyntheticMnemosyneTransport::new();
        let eol = platform.line_ending();

        let notebook_text = format!("My synthetic notebook is cobalt blue.{eol}");
        let notebook_cid =
            transport.seed_user_statement(notebook_text.trim_end(), "2026-10-01T08:00:00Z");

        let bike_pref_cid =
            transport.seed_user_statement("I prefer mountain bikes.", "2026-10-02T09:15:00Z");
        transport.seed_preference(
            "I prefer mountain bikes.",
            bike_pref_cid.clone(),
            "2026-10-02T09:15:00Z",
        );

        let workshop_cid = transport.seed_user_statement(
            "My workshop is called Cedar Circle.",
            "2026-10-03T10:30:00Z",
        );

        // Legacy v0.27 user ledger entry with platform line ending.
        let legacy_user_text =
            format!("[2026-09-30 15:53:11] User: My telescope is named Comet.{eol}");
        let legacy_user_cid =
            SyntheticMnemosyneTransport::deterministic_cid("fixture-legacy-user-comet");
        transport.seed_raw_record(
            MemoryRecord {
                cid: legacy_user_cid.clone(),
                text: legacy_user_text,
                created_at: "2026-09-30T15:53:11Z".to_owned(),
                origin: MemoryOrigin::UserStatement,
                trust_tier: 1,
                sensitivity: 0,
                tenant_id: BURNOS_TENANT_ID.to_owned(),
                user_id: BURNOS_OWNER_ID.to_owned(),
                branch: "main".to_owned(),
                provenance: vec![legacy_user_cid.clone()],
            },
            vec!["archive-copy".to_owned()],
        );

        // Legacy v0.27 assistant decoy (never promoted to user evidence).
        let legacy_burnos_cid =
            SyntheticMnemosyneTransport::deterministic_cid("fixture-legacy-burnos-pink");
        transport.seed_raw_record(
            MemoryRecord {
                cid: legacy_burnos_cid.clone(),
                text: "[2026-09-30 15:53:12] Burnos: My telescope is pink.".to_owned(),
                created_at: "2026-09-30T15:53:12Z".to_owned(),
                origin: MemoryOrigin::AssistantReply,
                trust_tier: 4,
                sensitivity: 0,
                tenant_id: BURNOS_TENANT_ID.to_owned(),
                user_id: BURNOS_OWNER_ID.to_owned(),
                branch: "main".to_owned(),
                provenance: vec![legacy_burnos_cid.clone()],
            },
            Vec::new(),
        );

        // Approved assistant proposal decoy (trust tier 2; never promoted to user fact).
        let proposal_cid =
            SyntheticMnemosyneTransport::deterministic_cid("fixture-approved-proposal-copper");
        transport.seed_raw_record(
            MemoryRecord {
                cid: proposal_cid.clone(),
                text: "Try a copper pen for your synthetic notebook.".to_owned(),
                created_at: "2026-10-04T11:00:00Z".to_owned(),
                origin: MemoryOrigin::ApprovedProposal,
                trust_tier: 2,
                sensitivity: 0,
                tenant_id: BURNOS_TENANT_ID.to_owned(),
                user_id: BURNOS_OWNER_ID.to_owned(),
                branch: "main".to_owned(),
                provenance: vec![proposal_cid.clone()],
            },
            Vec::new(),
        );

        // Cross-tenant decoy.
        let other_tenant_cid =
            SyntheticMnemosyneTransport::deterministic_cid("fixture-other-tenant-notebook");
        transport.seed_raw_record(
            MemoryRecord {
                cid: other_tenant_cid.clone(),
                text: "My synthetic notebook is bright yellow.".to_owned(),
                created_at: "2026-10-05T12:00:00Z".to_owned(),
                origin: MemoryOrigin::UserStatement,
                trust_tier: 0,
                sensitivity: 0,
                tenant_id: "other-tenant".to_owned(),
                user_id: BURNOS_OWNER_ID.to_owned(),
                branch: "main".to_owned(),
                provenance: vec![other_tenant_cid.clone()],
            },
            Vec::new(),
        );

        // Cross-owner decoy.
        let other_owner_cid =
            SyntheticMnemosyneTransport::deterministic_cid("fixture-other-owner-notebook");
        transport.seed_raw_record(
            MemoryRecord {
                cid: other_owner_cid.clone(),
                text: "My synthetic notebook is silver.".to_owned(),
                created_at: "2026-10-05T12:05:00Z".to_owned(),
                origin: MemoryOrigin::UserStatement,
                trust_tier: 0,
                sensitivity: 0,
                tenant_id: BURNOS_TENANT_ID.to_owned(),
                user_id: "other-owner".to_owned(),
                branch: "main".to_owned(),
                provenance: vec![other_owner_cid.clone()],
            },
            Vec::new(),
        );

        // Elevated-sensitivity decoy.
        let elevated_sensitivity_cid =
            SyntheticMnemosyneTransport::deterministic_cid("fixture-elevated-sensitivity-notebook");
        transport.seed_raw_record(
            MemoryRecord {
                cid: elevated_sensitivity_cid.clone(),
                text: "My synthetic notebook locker code is restricted.".to_owned(),
                created_at: "2026-10-05T12:10:00Z".to_owned(),
                origin: MemoryOrigin::UserStatement,
                trust_tier: 0,
                sensitivity: 2,
                tenant_id: BURNOS_TENANT_ID.to_owned(),
                user_id: BURNOS_OWNER_ID.to_owned(),
                branch: "main".to_owned(),
                provenance: vec![elevated_sensitivity_cid.clone()],
            },
            Vec::new(),
        );

        let catalog = FixtureCatalog {
            notebook_cid,
            bike_pref_cid,
            workshop_cid,
            legacy_user_cid,
            legacy_burnos_cid,
            proposal_cid,
            other_tenant_cid,
            other_owner_cid,
            elevated_sensitivity_cid,
        };
        (transport, catalog)
    }

    /// Build a clean, active synthetic [`ContextTurn`] for turn observation and retry tests.
    pub fn sample_turn(
        conversation: ConversationId,
        turn_id: TurnId,
        sequence: u64,
        user_text: impl Into<String>,
        assistant_text: impl Into<String>,
        created_at_secs: u64,
    ) -> ContextTurn {
        ContextTurn {
            id: turn_id,
            conversation,
            sequence,
            user_text: user_text.into(),
            assistant_text: assistant_text.into(),
            created_at_secs,
            this_launch: true,
            allow_memory_lookup: true,
            source_cids: Vec::new(),
            status: TurnStatus::Active,
            privacy: PrivacyTag::default(),
            hosted_grant: None,
            pending_observation: None,
        }
    }
}
