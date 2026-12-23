//! Common document representation and addressable anchors across all office formats.
//!
//! Markdown and DOCX populate [`DocumentContent::Flow`], XLSX populates
//! [`DocumentContent::Workbook`], PPTX populates [`DocumentContent::Presentation`],
//! and PDF populates [`DocumentContent::Pages`]. Every format emits addressable
//! [`Anchor`]s and flattened [`TextUnit`]s so search and reviewable edits operate
//! uniformly across formats.

use crate::office::capability::{Diagnostic, FormatCapabilities, FormatKind};
use crate::office::error::{OfficeError, OfficeResult};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, path::PathBuf};

/// Maximum Excel row index (1-based).
pub const MAX_SHEET_ROW: u32 = 1_048_576;
/// Maximum Excel column index (1-based, `XFD`).
pub const MAX_SHEET_COL: u32 = 16_384;

/// 1-based worksheet cell coordinate (row 1 = `1`, col 1 = `A`).
///
/// Ordered in natural row-major order `(row, col)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CellCoord {
    pub row: u32,
    pub col: u32,
}

// A1 strings work both as sparse JSON map keys and in typed edit requests.
impl Serialize for CellCoord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for CellCoord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse_a1(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl CellCoord {
    /// Construct a validated 1-based cell coordinate.
    pub fn new(row: u32, col: u32) -> OfficeResult<Self> {
        if row == 0 || row > MAX_SHEET_ROW {
            return Err(OfficeError::out_of_range(
                FormatKind::Xlsx,
                format!("Row index {row} is out of bounds (1..={MAX_SHEET_ROW})"),
                1,
                MAX_SHEET_ROW as usize,
            ));
        }
        if col == 0 || col > MAX_SHEET_COL {
            return Err(OfficeError::out_of_range(
                FormatKind::Xlsx,
                format!("Column index {col} is out of bounds (1..={MAX_SHEET_COL})"),
                1,
                MAX_SHEET_COL as usize,
            ));
        }
        Ok(Self { row, col })
    }

    /// Parse an A1-style reference (e.g., `"B4"`, `"$AA$12"`).
    pub fn parse_a1(input: &str) -> OfficeResult<Self> {
        let cleaned = input.trim();
        if cleaned.is_empty() {
            return Err(
                OfficeError::invalid_operation("Cell reference cannot be empty")
                    .with_format(FormatKind::Xlsx),
            );
        }
        let mut chars = cleaned.chars().peekable();
        if chars.peek() == Some(&'$') {
            chars.next();
        }
        let mut col: u32 = 0;
        let mut col_digits = 0usize;
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_alphabetic() {
                chars.next();
                let val = (ch.to_ascii_uppercase() as u32) - (b'A' as u32) + 1;
                col = col
                    .checked_mul(26)
                    .and_then(|c| c.checked_add(val))
                    .ok_or_else(|| {
                        OfficeError::invalid_operation(format!(
                            "Column reference overflow in '{input}'"
                        ))
                        .with_format(FormatKind::Xlsx)
                    })?;
                col_digits += 1;
            } else {
                break;
            }
        }
        if col_digits == 0 {
            return Err(OfficeError::invalid_operation(format!(
                "Invalid A1 cell reference '{input}': missing column letters"
            ))
            .with_format(FormatKind::Xlsx));
        }
        if chars.peek() == Some(&'$') {
            chars.next();
        }
        let row_str: String = chars.collect();
        if row_str.is_empty() || !row_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(OfficeError::invalid_operation(format!(
                "Invalid A1 cell reference '{input}': expected numeric row"
            ))
            .with_format(FormatKind::Xlsx));
        }
        let row: u32 = row_str.parse().map_err(|_| {
            OfficeError::invalid_operation(format!("Invalid row number in '{input}'"))
                .with_format(FormatKind::Xlsx)
        })?;
        Self::new(row, col)
    }

    /// Parse an A1 range (`"A1:D20"`) or single cell (`"B2"` -> `(B2, B2)`).
    pub fn parse_a1_range(input: &str) -> OfficeResult<(Self, Self)> {
        let trimmed = input.trim();
        if let Some((left, right)) = trimmed.split_once(':') {
            let start = Self::parse_a1(left)?;
            let end = Self::parse_a1(right)?;
            if start.row > end.row || start.col > end.col {
                return Err(OfficeError::invalid_operation(format!(
                    "Invalid A1 range '{input}': start {} is after end {}",
                    start.to_a1(),
                    end.to_a1()
                ))
                .with_format(FormatKind::Xlsx));
            }
            Ok((start, end))
        } else {
            let single = Self::parse_a1(trimmed)?;
            Ok((single, single))
        }
    }

    /// Format as Excel A1 notation (e.g., `B4`, `AA10`).
    pub fn to_a1(self) -> String {
        let mut col = self.col;
        let mut letters = Vec::new();
        while col > 0 {
            let rem = ((col - 1) % 26) as u8;
            letters.push((b'A' + rem) as char);
            col = (col - 1) / 26;
        }
        letters.reverse();
        let col_str: String = letters.into_iter().collect();
        format!("{col_str}{}", self.row)
    }
}

impl fmt::Display for CellCoord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_a1())
    }
}

/// Stable, addressable location inside any supported office document.
///
/// Indexing conventions:
/// - `Block::index`, `Section::index`, `TableCell::{table_index, row, col}`,
///   `Slide::slide_index`, `SlideShape::paragraph_index`, `SlideTableCell::{row, col}`: **0-based**.
/// - `CellCoord::{row, col}`, `Page::page_number`, `PageBlock::page_number`,
///   `LineRange::{start_line, end_line}`: **1-based**.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Anchor {
    /// Whole document root.
    Document,
    /// Named metadata property (e.g. `"title"`, `"author"`).
    Metadata { key: String },
    /// Top-level sequential block (Markdown or DOCX).
    Block {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Heading-delimited logical section.
    Section {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heading: Option<String>,
    },
    /// Specific cell inside a document table (Markdown or DOCX).
    TableCell {
        table_index: usize,
        row: usize,
        col: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_index: Option<usize>,
    },
    /// Named spreadsheet worksheet (XLSX).
    Sheet { sheet: String },
    /// Single A1 cell inside a worksheet (XLSX).
    SheetCell { sheet: String, coord: CellCoord },
    /// Rectangular A1 range inside a worksheet (XLSX).
    SheetRange {
        sheet: String,
        start: CellCoord,
        end: CellCoord,
    },
    /// 0-based slide inside a presentation (PPTX).
    Slide { slide_index: usize },
    /// Durable shape inside a slide, optionally narrowing to a 0-based paragraph (PPTX).
    SlideShape {
        slide_index: usize,
        shape_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paragraph_index: Option<usize>,
    },
    /// Table cell inside a slide table shape (PPTX).
    SlideTableCell {
        slide_index: usize,
        shape_id: String,
        row: usize,
        col: usize,
    },
    /// Speaker notes attached to a 0-based slide (PPTX).
    SlideNotes { slide_index: usize },
    /// 1-based page inside a PDF document.
    Page { page_number: usize },
    /// 0-based text block on a 1-based PDF page.
    PageBlock {
        page_number: usize,
        block_index: usize,
    },
    /// 1-based inclusive line range (Markdown/plain text).
    LineRange { start_line: usize, end_line: usize },
}

impl Anchor {
    /// Deterministic, human- and agent-readable locator string.
    pub fn canonical(&self) -> String {
        match self {
            Self::Document => "document".to_owned(),
            Self::Metadata { key } => format!("metadata:{key}"),
            Self::Block {
                index,
                id: Some(id),
            } => format!("block:{index}({id})"),
            Self::Block { index, id: None } => format!("block:{index}"),
            Self::Section { index, .. } => format!("section:{index}"),
            Self::TableCell {
                table_index,
                row,
                col,
                ..
            } => format!("table:{table_index}/r{row}c{col}"),
            Self::Sheet { sheet } => format!("sheet:{sheet}"),
            Self::SheetCell { sheet, coord } => format!("sheet:{sheet}!{}", coord.to_a1()),
            Self::SheetRange { sheet, start, end } => {
                format!("sheet:{sheet}!{}:{}", start.to_a1(), end.to_a1())
            }
            Self::Slide { slide_index } => format!("slide:{slide_index}"),
            Self::SlideShape {
                slide_index,
                shape_id,
                paragraph_index: Some(p),
            } => format!("slide:{slide_index}/shape:{shape_id}/p:{p}"),
            Self::SlideShape {
                slide_index,
                shape_id,
                paragraph_index: None,
            } => format!("slide:{slide_index}/shape:{shape_id}"),
            Self::SlideTableCell {
                slide_index,
                shape_id,
                row,
                col,
            } => format!("slide:{slide_index}/shape:{shape_id}/r{row}c{col}"),
            Self::SlideNotes { slide_index } => format!("slide:{slide_index}/notes"),
            Self::Page { page_number } => format!("page:{page_number}"),
            Self::PageBlock {
                page_number,
                block_index,
            } => format!("page:{page_number}/block:{block_index}"),
            Self::LineRange {
                start_line,
                end_line,
            } if start_line == end_line => format!("line:{start_line}"),
            Self::LineRange {
                start_line,
                end_line,
            } => format!("line:{start_line}-{end_line}"),
        }
    }
}

impl fmt::Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// Shared metadata across all supported office document formats.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub file_size_bytes: u64,
    pub sha256: String,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slide_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word_count: Option<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom: BTreeMap<String, String>,
}

/// Styled inline text span within a paragraph, heading, or list item.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineRun {
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strikethrough: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub code: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl InlineRun {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// Structural classification for a flow document block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockKind {
    Heading {
        level: u8,
    },
    Paragraph,
    ListItem {
        ordered: bool,
        #[serde(default)]
        depth: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        marker: Option<String>,
    },
    CodeBlock {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    BlockQuote,
    ThematicBreak,
    Table,
    ImagePlaceholder {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
    },
    /// Opaque construct preserved untouched during round-trip edits (e.g. DrawingML/math).
    RawPassthrough {
        tag: String,
    },
}

/// A single structured block inside a flow document or page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub anchor: Anchor,
    pub kind: BlockKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<InlineRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<Table>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_span: Option<(usize, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_part: Option<String>,
}

/// Logical section outline derived from headings in a flow document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    /// Half-open block index range `[start, end)` in `blocks`.
    pub block_range: (usize, usize),
}

/// Structured table shared by Markdown, DOCX, and PPTX.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<String>,
    pub rows: Vec<TableRow>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableRow {
    pub cells: Vec<TableCell>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCell {
    pub anchor: Anchor,
    pub text: String,
    #[serde(default = "default_span")]
    pub col_span: usize,
    #[serde(default = "default_span")]
    pub row_span: usize,
}

const fn default_span() -> usize {
    1
}

/// Typed spreadsheet cell value (XLSX).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CellValue {
    Empty,
    Text(String),
    Number(f64),
    Bool(bool),
    Error(String),
    DateTime(String),
}

impl CellValue {
    /// Human-readable display representation used for search and diff previews.
    pub fn display_text(&self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Text(s) => s.clone(),
            Self::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{:.0}", n)
                } else {
                    n.to_string()
                }
            }
            Self::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
            Self::Error(e) => e.clone(),
            Self::DateTime(dt) => dt.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

/// Individual worksheet cell with cached/literal value and optional stored formula.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetCell {
    pub coord: CellCoord,
    pub value: CellValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

/// Single worksheet inside an XLSX workbook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sheet {
    pub name: String,
    pub index: usize,
    /// Sparse map of populated cells, ordered row-major by `CellCoord`.
    pub cells: BTreeMap<CellCoord, SheetCell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_range: Option<(CellCoord, CellCoord)>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cols: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_part: Option<String>,
}

impl Sheet {
    /// Look up a cell by validated `CellCoord`.
    pub fn get(&self, coord: CellCoord) -> Option<&SheetCell> {
        self.cells.get(&coord)
    }

    /// Look up a cell by A1 string (e.g., `"B4"`).
    pub fn cell_a1(&self, a1: &str) -> OfficeResult<Option<&SheetCell>> {
        let coord = CellCoord::parse_a1(a1)?;
        Ok(self.get(coord))
    }
}

/// Classification of a shape on a presentation slide (PPTX).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SlideShapeKind {
    Title,
    Subtitle,
    Body,
    TextBox,
    Table,
    ImagePlaceholder,
    ChartPlaceholder,
    SmartArtPlaceholder,
    Other { name: String },
}

/// Addressable shape on a presentation slide (PPTX).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlideShape {
    /// Durable shape identifier within the slide (e.g., `"sp_2"`).
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: SlideShapeKind,
    pub anchor: Anchor,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paragraphs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<Table>,
}

/// Single ordered slide inside a PPTX presentation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slide {
    /// 0-based slide index in presentation order.
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shapes: Vec<SlideShape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_part: Option<String>,
}

impl Slide {
    /// 1-based slide number for human display.
    pub const fn number(&self) -> usize {
        self.index.saturating_add(1)
    }
}

/// Single 1-based page inside a PDF document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    /// 1-based page number.
    pub page_number: usize,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// `false` when the page has no extractable text layer (e.g., scanned/image-only PDF).
    pub has_extractable_text: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_pt: Option<f32>,
}

/// Format-appropriate structured body of a parsed office document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DocumentContent {
    /// Markdown and DOCX sequential flow documents.
    Flow {
        blocks: Vec<Block>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<Section>,
    },
    /// XLSX spreadsheets.
    Workbook {
        sheets: Vec<Sheet>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_sheet: Option<String>,
    },
    /// PPTX presentations.
    Presentation { slides: Vec<Slide> },
    /// PDF page-addressed documents.
    Pages { pages: Vec<Page> },
}

/// Unified parsed representation returned by every [`crate::office::DocumentBackend`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub format: FormatKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub metadata: DocumentMetadata,
    pub content: DocumentContent,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
    pub capabilities: FormatCapabilities,
}

/// Semantic category of an extracted searchable text unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextUnitKind {
    Metadata,
    Heading,
    Body,
    TableCell,
    SheetCellValue,
    SheetCellFormula,
    SlideShape,
    SlideTableCell,
    SlideNotes,
    PageText,
}

/// Addressable text projection yielded from a [`Document`] for uniform search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextUnit {
    pub anchor: Anchor,
    pub kind: TextUnitKind,
    pub text: String,
    pub context: BTreeMap<String, String>,
}

impl Document {
    /// Flatten all searchable text units with their exact addressable [`Anchor`]s
    /// and format-specific context tags.
    pub fn text_units(&self) -> Vec<TextUnit> {
        let mut units = Vec::new();
        self.push_metadata_units(&mut units);
        match &self.content {
            DocumentContent::Flow { blocks, .. } => {
                for block in blocks {
                    let mut ctx = BTreeMap::new();
                    if let Some((start, end)) = block.line_span {
                        ctx.insert("start_line".into(), start.to_string());
                        ctx.insert("end_line".into(), end.to_string());
                    }
                    if let Some(style) = &block.style {
                        ctx.insert("style".into(), style.clone());
                    }
                    if let Some(table) = &block.table {
                        for (r_idx, row) in table.rows.iter().enumerate() {
                            for (c_idx, cell) in row.cells.iter().enumerate() {
                                if cell.text.is_empty() {
                                    continue;
                                }
                                let mut cell_ctx = ctx.clone();
                                cell_ctx.insert("table_index".into(), table.index.to_string());
                                cell_ctx.insert("row".into(), r_idx.to_string());
                                cell_ctx.insert("col".into(), c_idx.to_string());
                                units.push(TextUnit {
                                    anchor: cell.anchor.clone(),
                                    kind: TextUnitKind::TableCell,
                                    text: cell.text.clone(),
                                    context: cell_ctx,
                                });
                            }
                        }
                    } else if !block.text.is_empty() {
                        let kind = match block.kind {
                            BlockKind::Heading { level } => {
                                ctx.insert("heading_level".into(), level.to_string());
                                TextUnitKind::Heading
                            }
                            _ => TextUnitKind::Body,
                        };
                        units.push(TextUnit {
                            anchor: block.anchor.clone(),
                            kind,
                            text: block.text.clone(),
                            context: ctx,
                        });
                    }
                }
            }
            DocumentContent::Workbook { sheets, .. } => {
                for sheet in sheets {
                    for (coord, cell) in &sheet.cells {
                        let value_text = cell.value.display_text();
                        if !value_text.is_empty() {
                            let mut ctx = BTreeMap::new();
                            ctx.insert("sheet".into(), sheet.name.clone());
                            ctx.insert("cell".into(), coord.to_a1());
                            if let Some(formula) = &cell.formula {
                                ctx.insert("formula".into(), formula.clone());
                            }
                            units.push(TextUnit {
                                anchor: Anchor::SheetCell {
                                    sheet: sheet.name.clone(),
                                    coord: *coord,
                                },
                                kind: TextUnitKind::SheetCellValue,
                                text: value_text,
                                context: ctx,
                            });
                        }
                        if let Some(formula) = &cell.formula
                            && !formula.is_empty()
                        {
                            let mut ctx = BTreeMap::new();
                            ctx.insert("sheet".into(), sheet.name.clone());
                            ctx.insert("cell".into(), coord.to_a1());
                            ctx.insert("field".into(), "formula".into());
                            units.push(TextUnit {
                                anchor: Anchor::SheetCell {
                                    sheet: sheet.name.clone(),
                                    coord: *coord,
                                },
                                kind: TextUnitKind::SheetCellFormula,
                                text: formula.clone(),
                                context: ctx,
                            });
                        }
                    }
                }
            }
            DocumentContent::Presentation { slides } => {
                for slide in slides {
                    for shape in &slide.shapes {
                        let mut base_ctx = BTreeMap::new();
                        base_ctx.insert("slide_index".into(), slide.index.to_string());
                        base_ctx.insert("slide_number".into(), slide.number().to_string());
                        base_ctx.insert("shape_id".into(), shape.id.clone());
                        if let Some(name) = &shape.name {
                            base_ctx.insert("shape_name".into(), name.clone());
                        }
                        if let Some(table) = &shape.table {
                            for (r_idx, row) in table.rows.iter().enumerate() {
                                for (c_idx, cell) in row.cells.iter().enumerate() {
                                    if cell.text.is_empty() {
                                        continue;
                                    }
                                    let mut cell_ctx = base_ctx.clone();
                                    cell_ctx.insert("row".into(), r_idx.to_string());
                                    cell_ctx.insert("col".into(), c_idx.to_string());
                                    units.push(TextUnit {
                                        anchor: cell.anchor.clone(),
                                        kind: TextUnitKind::SlideTableCell,
                                        text: cell.text.clone(),
                                        context: cell_ctx,
                                    });
                                }
                            }
                        } else if !shape.paragraphs.is_empty() {
                            let joined = shape.paragraphs.join("\n");
                            if !joined.is_empty() {
                                units.push(TextUnit {
                                    anchor: shape.anchor.clone(),
                                    kind: TextUnitKind::SlideShape,
                                    text: joined,
                                    context: base_ctx,
                                });
                            }
                        }
                    }
                    if let Some(notes) = &slide.notes
                        && !notes.is_empty()
                    {
                        let mut ctx = BTreeMap::new();
                        ctx.insert("slide_index".into(), slide.index.to_string());
                        ctx.insert("slide_number".into(), slide.number().to_string());
                        ctx.insert("part".into(), "notes".into());
                        units.push(TextUnit {
                            anchor: Anchor::SlideNotes {
                                slide_index: slide.index,
                            },
                            kind: TextUnitKind::SlideNotes,
                            text: notes.clone(),
                            context: ctx,
                        });
                    }
                }
            }
            DocumentContent::Pages { pages } => {
                for page in pages {
                    if !page.blocks.is_empty() {
                        for block in &page.blocks {
                            if block.text.is_empty() {
                                continue;
                            }
                            let mut ctx = BTreeMap::new();
                            ctx.insert("page_number".into(), page.page_number.to_string());
                            units.push(TextUnit {
                                anchor: block.anchor.clone(),
                                kind: TextUnitKind::PageText,
                                text: block.text.clone(),
                                context: ctx,
                            });
                        }
                    } else if !page.text.is_empty() {
                        let mut ctx = BTreeMap::new();
                        ctx.insert("page_number".into(), page.page_number.to_string());
                        units.push(TextUnit {
                            anchor: Anchor::Page {
                                page_number: page.page_number,
                            },
                            kind: TextUnitKind::PageText,
                            text: page.text.clone(),
                            context: ctx,
                        });
                    }
                }
            }
        }
        units
    }

    fn push_metadata_units(&self, units: &mut Vec<TextUnit>) {
        let pairs: [(&str, Option<&String>); 5] = [
            ("title", self.metadata.title.as_ref()),
            ("author", self.metadata.author.as_ref()),
            ("subject", self.metadata.subject.as_ref()),
            ("description", self.metadata.description.as_ref()),
            ("language", self.metadata.language.as_ref()),
        ];
        for (key, value) in pairs {
            if let Some(text) = value
                && !text.is_empty()
            {
                let mut ctx = BTreeMap::new();
                ctx.insert("metadata_key".into(), key.to_owned());
                units.push(TextUnit {
                    anchor: Anchor::Metadata {
                        key: key.to_owned(),
                    },
                    kind: TextUnitKind::Metadata,
                    text: text.clone(),
                    context: ctx,
                });
            }
        }
        for (key, text) in &self.metadata.custom {
            if !text.is_empty() {
                let mut ctx = BTreeMap::new();
                ctx.insert("metadata_key".into(), key.clone());
                units.push(TextUnit {
                    anchor: Anchor::Metadata { key: key.clone() },
                    kind: TextUnitKind::Metadata,
                    text: text.clone(),
                    context: ctx,
                });
            }
        }
    }
}

/// Bounded read parameters supported across formats.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadOptions {
    /// Optional per-block/per-cell preview clip length (in chars). `None` returns full text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars_per_unit: Option<usize>,
    /// Optional upper bound on returned blocks/rows/slides/pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
    /// XLSX: restrict reading to a named worksheet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// XLSX: restrict reading to a bounded A1 range `(start, end)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_range: Option<(CellCoord, CellCoord)>,
    /// PPTX: inclusive 0-based slide index range `(start, end)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slide_range: Option<(usize, usize)>,
    /// PDF: inclusive 1-based page number range `(start, end)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_range: Option<(usize, usize)>,
    /// PPTX: include speaker notes (default `true`).
    #[serde(default = "default_true")]
    pub include_notes: bool,
    /// XLSX: include stored formulas alongside cell values (default `true`).
    #[serde(default = "default_true")]
    pub include_formulas: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            max_chars_per_unit: None,
            max_items: None,
            sheet: None,
            cell_range: None,
            slide_range: None,
            page_range: None,
            include_notes: true,
            include_formulas: true,
        }
    }
}

/// Clip `text` to at most `max_chars` Unicode scalar values, appending an explicit
/// truncation marker (`…(+N chars)`) matching HermesOffice's preview convention.
pub fn clip_preview(text: &str, max_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max_chars {
        return (text.to_owned(), false);
    }
    let end = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(idx, _)| idx);
    let omitted = total - max_chars;
    (format!("{}…(+{omitted} chars)", &text[..end]), true)
}
