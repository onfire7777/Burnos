//! Read-only extraction of the PDF 1.x text layer. No file access or active content.
mod citations;
mod parser;
#[cfg(test)]
pub(crate) mod tests;
mod text;
use super::core::*;
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read};
use std::time::{Duration, Instant};

pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGES: u32 = 50;
const MAX_DECODED: usize = 4 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const STREAM_CHUNK: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdfSourceMeta {
    /// Reviewed credential-free URL, MCP resource ID, or opaque local fixture ID.
    pub source_id: String,
    pub title: Option<String>,
    pub retrieved_at_ms: u64,
    pub trust: TrustLevel,
}
impl PdfSourceMeta {
    fn valid_locator(&self) -> bool {
        let id = self.source_id.as_str();
        if id.is_empty()
            || id.len() > 2048
            || id.chars().any(|c| c.is_control() || c.is_whitespace())
            || id.contains(['@', '#'])
            || redact_secrets(id, &[]) != id
            || !scan_untrusted_text(id).is_empty()
        {
            return false;
        }
        if id.to_ascii_lowercase().starts_with("https:") {
            return super::web_research::EndpointPolicy::canonical_public_url(id);
        }
        // Workspace / MCP references are opaque, not fetch capabilities. Do not
        // copy query strings or inline grants to every page of the response.
        if id.to_ascii_lowercase().starts_with("http:") && !cfg!(test) {
            return false;
        }
        !id.contains(['?', '='])
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PdfExtractOptions {
    /// Inclusive, one-based. None reads up to fifty pages starting here.
    pub first_page: u32,
    pub last_page: Option<u32>,
    pub timeout: Duration,
}
impl Default for PdfExtractOptions {
    fn default() -> Self {
        Self {
            first_page: 1,
            last_page: None,
            timeout: Duration::from_secs(15),
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PdfMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PdfExtractDocument {
    pub metadata: PdfMetadata,
    pub page_count: u32,
    pub pages: Vec<PdfPageText>,
    pub citations: Vec<PdfCitationAnchor>,
    pub limitations: Vec<PdfLimitation>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PdfPageText {
    pub page: u32,
    pub text: String,
    pub injection_flags: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PdfCitationAnchor {
    pub citation_id: String,
    pub source_id: String,
    pub title: String,
    pub page: u32,
    pub section_hint: Option<String>,
    pub excerpt: String,
    /// Half-open Unicode scalar range within the extracted page text.
    pub char_span: (usize, usize),
    pub sha256: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum PdfLimitation {
    Encrypted,
    ScannedNeedsOcr { pages: Vec<u32> },
    UnsupportedFilter { page: u32, filter: String },
    MalformedObject { detail: String },
    TruncatedStream { page: u32 },
    PageLimitReached { extracted: u32, total_estimate: u32 },
    DecompressionLimitExceeded { page: u32 },
}
fn malformed(detail: &str) -> PdfLimitation {
    PdfLimitation::MalformedObject {
        detail: detail.into(),
    }
}
fn schema() -> AdapterError {
    AdapterError::SchemaViolation {
        field: "pdf".into(),
        reason:
            "Expected a reviewed source, valid page range and a positive timeout up to 15 seconds"
                .into(),
    }
}
struct Job<'a> {
    started: Instant,
    deadline: Instant,
    cancel: &'a CancelToken,
    sink: Option<&'a dyn ProgressSink>,
}
impl Job<'_> {
    fn check(&self) -> Result<(), AdapterError> {
        self.cancel.check()?;
        if Instant::now() >= self.deadline {
            Err(AdapterError::Timeout {
                stage: "pdf_extract",
                elapsed_ms: self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            })
        } else {
            Ok(())
        }
    }
    fn emit(
        &self,
        stage: &str,
        message: &str,
        completed: u32,
        total: u32,
    ) -> Result<(), AdapterError> {
        self.check()?;
        if let Some(sink) = self.sink {
            sink.emit(ProgressUpdate {
                adapter: "pdf_extract".into(),
                stage: stage.into(),
                completed: Some(completed.into()),
                total: Some(total.into()),
                message: message.into(),
            });
        }
        self.check()
    }
}
pub struct PdfExtractAdapter;
impl PdfExtractAdapter {
    fn validate(source: &PdfSourceMeta, opts: &PdfExtractOptions) -> Result<(), AdapterError> {
        if opts.first_page == 0
            || opts.last_page.is_some_and(|n| n < opts.first_page)
            || opts.timeout.is_zero()
            || opts.timeout > Duration::from_secs(15)
            || !source.valid_locator()
            || source.title.as_ref().is_some_and(|t| t.len() > 1024)
        {
            return Err(schema());
        }
        Ok(())
    }
    fn has_pdf_header(bytes: &[u8]) -> bool {
        bytes.starts_with(b"%PDF-1.") && matches!(bytes.get(7), Some(b'0'..=b'7'))
    }
    fn extract_with_job(
        bytes: &[u8],
        source: PdfSourceMeta,
        opts: &PdfExtractOptions,
        job: &Job<'_>,
    ) -> Result<AdapterResult<PdfExtractDocument>, AdapterError> {
        job.emit("ValidatingHeader", "Checking the PDF", 0, 1)?;
        if bytes.len() > MAX_BYTES {
            return Err(AdapterError::SizeLimitExceeded {
                limit_bytes: MAX_BYTES,
            });
        }
        if !Self::has_pdf_header(bytes) {
            return Err(AdapterError::UnsupportedContent {
                reason: "Expected PDF 1.x".into(),
            });
        }
        let mut doc = PdfExtractDocument::default();
        if let Err(limitation) = parser::extract(bytes, opts, job, &mut doc) {
            job.check()?;
            doc.limitations.push(limitation);
        }
        if doc.page_count > 0 && opts.first_page > doc.page_count {
            return Err(schema());
        }
        job.emit("BuildingCitations", "Indexing page citations", 1, 1)?;
        let result = citations::finish(doc, source, bytes);
        job.check()?;
        Ok(result)
    }
    pub fn extract_bytes(
        bytes: &[u8],
        source: PdfSourceMeta,
        opts: &PdfExtractOptions,
        cancel: &CancelToken,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<AdapterResult<PdfExtractDocument>, AdapterError> {
        cancel.check()?;
        Self::validate(&source, opts)?;
        let started = Instant::now();
        let job = Job {
            started,
            deadline: started + opts.timeout,
            cancel,
            sink: progress,
        };
        Self::extract_with_job(bytes, source, opts, &job)
    }
    /// Bounded read-only streaming extraction. Enforces header validation,
    /// `MAX_BYTES`, cancellation, and the shared timeout budget while reading.
    pub fn extract_reader<R: Read>(
        mut reader: R,
        source: PdfSourceMeta,
        opts: &PdfExtractOptions,
        cancel: &CancelToken,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<AdapterResult<PdfExtractDocument>, AdapterError> {
        cancel.check()?;
        Self::validate(&source, opts)?;
        let started = Instant::now();
        let job = Job {
            started,
            deadline: started + opts.timeout,
            cancel,
            sink: progress,
        };
        job.emit("ReadingStream", "Reading PDF stream", 0, 1)?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; STREAM_CHUNK];
        let mut header_checked = false;
        loop {
            job.check()?;
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > MAX_BYTES {
                        return Err(AdapterError::SizeLimitExceeded {
                            limit_bytes: MAX_BYTES,
                        });
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if !header_checked && buf.len() >= 8 {
                        if !Self::has_pdf_header(&buf) {
                            return Err(AdapterError::UnsupportedContent {
                                reason: "Expected PDF 1.x".into(),
                            });
                        }
                        header_checked = true;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    return Err(AdapterError::Transport {
                        message: "Could not read PDF stream".into(),
                    });
                }
            }
        }
        Self::extract_with_job(&buf, source, opts, &job)
    }
}
