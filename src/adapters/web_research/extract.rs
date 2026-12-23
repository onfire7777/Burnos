use super::super::pdf::{PdfExtractAdapter, PdfExtractOptions, PdfSourceMeta};
use super::*;
use argus_dom::{Document, Namespace, NodeData, NodeId};
use serde::{Deserialize, Serialize};
const MAX_HTML: usize = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractBatchRequest {
    pub urls: Vec<String>,
    #[serde(default)]
    pub max_redirects: u8,
}
impl ExtractBatchRequest {
    pub fn new(urls: Vec<String>) -> Self {
        Self {
            urls,
            max_redirects: 0,
        }
    }
}
pub struct WebExtractAdapter<'a> {
    client: WebClient<'a>,
}
impl<'a> WebExtractAdapter<'a> {
    pub fn new(client: WebClient<'a>) -> Self {
        Self { client }
    }
    pub fn extract_batch(
        &self,
        req: ExtractBatchRequest,
        cancel: &CancelToken,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<AdapterResult<ResearchDossier>, AdapterError> {
        let started = Instant::now();
        let batch = Turn {
            cancel,
            sink: progress,
            started,
            deadline: started + Duration::from_secs(30),
            adapter: "web_extract_batch",
        };
        batch.left()?;
        let total = req.urls.len();
        if !(1..=5).contains(&total)
            || req.max_redirects > 3
            || req
                .urls
                .iter()
                .any(|s| s.is_empty() || s.len() > 2048 || s.chars().any(char::is_control))
        {
            return Err(schema("urls"));
        }
        let mut data = ResearchDossier::default();
        let mut warnings = vec![];
        let mut sources = vec![];
        let mut count = 0;
        let mut truncated = false;
        for (i, url) in req.urls.iter().enumerate() {
            let turn = Turn {
                deadline: batch.deadline.min(Instant::now() + self.client.timeout),
                ..batch
            };
            let id = format!("S{}", i + 1);
            batch.emit(
                "FetchingSource",
                &format!("Checking source {} of {total}", i + 1),
                i + 1,
                total,
            )?;
            let reviewed = self.client.reviewed(url);
            let safe_url = reviewed
                .as_ref()
                .map_or_else(|_| "[blocked]".to_owned(), |ep| ep.url.clone());
            let result = reviewed
                .and_then(|ep| self.fetch(ep, req.max_redirects, &turn, i + 1, total))
                .and_then(|(ep, kind, content)| {
                    let cited = content.cite(ep, id.clone(), kind);
                    turn.left()?;
                    Ok(cited)
                });
            batch.left()?;
            match result {
                Err(AdapterError::Cancelled) => return Err(AdapterError::Cancelled),
                Err(error) => {
                    warnings.push(format!("[{id}] Source unavailable."));
                    data.items.push(SourceExtractResult::Inaccessible {
                        url: safe_url,
                        error,
                    });
                }
                Ok((source, anchors)) => {
                    if !source.injection_flags.is_empty() {
                        warnings.push(format!(
                            "[{id}] Suspicious content excluded from comparison."
                        ))
                    }
                    if !source.pdf_limitations.is_empty() {
                        warnings.push(format!("[{id}] PDF has extraction limitations."))
                    }
                    if source.truncated {
                        warnings.push(format!("[{id}] Only partial text is available."));
                        truncated = true;
                    }
                    count += 1;
                    for (index, c) in anchors.iter().enumerate() {
                        let locator = match c.page {
                            Some(p) => format!("page {p}"),
                            None => format!("section {}", index + 1),
                        };
                        sources.push(SourceAttribution {
                            citation_id: id.clone(),
                            kind: if c.page.is_some() {
                                SourceKind::PdfDocument
                            } else {
                                SourceKind::WebPage
                            },
                            source_id: c.url.clone(),
                            display_name: c.title.clone(),
                            locator: Some(match &c.heading {
                                Some(h) => format!("{locator}: {h}"),
                                None => locator,
                            }),
                            retrieved_at_ms: self.client.time,
                            content_sha256: c.sha256.clone(),
                            trust: TrustLevel::UntrustedExternal,
                            injection_flags: source.injection_flags.clone(),
                        });
                    }
                    data.citations.extend(anchors);
                    data.items.push(SourceExtractResult::Extracted(source));
                }
            }
        }
        batch.emit(
            "SynthesizingCitations",
            "Collecting source citations",
            total,
            total,
        )?;
        data.summarize();
        batch.left()?;
        let headline = if warnings.is_empty() {
            format!("Read {count} of {total} sources.")
        } else {
            format!("Read {count} of {total} sources. Check warnings before using the evidence.")
        };
        Ok(AdapterResult {
            data,
            spoken: SpokenSummary {
                headline,
                follow_up_hint: Some("Say read a source, show citations, or what failed.".into()),
                has_warnings: truncated || !warnings.is_empty(),
            },
            sources,
            truncated,
            outcome: DeliveryOutcome::ReadOnly,
            warnings,
        })
    }
    fn fetch(
        &self,
        mut ep: Endpoint,
        hops: u8,
        turn: &Turn,
        i: usize,
        n: usize,
    ) -> Result<(Endpoint, String, Content), AdapterError> {
        let mut visited = std::collections::BTreeSet::new();
        visited.insert(ep.url.clone());
        for hop in 0..=hops {
            let res = self.client.request(&ep, None, turn)?;
            if matches!(res.status, 301 | 302 | 303 | 307 | 308) {
                if hop >= hops {
                    return Err(denied());
                }
                ep = self
                    .client
                    .policy
                    .redirect(&ep, res.headers.get("location").ok_or_else(denied)?)?;
                if !visited.insert(ep.url.clone()) {
                    return Err(denied());
                }
                // Same origin is necessary, not sufficient: approval is per URL.
                self.client.reviewed(&ep.url)?;
                continue;
            }
            success(&res)?;
            let kind = mime(&res)?;
            let content = match kind.as_str() {
                "application/pdf" => {
                    turn.emit("FetchingPdf", "Reading PDF content", i, n)?;
                    let meta = PdfSourceMeta {
                        source_id: ep.url.clone(),
                        title: None,
                        retrieved_at_ms: self.client.time,
                        trust: TrustLevel::UntrustedExternal,
                    };
                    let opts = PdfExtractOptions {
                        timeout: turn.left()?.min(Duration::from_secs(15)),
                        ..Default::default()
                    };
                    let pdf = PdfExtractAdapter::extract_bytes(
                        &res.body,
                        meta,
                        &opts,
                        turn.cancel,
                        turn.sink,
                    )?;
                    if pdf.data.citations.is_empty() {
                        use crate::adapters::pdf::PdfLimitation;
                        let reason = match pdf.data.limitations.first() {
                            Some(PdfLimitation::Encrypted) => "Encrypted PDF",
                            Some(PdfLimitation::ScannedNeedsOcr { .. }) => {
                                "No PDF text layer; OCR may be required"
                            }
                            Some(PdfLimitation::UnsupportedFilter { .. }) => {
                                "Unsupported PDF filter"
                            }
                            Some(PdfLimitation::DecompressionLimitExceeded { .. }) => {
                                "PDF inflation limit reached"
                            }
                            _ => return Err(malformed()),
                        };
                        return Err(AdapterError::UnsupportedContent {
                            reason: reason.into(),
                        });
                    }
                    let flags = pdf
                        .sources
                        .into_iter()
                        .flat_map(|s| s.injection_flags)
                        .collect();
                    let clipped = pdf
                        .data
                        .pages
                        .iter()
                        .any(|p| p.text.chars().nth(320).is_some());
                    let sections = pdf
                        .data
                        .citations
                        .into_iter()
                        .map(|a| Section {
                            heading: a.section_hint,
                            page: Some(a.page),
                            text: a.excerpt,
                        })
                        .collect();
                    Content {
                        title: pdf.data.metadata.title.unwrap_or_default(),
                        flags,
                        sections,
                        limitations: pdf.data.limitations,
                        truncated: pdf.truncated || clipped,
                    }
                }
                "text/html" | "text/plain" => {
                    if res.body.len() > MAX_HTML {
                        return Err(AdapterError::SizeLimitExceeded {
                            limit_bytes: MAX_HTML,
                        });
                    }
                    let s = std::str::from_utf8(&res.body).map_err(|_| malformed())?;
                    if s.trim().is_empty() || s.contains('\0') {
                        return Err(malformed());
                    }
                    if kind == "text/html" {
                        turn.emit("ParsingHtml", "Reading page sections", i, n)?;
                        html(s, turn)?
                    } else {
                        Content {
                            sections: vec![Section {
                                text: s.to_owned(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }
                    }
                }
                _ => return Err(unsupported()),
            };
            turn.left()?;
            return Ok((ep, kind, content));
        }
        Err(denied())
    }
}

#[derive(Default)]
struct Text {
    content: Content,
    current: Section,
}
impl Text {
    fn flush(&mut self) -> Result<(), AdapterError> {
        if self.current.text.trim().is_empty() {
            return Ok(());
        }
        if self.content.sections.len() >= 200 {
            return Err(malformed());
        }
        self.current.text = self
            .current
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        self.content
            .sections
            .push(std::mem::take(&mut self.current));
        Ok(())
    }
    fn walk(
        &mut self,
        doc: &Document,
        id: NodeId,
        depth: usize,
        turn: &Turn,
        remaining: &mut usize,
    ) -> Result<(), AdapterError> {
        if depth > 100 || *remaining == 0 {
            return Err(malformed());
        }
        *remaining -= 1;
        if (*remaining).is_multiple_of(128) {
            turn.left()?;
        }
        let tag = match &doc.node(id).data {
            NodeData::Document => "",
            NodeData::Text(t) => {
                self.current.text.push_str(t);
                return Ok(());
            }
            NodeData::Element(el) => {
                let tag = el.name.local.as_ref();
                if el.name.ns != Namespace::Html
                    || el.attr("hidden").is_some()
                    || el.attr("aria-hidden") == Some("true")
                    || matches!(
                        tag,
                        "script"
                            | "style"
                            | "template"
                            | "noscript"
                            | "iframe"
                            | "object"
                            | "input"
                            | "textarea"
                            | "button"
                            | "select"
                            | "canvas"
                            | "audio"
                            | "video"
                    )
                {
                    return Ok(());
                }
                if tag == "title" {
                    if let Some(n) = doc.node(id).first_child()
                        && let NodeData::Text(t) = &doc.node(n).data
                    {
                        self.content.title = t.trim().into()
                    }
                    return Ok(());
                }
                tag
            }
            _ => return Ok(()),
        };
        let heading = matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        let block = matches!(
            tag,
            "p" | "div" | "li" | "br" | "td" | "tr" | "section" | "article" | "main" | "pre"
        );
        if heading {
            self.flush()?
        } else if block {
            self.current.text.push(' ')
        }
        for child in doc.children(id) {
            self.walk(doc, child, depth + 1, turn, remaining)?;
        }
        if heading {
            self.current.heading = Some(self.current.text.trim().chars().take(120).collect())
        }
        if heading || block {
            self.current.text.push(' ')
        }
        Ok(())
    }
}
// The vendored tokenizer checks each attribute against all previous ones;
// constrain the work *before* entering it. A quoted '>' is not a tag end.
fn check_tags(s: &str) -> Result<(), AdapterError> {
    let mut count = 0;
    for (at, _) in s.match_indices('<') {
        count += 1;
        if count > 16_000 {
            return Err(malformed());
        }
        let rest = &s.as_bytes()[at + 1..];
        let tag = rest.strip_prefix(b"/").unwrap_or(rest);
        if !tag.first().is_some_and(u8::is_ascii_alphabetic) {
            continue;
        }
        let mut quote = None;
        let mut complete = false;
        for &b in tag.iter().take(4096) {
            match (quote, b) {
                (Some(q), _) if q == b => quote = None,
                (Some(_), _) => (),
                (None, b'\'' | b'"') => quote = Some(b),
                (None, b'>') => {
                    complete = true;
                    break;
                }
                (None, b'<') => return Err(malformed()),
                _ => (),
            }
        }
        if !complete {
            return Err(malformed());
        }
    }
    Ok(())
}

// Argus can reconstruct open formatting elements on block boundaries. Reject
// excessive reconstruction work before cloning those nodes and attributes.
fn check_formatting(s: &str, turn: &Turn) -> Result<(), AdapterError> {
    use argus_html::Token;
    let mut active = Vec::new();
    let mut work = 0;
    for (i, tok) in argus_html::tokenize(s).into_iter().enumerate() {
        if i.is_multiple_of(128) {
            turn.left()?;
        }
        match tok {
            Token::StartTag { name, .. }
                if matches!(
                    name.as_str(),
                    "a" | "b"
                        | "big"
                        | "code"
                        | "em"
                        | "font"
                        | "i"
                        | "nobr"
                        | "s"
                        | "small"
                        | "strike"
                        | "strong"
                        | "tt"
                        | "u"
                ) =>
            {
                active.push(name)
            }
            Token::EndTag { name } => {
                if let Some(at) = active.iter().rposition(|n| *n == name) {
                    active.remove(at);
                }
            }
            _ => (),
        }
        work += active.len();
        if active.len() > 100 || work > 32_000 {
            return Err(malformed());
        }
    }
    Ok(())
}
fn html(s: &str, turn: &Turn) -> Result<Content, AdapterError> {
    check_tags(s)?;
    turn.left()?;
    let doc = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        check_formatting(s, turn)?;
        turn.left()?;
        Ok::<_, AdapterError>(argus_html::parse(s))
    }))
    .map_err(|_| malformed())??;
    turn.left()?;
    if doc.len() > 32_000 {
        return Err(malformed());
    }
    let mut text = Text::default();
    let mut remaining = 32_000;
    text.walk(&doc, doc.root(), 0, turn, &mut remaining)?;
    text.flush()?;
    if text.content.sections.is_empty() {
        return Err(malformed());
    }
    text.content.flags = scan_untrusted_text(s);
    Ok(text.content)
}
