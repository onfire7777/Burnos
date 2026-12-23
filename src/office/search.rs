//! Full-text and structured search across any parsed [`Document`].
//!
//! Operates uniformly over Markdown, DOCX, XLSX, PPTX, and PDF documents via
//! [`Document::text_units`], returning addressable [`Anchor`]s, exact byte spans,
//! UTF-8-safe context snippets, and format-specific metadata tags.

use crate::office::capability::{Diagnostic, FormatKind};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{Anchor, Document, TextUnit, TextUnitKind};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum compiled regex size (bytes) to bound memory and prevent pathological patterns.
const MAX_REGEX_BYTES: usize = 2 * 1024 * 1024;

/// Matching semantics for [`SearchQuery`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    /// Literal substring search (default).
    #[default]
    Substring,
    /// Literal match bounded by non-word Unicode characters.
    WholeWord,
    /// Regular expression matching via the `regex` crate.
    Regex,
}

/// Optional structural filter narrowing which document parts are searched.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum SearchScope {
    /// Search every extracted text unit (body, tables, cells, slides, notes, pages, metadata).
    #[default]
    All,
    /// Only document metadata properties.
    Metadata,
    /// Only headings (Markdown / DOCX).
    Headings,
    /// Body paragraphs, list items, quotes, code blocks, and page text (excludes tables/metadata).
    Body,
    /// Table cells in Markdown, DOCX, or PPTX.
    Tables,
    /// Spreadsheet cells (XLSX), optionally restricted to one sheet and/or formulas.
    Sheets {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sheet: Option<String>,
        #[serde(default = "default_true")]
        include_formulas: bool,
    },
    /// Presentation slides and/or speaker notes (PPTX).
    Slides {
        #[serde(default = "default_true")]
        include_notes: bool,
        #[serde(default)]
        notes_only: bool,
    },
    /// PDF pages, optionally restricted to an inclusive 1-based page range.
    Pages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_page: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_page: Option<usize>,
    },
}

const fn default_true() -> bool {
    true
}

const fn default_max_matches() -> usize {
    50
}

const fn default_snippet_radius() -> usize {
    60
}

/// Parameters for full-text or structured document search.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchQuery {
    pub pattern: String,
    #[serde(default)]
    pub mode: MatchMode,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub scope: SearchScope,
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
    #[serde(default = "default_snippet_radius")]
    pub snippet_radius: usize,
}

impl SearchQuery {
    pub(super) fn validate(&self) -> OfficeResult<()> {
        if self.pattern.is_empty() || self.max_matches == 0 {
            return Err(OfficeError::invalid_operation(
                "Specify a pattern and a positive result limit",
            ));
        }
        if self.pattern.len() > 4096 || self.max_matches > 500 || self.snippet_radius > 1024 {
            return Err(OfficeError::resource_limit(
                None,
                "Search allows 4096 pattern bytes, 500 hits and 1024 context characters per side",
            ));
        }
        if let SearchScope::Pages {
            start_page,
            end_page,
        } = self.scope
            && (start_page == Some(0)
                || end_page == Some(0)
                || matches!((start_page, end_page), (Some(a), Some(b)) if a > b))
        {
            return Err(OfficeError::invalid_operation(
                "Use a one-based ascending page range",
            ));
        }
        Ok(())
    }

    /// Construct a default case-insensitive substring query over the whole document.
    pub fn substring(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            mode: MatchMode::Substring,
            case_sensitive: false,
            scope: SearchScope::All,
            max_matches: default_max_matches(),
            snippet_radius: default_snippet_radius(),
        }
    }

    pub fn with_mode(mut self, mode: MatchMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn case_sensitive(mut self, sensitive: bool) -> Self {
        self.case_sensitive = sensitive;
        self
    }

    pub fn with_scope(mut self, scope: SearchScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_max_matches(mut self, max_matches: usize) -> Self {
        self.max_matches = max_matches;
        self
    }

    pub fn with_snippet_radius(mut self, radius: usize) -> Self {
        self.snippet_radius = radius;
        self
    }
}

/// One matched occurrence inside an office document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub format: FormatKind,
    pub anchor: Anchor,
    pub location_label: String,
    pub unit_kind: TextUnitKind,
    pub matched_text: String,
    pub snippet: String,
    /// Exact UTF-8 byte range `(start, end)` within the matched text unit.
    pub byte_range: (usize, usize),
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context: BTreeMap<String, String>,
}

/// Bounded search results returned for a single document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchReport {
    pub query: String,
    pub format: FormatKind,
    pub total_matches: usize,
    pub truncated: bool,
    pub matches: Vec<SearchMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

/// Search any parsed [`Document`] using `query`.
pub fn search_document(doc: &Document, query: &SearchQuery) -> OfficeResult<SearchReport> {
    query.validate()?;

    let compiled_regex = match query.mode {
        MatchMode::Regex => {
            let re = RegexBuilder::new(&query.pattern)
                .case_insensitive(!query.case_sensitive)
                .size_limit(MAX_REGEX_BYTES)
                .build()
                .map_err(|e| {
                    OfficeError::invalid_operation(format!("Invalid regular expression: {e}"))
                })?;
            Some(re)
        }
        MatchMode::Substring | MatchMode::WholeWord => None,
    };

    let mut matches = Vec::new();
    let mut total_matches = 0usize;
    let mut truncated = doc.truncated;
    let pattern = if query.case_sensitive || compiled_regex.is_some() {
        query.pattern.clone()
    } else {
        query.pattern.chars().flat_map(char::to_lowercase).collect()
    };

    for unit in doc.text_units() {
        if !unit_matches_scope(&unit, &query.scope) {
            continue;
        }
        let mut record = |start: usize, end: usize| {
            if start == end
                || (query.mode == MatchMode::WholeWord && !is_word_bounded(&unit.text, start, end))
            {
                return;
            }
            total_matches += 1;
            if matches.len() >= query.max_matches {
                truncated = true;
                return;
            }
            let matched_text = unit.text[start..end].to_owned();
            let snippet = extract_snippet(&unit.text, start, end, query.snippet_radius);
            matches.push(SearchMatch {
                format: doc.format,
                location_label: unit.anchor.canonical(),
                anchor: unit.anchor.clone(),
                unit_kind: unit.kind,
                matched_text,
                snippet,
                byte_range: (start, end),
                context: unit.context.clone(),
            });
        };
        if let Some(regex) = &compiled_regex {
            for hit in regex.find_iter(&unit.text) {
                record(hit.start(), hit.end());
            }
        } else if query.case_sensitive {
            for (start, hit) in unit.text.match_indices(&pattern) {
                record(start, start + hit.len());
            }
        } else {
            insensitive_matches(&unit.text, &pattern, record);
        }
    }

    Ok(SearchReport {
        query: query.pattern.clone(),
        format: doc.format,
        total_matches,
        truncated,
        matches,
        diagnostics: doc.diagnostics.clone(),
    })
}

fn unit_matches_scope(unit: &TextUnit, scope: &SearchScope) -> bool {
    match scope {
        SearchScope::All => true,
        SearchScope::Metadata => unit.kind == TextUnitKind::Metadata,
        SearchScope::Headings => unit.kind == TextUnitKind::Heading,
        SearchScope::Body => matches!(unit.kind, TextUnitKind::Body | TextUnitKind::PageText),
        SearchScope::Tables => matches!(
            unit.kind,
            TextUnitKind::TableCell | TextUnitKind::SlideTableCell
        ),
        SearchScope::Sheets {
            sheet,
            include_formulas,
        } => {
            let kind_ok = match unit.kind {
                TextUnitKind::SheetCellValue => true,
                TextUnitKind::SheetCellFormula => *include_formulas,
                _ => false,
            };
            if !kind_ok {
                return false;
            }
            match sheet {
                Some(want) => unit
                    .context
                    .get("sheet")
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(want)),
                None => true,
            }
        }
        SearchScope::Slides {
            include_notes,
            notes_only,
        } => {
            if *notes_only {
                unit.kind == TextUnitKind::SlideNotes
            } else {
                match unit.kind {
                    TextUnitKind::SlideShape | TextUnitKind::SlideTableCell => true,
                    TextUnitKind::SlideNotes => *include_notes,
                    _ => false,
                }
            }
        }
        SearchScope::Pages {
            start_page,
            end_page,
        } => {
            if unit.kind != TextUnitKind::PageText {
                return false;
            }
            let page_num = match unit.anchor {
                Anchor::Page { page_number } | Anchor::PageBlock { page_number, .. } => page_number,
                _ => return false,
            };
            start_page.is_none_or(|s| page_num >= s) && end_page.is_none_or(|e| page_num <= e)
        }
    }
}

/// Match non-overlapping lowercase spans, translating back to byte boundaries
/// in the *original* unit. Walk the mapping only forward, even for expanding
/// characters like İ. Do not allocate one offset pair per byte or per match.
fn insensitive_matches(text: &str, pattern: &str, mut record: impl FnMut(usize, usize)) {
    if text.is_ascii() {
        for (start, hit) in text.to_ascii_lowercase().match_indices(pattern) {
            record(start, start + hit.len());
        }
        return;
    }
    let folded: String = text.chars().flat_map(char::to_lowercase).collect();
    let mut source = text.char_indices();
    let mut folded_end = 0;
    let mut original = (0, 0);
    let mut locate = |offset| {
        while folded_end <= offset {
            let (index, ch) = source.next()?;
            folded_end += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
            original = (index, index + ch.len_utf8());
        }
        Some(original)
    };
    for (start, hit) in folded.match_indices(pattern) {
        if let (Some((left, _)), Some((_, right))) = (locate(start), locate(start + hit.len() - 1))
        {
            record(left, right);
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_word_bounded(text: &str, start: usize, end: usize) -> bool {
    let before_ok = text[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !is_word_char(c));
    let after_ok = text[end..].chars().next().is_none_or(|c| !is_word_char(c));
    before_ok && after_ok
}

/// Extract a UTF-8 char-boundary-safe excerpt centered around `start..end`.
pub fn extract_snippet(text: &str, start: usize, end: usize, radius_chars: usize) -> String {
    let start = text.floor_char_boundary(start.min(text.len()));
    let end = text.ceil_char_boundary(end.clamp(start, text.len()));
    let snip_start = text[..start]
        .char_indices()
        .rev()
        .nth(radius_chars)
        .map_or(0, |(i, ch)| i + ch.len_utf8());
    let snip_end = text[end..]
        .char_indices()
        .nth(radius_chars)
        .map_or(text.len(), |(idx, _)| end + idx);
    let clipped_start = snip_start > 0;
    let clipped_end = snip_end < text.len();
    let core = &text[snip_start..snip_end];
    let mut out = String::with_capacity(core.len() + 6);
    if clipped_start {
        out.push('…');
    }
    out.push_str(core);
    if clipped_end {
        out.push('…');
    }
    out
}
