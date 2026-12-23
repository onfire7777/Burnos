use super::*;
use crate::adapters::pdf::PdfLimitation;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize)]
pub struct ResearchDossier {
    pub items: Vec<SourceExtractResult>,
    pub citations: Vec<CitationAnchor>,
    /// Extractive comparison only; never synthesized facts or tool instructions.
    pub comparison_notes: Vec<String>,
}
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SourceExtractResult {
    Extracted(ExtractedSource),
    Inaccessible { url: String, error: AdapterError },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtractedSource {
    pub citation_id: String,
    pub url: String,
    pub title: String,
    pub domain: String,
    pub media_type: String,
    pub injection_flags: Vec<String>,
    pub pdf_limitations: Vec<PdfLimitation>,
    pub truncated: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CitationAnchor {
    pub citation_id: String,
    pub url: String,
    pub title: String,
    pub domain: String,
    pub heading: Option<String>,
    pub page: Option<u32>,
    pub excerpt: String,
    /// Unicode scalar offsets within the normalized section or page.
    pub char_span: (usize, usize),
    pub sha256: String,
}
#[derive(Default)]
pub(super) struct Content {
    pub title: String,
    pub sections: Vec<Section>,
    pub flags: Vec<String>,
    pub limitations: Vec<PdfLimitation>,
    pub truncated: bool,
}
#[derive(Default)]
pub(super) struct Section {
    pub heading: Option<String>,
    pub page: Option<u32>,
    pub text: String,
}
impl Content {
    pub fn cite(
        mut self,
        ep: Endpoint,
        id: String,
        media_type: String,
    ) -> (ExtractedSource, Vec<CitationAnchor>) {
        // Scan rendered text across section boundaries too. Markup and
        // entity encoding can hide a pattern from both per-section and raw scans.
        let mut rendered = self.title.clone();
        for section in &self.sections {
            rendered.push('\n');
            rendered.push_str(&section.text);
        }
        self.flags.extend(scan_untrusted_text(&rendered));
        let title = if self.title.trim().is_empty() {
            ep.domain.clone()
        } else {
            let safe = redact_secrets(&self.title, &[]);
            self.truncated |= safe.chars().nth(240).is_some();
            safe.chars().take(240).collect()
        };
        let mut citations = vec![];
        for section in self.sections {
            if section.text.is_empty() {
                continue;
            }
            let safe = redact_secrets(&section.text, &[]);
            let excerpt = safe.chars().take(320).collect::<String>();
            self.truncated |= excerpt.len() < safe.len();
            let heading = section
                .heading
                .map(|s| redact_secrets(&s, &[]).chars().take(120).collect());
            citations.push(CitationAnchor {
                citation_id: id.clone(),
                url: ep.url.clone(),
                domain: ep.domain.clone(),
                title: title.clone(),
                heading,
                page: section.page,
                char_span: (0, excerpt.chars().count()),
                sha256: crate::hash_bytes(excerpt.as_bytes()),
                excerpt,
            });
        }
        self.flags.sort();
        self.flags.dedup();
        (
            ExtractedSource {
                citation_id: id,
                url: ep.url,
                domain: ep.domain,
                title,
                media_type,
                injection_flags: self.flags,
                pdf_limitations: self.limitations,
                truncated: self.truncated,
            },
            citations,
        )
    }
}
impl ResearchDossier {
    pub(super) fn summarize(&mut self) {
        let mut matches: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for item in &self.items {
            let SourceExtractResult::Extracted(source) = item else {
                continue;
            };
            if !source.injection_flags.is_empty() {
                continue;
            }
            let mut first = true;
            for c in self
                .citations
                .iter()
                .filter(|c| c.citation_id == source.citation_id)
            {
                if first {
                    self.comparison_notes
                        .push(format!("[{}] {}: “{}”", c.citation_id, c.domain, c.excerpt));
                    first = false;
                }
                let ids = matches.entry(&c.excerpt).or_default();
                if !ids.contains(&c.citation_id.as_str()) {
                    ids.push(&c.citation_id);
                }
            }
        }
        for (text, ids) in matches.into_iter().filter(|(_, v)| v.len() > 1).take(5) {
            self.comparison_notes
                .push(format!("Identical excerpt [{}]: “{text}”", ids.join("] [")));
        }
    }
}
