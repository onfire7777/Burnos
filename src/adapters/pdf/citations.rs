use super::*;
use crate::hash_bytes;

impl PdfExtractDocument {
    /// Return bounded exact excerpts, including matches beyond the page preview.
    pub fn search_citations(&self, term: &str) -> Vec<PdfCitationAnchor> {
        if term.trim().is_empty() || term.len() > 128 {
            return vec![];
        }
        let Ok(pattern) = regex::RegexBuilder::new(&regex::escape(term))
            .case_insensitive(true)
            .build()
        else {
            return vec![];
        };
        self.citations
            .iter()
            .filter_map(|anchor| {
                let page = self.pages.iter().find(|p| p.page == anchor.page)?;
                if !page.injection_flags.is_empty() {
                    return None;
                }
                let found = pattern.find(&page.text)?;
                let start = page.text[..found.start()]
                    .chars()
                    .count()
                    .saturating_sub(80);
                let mut hit = anchor.clone();
                hit.set_excerpt(&page.text, start);
                Some(hit)
            })
            .collect()
    }
}
impl PdfCitationAnchor {
    fn set_excerpt(&mut self, text: &str, start: usize) {
        self.excerpt = text.chars().skip(start).take(320).collect();
        self.char_span = (start, start + self.excerpt.chars().count());
        self.sha256 = hash_bytes(self.excerpt.as_bytes());
    }
}
pub(super) fn finish(
    mut doc: PdfExtractDocument,
    source: PdfSourceMeta,
    bytes: &[u8],
) -> AdapterResult<PdfExtractDocument> {
    let title = doc
        .metadata
        .title
        .clone()
        .or(source.title)
        .unwrap_or_else(|| "PDF document".into());
    let flags = scan_untrusted_text(&format!(
        "{}\n{}\n{}",
        title,
        doc.metadata.author.as_deref().unwrap_or_default(),
        doc.metadata.subject.as_deref().unwrap_or_default()
    ));
    let title = redact_secrets(&title, &[])
        .chars()
        .take(240)
        .collect::<String>();
    let mut sources = Vec::new();
    let mut scanned = vec![];
    let base = SourceAttribution {
        citation_id: "P1".into(),
        kind: SourceKind::PdfDocument,
        source_id: source.source_id,
        display_name: title.clone(),
        locator: None,
        retrieved_at_ms: source.retrieved_at_ms,
        content_sha256: hash_bytes(bytes),
        trust: source.trust,
        injection_flags: flags,
    };
    for page in &mut doc.pages {
        page.injection_flags
            .extend_from_slice(&base.injection_flags);
        page.injection_flags.sort();
        page.injection_flags.dedup();
        let id = format!("P1:p{}", page.page);
        sources.push(SourceAttribution {
            citation_id: id.clone(),
            locator: Some(format!("page {}", page.page)),
            content_sha256: hash_bytes(page.text.as_bytes()),
            injection_flags: page.injection_flags.clone(),
            ..base.clone()
        });
        if page.text.is_empty() {
            scanned.push(page.page);
            continue;
        }
        let mut anchor = PdfCitationAnchor {
            citation_id: id,
            source_id: base.source_id.clone(),
            title: title.clone(),
            page: page.page,
            section_hint: page
                .text
                .lines()
                .next()
                .map(|s| s.chars().take(100).collect()),
            excerpt: String::new(),
            char_span: (0, 0),
            sha256: String::new(),
        };
        anchor.set_excerpt(&page.text, 0);
        doc.citations.push(anchor);
    }
    if sources.is_empty() {
        sources.push(base)
    }
    if !scanned.is_empty() {
        doc.limitations
            .push(PdfLimitation::ScannedNeedsOcr { pages: scanned })
    }
    let mut warnings = vec![];
    if !doc.limitations.is_empty() {
        warnings.push("Some PDF content could not be read. Check limitations.".into())
    }
    if sources.iter().any(|s| !s.injection_flags.is_empty()) {
        warnings.push("Suspicious content excluded from evidence search.".into())
    }
    let truncated = doc.limitations.iter().any(|l| {
        !matches!(
            l,
            PdfLimitation::ScannedNeedsOcr { .. } | PdfLimitation::Encrypted
        )
    });
    let headline = if doc.limitations.contains(&PdfLimitation::Encrypted) {
        "This PDF is encrypted. I couldn't read it.".into()
    } else if doc.citations.is_empty() && !doc.pages.is_empty() {
        "I found no text layer. This PDF may need OCR.".into()
    } else if doc.citations.is_empty() {
        "I couldn't extract readable pages from this PDF.".into()
    } else {
        format!(
            "Extracted text from {} of {} pages.",
            doc.citations.len(),
            doc.page_count
        )
    };
    AdapterResult {
        data: doc,
        spoken: SpokenSummary {
            headline,
            follow_up_hint: Some("Say read a page, search the PDF, or show limitations.".into()),
            has_warnings: !warnings.is_empty(),
        },
        sources,
        outcome: DeliveryOutcome::ReadOnly,
        warnings,
        truncated,
    }
}
