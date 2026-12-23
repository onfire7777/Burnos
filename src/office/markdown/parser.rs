//! Span-preserving pure-Rust Markdown parser for structured reading and surgical edits.

use crate::office::model::{
    Anchor, Block, BlockKind, InlineRun, Section, Table, TableCell, TableRow,
};
use std::collections::BTreeMap;

/// Parsed YAML frontmatter scalar entry with exact source byte spans.
#[derive(Clone, Debug)]
pub(super) struct FrontmatterEntry {
    pub key: String,
    pub value: String,
    /// Byte span of the entire line (excluding trailing `\r\n` or `\n`).
    pub line_span: (usize, usize),
    /// Whether the entry was a simple single-line scalar (`key: value`).
    pub is_simple_scalar: bool,
}

/// Optional YAML frontmatter block at the top of a Markdown file.
#[derive(Clone, Debug)]
pub(super) struct Frontmatter {
    /// Byte span covering from opening `---` through the end of closing `---`/`...` line (including trailing EOL if present).
    pub full_span: (usize, usize),
    /// Byte offset right at the start of the closing `---`/`...` line (where new keys can be inserted).
    pub closing_line_start: usize,
    pub entries: Vec<FrontmatterEntry>,
}

/// Byte spans for a single parsed GFM pipe-table cell.
#[derive(Clone, Debug)]
pub(super) struct ParsedCellSpan {
    pub row: usize,
    pub col: usize,
    pub block_index: usize,
    /// Exact byte span of the cell's trimmed content inside the source (between pipes/padding).
    pub content_span: (usize, usize),
    /// Exact byte span of the full inner slice between `|` delimiters (fallback when cell is empty).
    pub inner_span: (usize, usize),
    pub text: String,
}

/// One parsed Markdown block together with exact source byte spans for surgical edits.
#[derive(Clone, Debug)]
pub(super) struct ParsedBlock {
    pub block: Block,
    /// Full block span in the original UTF-8 string (excluding trailing line ending of the last line).
    pub full_span: (usize, usize),
    /// Span of the editable body text for single-line/prefix-preserving edits.
    /// For multi-line blockquotes or multi-line list items, see `line_prefix`.
    pub content_span: (usize, usize),
    /// Line-level prefix (e.g. `"> "` for blockquotes) preserved when rewriting multi-line content.
    pub line_prefix: Option<String>,
    /// Table cell spans when `block.kind == BlockKind::Table`.
    pub cell_spans: Vec<ParsedCellSpan>,
}

/// Complete span-tracked Markdown parse result.
#[derive(Clone, Debug)]
pub(super) struct ParsedMarkdown {
    pub body_start: usize,
    pub eol: &'static str,
    pub line_spans: Vec<(usize, usize)>,
    pub frontmatter: Option<Frontmatter>,
    pub blocks: Vec<ParsedBlock>,
    pub sections: Vec<Section>,
}

/// Parse UTF-8 Markdown into span-tracked blocks, tables, frontmatter, and sections.
pub(super) fn parse_markdown(source: &str) -> ParsedMarkdown {
    let has_bom = source.starts_with('\u{FEFF}');
    let body_start = if has_bom { '\u{FEFF}'.len_utf8() } else { 0 };
    let eol = detect_eol(&source[body_start..]);
    let line_spans = compute_line_spans(source, body_start);

    let mut line_idx = 0usize;
    let frontmatter = parse_frontmatter(source, &line_spans, &mut line_idx);

    let mut blocks = Vec::new();
    let mut table_count = 0usize;

    while line_idx < line_spans.len() {
        let (ls, le) = line_spans[line_idx];
        let line = &source[ls..le];
        if line.trim().is_empty() {
            line_idx += 1;
            continue;
        }

        let block_index = blocks.len();

        // 1. Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, lang)) = parse_fence_open(line) {
            let start_line_idx = line_idx;
            let open_end = line_end_with_eol(source, le);
            line_idx += 1;
            let mut close_line_idx = None;
            while line_idx < line_spans.len() {
                let (cls, cle) = line_spans[line_idx];
                if is_fence_close(&source[cls..cle], fence_char, fence_len) {
                    close_line_idx = Some(line_idx);
                    line_idx += 1;
                    break;
                }
                line_idx += 1;
            }
            let (full_end, end_line_num, inner_start, inner_end) = match close_line_idx {
                Some(ci) => {
                    let (cls, cle) = line_spans[ci];
                    let content_end = strip_trailing_eol_offset(source, open_end, cls);
                    (cle, ci + 1, open_end.min(content_end), content_end)
                }
                None => {
                    let last = line_spans.len() - 1;
                    let (_, cle) = line_spans[last];
                    (cle, last + 1, open_end.min(cle), cle)
                }
            };
            let code_text = if inner_start <= inner_end {
                normalize_line_endings(&source[inner_start..inner_end])
            } else {
                String::new()
            };
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::CodeBlock { language: lang },
                    text: code_text,
                    runs: Vec::new(),
                    table: None,
                    style: None,
                    line_span: Some((start_line_idx + 1, end_line_num)),
                    source_part: None,
                },
                full_span: (ls, full_end),
                content_span: (inner_start, inner_end),
                line_prefix: None,
                cell_spans: Vec::new(),
            });
            continue;
        }

        // 2. ATX Heading (# .. ######)
        if let Some((level, content_start_rel, content_end_rel)) = parse_atx_heading(line) {
            let content_start = ls + content_start_rel;
            let content_end = ls + content_end_rel;
            let text = source[content_start..content_end].to_owned();
            let runs = parse_inline_runs(&text);
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::Heading { level },
                    text,
                    runs,
                    table: None,
                    style: Some(format!("Heading{level}")),
                    line_span: Some((line_idx + 1, line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, le),
                content_span: (content_start, content_end),
                line_prefix: None,
                cell_spans: Vec::new(),
            });
            line_idx += 1;
            continue;
        }

        // 3. Thematic break (---, ***, ___) — check before list items so `* * *` is a break
        if is_thematic_break(line) {
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::ThematicBreak,
                    text: line.trim().to_owned(),
                    runs: Vec::new(),
                    table: None,
                    style: None,
                    line_span: Some((line_idx + 1, line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, le),
                content_span: (ls, le),
                line_prefix: None,
                cell_spans: Vec::new(),
            });
            line_idx += 1;
            continue;
        }

        // 4. Raw HTML block passthrough (<!-- ... --> or <tag...>)
        if let Some(tag) = parse_raw_html_start(line) {
            let start_line_idx = line_idx;
            let mut end_line_idx = line_idx;
            if tag == "comment" {
                while end_line_idx < line_spans.len() {
                    let (cls, cle) = line_spans[end_line_idx];
                    if source[cls..cle].contains("-->") {
                        break;
                    }
                    end_line_idx += 1;
                }
                if end_line_idx >= line_spans.len() {
                    end_line_idx = line_spans.len() - 1;
                }
            } else {
                let closing = format!("</{tag}>");
                if !line.to_ascii_lowercase().contains(&closing) {
                    while end_line_idx + 1 < line_spans.len() {
                        let (nls, nle) = line_spans[end_line_idx + 1];
                        let next_line = &source[nls..nle];
                        if next_line.trim().is_empty() {
                            break;
                        }
                        end_line_idx += 1;
                        if next_line.to_ascii_lowercase().contains(&closing) {
                            break;
                        }
                    }
                }
            }
            let full_end = line_spans[end_line_idx].1;
            let raw = normalize_line_endings(&source[ls..full_end]);
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::RawPassthrough { tag },
                    text: raw,
                    runs: Vec::new(),
                    table: None,
                    style: None,
                    line_span: Some((start_line_idx + 1, end_line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, full_end),
                content_span: (ls, full_end),
                line_prefix: None,
                cell_spans: Vec::new(),
            });
            line_idx = end_line_idx + 1;
            continue;
        }

        // 5. GFM Pipe Table (header row + separator row + 0+ body rows)
        if line_idx + 1 < line_spans.len()
            && looks_like_table_row(line)
            && is_table_separator(&source[line_spans[line_idx + 1].0..line_spans[line_idx + 1].1])
        {
            let start_line_idx = line_idx;
            let table_index = table_count;
            table_count += 1;

            let mut rows = Vec::new();
            let mut cell_spans = Vec::new();

            // Row 0 = header row
            let header_cells = split_table_cells(source, ls, le);
            let headers: Vec<String> = header_cells.iter().map(|c| c.text.clone()).collect();
            let mut header_row_cells = Vec::new();
            for (col, cell) in header_cells.into_iter().enumerate() {
                header_row_cells.push(TableCell {
                    anchor: Anchor::TableCell {
                        table_index,
                        row: 0,
                        col,
                        block_index: Some(block_index),
                    },
                    text: cell.text.clone(),
                    col_span: 1,
                    row_span: 1,
                });
                cell_spans.push(ParsedCellSpan {
                    row: 0,
                    col,
                    block_index,
                    content_span: cell.content_span,
                    inner_span: cell.inner_span,
                    text: cell.text,
                });
            }
            rows.push(TableRow {
                cells: header_row_cells,
            });

            // Skip header and separator rows
            line_idx += 2;
            let mut end_line_idx = start_line_idx + 1;
            let mut row_num = 1usize;

            while line_idx < line_spans.len() {
                let (rls, rle) = line_spans[line_idx];
                let rline = &source[rls..rle];
                if rline.trim().is_empty() || !looks_like_table_row(rline) {
                    break;
                }
                let parsed_cells = split_table_cells(source, rls, rle);
                let mut row_cells = Vec::new();
                for (col, cell) in parsed_cells.into_iter().enumerate() {
                    row_cells.push(TableCell {
                        anchor: Anchor::TableCell {
                            table_index,
                            row: row_num,
                            col,
                            block_index: Some(block_index),
                        },
                        text: cell.text.clone(),
                        col_span: 1,
                        row_span: 1,
                    });
                    cell_spans.push(ParsedCellSpan {
                        row: row_num,
                        col,
                        block_index,
                        content_span: cell.content_span,
                        inner_span: cell.inner_span,
                        text: cell.text,
                    });
                }
                rows.push(TableRow { cells: row_cells });
                end_line_idx = line_idx;
                row_num += 1;
                line_idx += 1;
            }

            let full_end = line_spans[end_line_idx].1;
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::Table,
                    text: String::new(),
                    runs: Vec::new(),
                    table: Some(Table {
                        index: table_index,
                        headers,
                        rows,
                    }),
                    style: None,
                    line_span: Some((start_line_idx + 1, end_line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, full_end),
                content_span: (ls, full_end),
                line_prefix: None,
                cell_spans,
            });
            continue;
        }

        // 6. Blockquote (`> ...`)
        if is_blockquote_line(line) {
            let start_line_idx = line_idx;
            let mut end_line_idx = line_idx;
            let mut quote_lines = Vec::new();
            let prefix = extract_blockquote_prefix(line);
            quote_lines.push(strip_blockquote_prefix(line).to_owned());
            line_idx += 1;
            while line_idx < line_spans.len() {
                let (qls, qle) = line_spans[line_idx];
                let qline = &source[qls..qle];
                if !is_blockquote_line(qline) {
                    break;
                }
                quote_lines.push(strip_blockquote_prefix(qline).to_owned());
                end_line_idx = line_idx;
                line_idx += 1;
            }
            let full_end = line_spans[end_line_idx].1;
            let text = quote_lines.join("\n");
            let runs = parse_inline_runs(&text);
            let content_start = if start_line_idx == end_line_idx {
                ls + prefix.len()
            } else {
                ls
            };
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::BlockQuote,
                    text,
                    runs,
                    table: None,
                    style: None,
                    line_span: Some((start_line_idx + 1, end_line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, full_end),
                content_span: (content_start, full_end),
                line_prefix: Some(prefix),
                cell_spans: Vec::new(),
            });
            continue;
        }

        // 7. List Item (unordered `-`, `*`, `+` or ordered `1.` / `1)`)
        if let Some(list_match) = parse_list_item_start(line) {
            let start_line_idx = line_idx;
            let mut end_line_idx = line_idx;
            let content_start = ls + list_match.content_offset;
            let mut text_parts = vec![source[content_start..le].to_owned()];
            line_idx += 1;
            // Absorb indented continuation lines that do not start another list item or block.
            while line_idx < line_spans.len() {
                let (cls, cle) = line_spans[line_idx];
                let cline = &source[cls..cle];
                if cline.trim().is_empty()
                    || parse_list_item_start(cline).is_some()
                    || parse_atx_heading(cline).is_some()
                    || parse_fence_open(cline).is_some()
                    || is_blockquote_line(cline)
                    || is_thematic_break(cline)
                {
                    break;
                }
                let leading_spaces = count_leading_spaces(cline);
                if leading_spaces < list_match.indent + 2 {
                    break;
                }
                text_parts.push(cline.trim_start().to_owned());
                end_line_idx = line_idx;
                line_idx += 1;
            }
            let full_end = line_spans[end_line_idx].1;
            let text = text_parts.join("\n");
            let runs = parse_inline_runs(&text);
            let continuation_prefix = " ".repeat(list_match.content_offset);
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::ListItem {
                        ordered: list_match.ordered,
                        depth: list_match.depth,
                        marker: Some(list_match.marker),
                    },
                    text,
                    runs,
                    table: None,
                    style: None,
                    line_span: Some((start_line_idx + 1, end_line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, full_end),
                content_span: (content_start, full_end),
                line_prefix: Some(continuation_prefix),
                cell_spans: Vec::new(),
            });
            continue;
        }

        // 8. Standalone image line `![alt](url)`
        if let Some(alt) = parse_standalone_image(line) {
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::ImagePlaceholder { alt: Some(alt) },
                    text: line.trim().to_owned(),
                    runs: Vec::new(),
                    table: None,
                    style: None,
                    line_span: Some((line_idx + 1, line_idx + 1)),
                    source_part: None,
                },
                full_span: (ls, le),
                content_span: (ls, le),
                line_prefix: None,
                cell_spans: Vec::new(),
            });
            line_idx += 1;
            continue;
        }

        // 9. Setext heading (single paragraph line followed by === or ---)
        if line_idx + 1 < line_spans.len()
            && let Some(level) = parse_setext_underline(
                &source[line_spans[line_idx + 1].0..line_spans[line_idx + 1].1],
            )
        {
            let full_end = line_spans[line_idx + 1].1;
            let text = line.trim().to_owned();
            let runs = parse_inline_runs(&text);
            let content_start = ls + line.len() - line.trim_start().len();
            let content_end = le - (line.len() - line.trim_end().len());
            blocks.push(ParsedBlock {
                block: Block {
                    anchor: Anchor::Block {
                        index: block_index,
                        id: None,
                    },
                    kind: BlockKind::Heading { level },
                    text,
                    runs,
                    table: None,
                    style: Some(format!("Heading{level}")),
                    line_span: Some((line_idx + 1, line_idx + 2)),
                    source_part: None,
                },
                full_span: (ls, full_end),
                content_span: (content_start, content_end),
                line_prefix: None,
                cell_spans: Vec::new(),
            });
            line_idx += 2;
            continue;
        }

        // 10. Regular paragraph (consecutive non-blank, non-block-starting lines)
        let start_line_idx = line_idx;
        let mut end_line_idx = line_idx;
        line_idx += 1;
        while line_idx < line_spans.len() {
            let (nls, nle) = line_spans[line_idx];
            let nline = &source[nls..nle];
            if nline.trim().is_empty()
                || parse_atx_heading(nline).is_some()
                || parse_fence_open(nline).is_some()
                || is_thematic_break(nline)
                || is_blockquote_line(nline)
                || parse_list_item_start(nline).is_some()
                || parse_raw_html_start(nline).is_some()
                || (line_idx + 1 < line_spans.len()
                    && looks_like_table_row(nline)
                    && is_table_separator(
                        &source[line_spans[line_idx + 1].0..line_spans[line_idx + 1].1],
                    ))
            {
                break;
            }
            end_line_idx = line_idx;
            line_idx += 1;
        }
        let full_end = line_spans[end_line_idx].1;
        let text = normalize_line_endings(&source[ls..full_end]);
        let runs = parse_inline_runs(&text);
        blocks.push(ParsedBlock {
            block: Block {
                anchor: Anchor::Block {
                    index: block_index,
                    id: None,
                },
                kind: BlockKind::Paragraph,
                text,
                runs,
                table: None,
                style: None,
                line_span: Some((start_line_idx + 1, end_line_idx + 1)),
                source_part: None,
            },
            full_span: (ls, full_end),
            content_span: (ls, full_end),
            line_prefix: None,
            cell_spans: Vec::new(),
        });
    }

    let sections = build_sections(&blocks);

    ParsedMarkdown {
        body_start,
        eol,
        line_spans,
        frontmatter,
        blocks,
        sections,
    }
}

/// Structured metadata fields extracted from YAML frontmatter.
pub(super) struct FrontmatterMeta {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub description: Option<String>,
    pub created: Option<String>,
    pub modified: Option<String>,
    pub language: Option<String>,
    pub custom: BTreeMap<String, String>,
}

/// Extract YAML frontmatter key/value pairs into standard metadata slots + custom map.
pub(super) fn frontmatter_metadata(fm: &Frontmatter) -> FrontmatterMeta {
    let mut title = None;
    let mut author = None;
    let mut subject = None;
    let mut description = None;
    let mut created = None;
    let mut modified = None;
    let mut language = None;
    let mut custom = BTreeMap::new();

    for entry in &fm.entries {
        if !entry.is_simple_scalar || entry.value.is_empty() {
            continue;
        }
        match entry.key.to_ascii_lowercase().as_str() {
            "title" => title = Some(entry.value.clone()),
            "author" => author = Some(entry.value.clone()),
            "subject" => subject = Some(entry.value.clone()),
            "description" => description = Some(entry.value.clone()),
            "created" | "date" => {
                if created.is_none() || entry.key.eq_ignore_ascii_case("created") {
                    created = Some(entry.value.clone());
                }
                if entry.key.eq_ignore_ascii_case("date") {
                    custom.insert(entry.key.clone(), entry.value.clone());
                }
            }
            "modified" | "updated" => {
                if modified.is_none() || entry.key.eq_ignore_ascii_case("modified") {
                    modified = Some(entry.value.clone());
                }
                if entry.key.eq_ignore_ascii_case("updated") {
                    custom.insert(entry.key.clone(), entry.value.clone());
                }
            }
            "language" | "lang" => language = Some(entry.value.clone()),
            _ => {
                custom.insert(entry.key.clone(), entry.value.clone());
            }
        }
    }

    FrontmatterMeta {
        title,
        author,
        subject,
        description,
        created,
        modified,
        language,
        custom,
    }
}

pub(super) fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

pub(super) fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn compute_line_spans(source: &str, body_start: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = source.as_bytes();
    let mut pos = body_start;
    if pos >= bytes.len() {
        return spans;
    }
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            pos += 1;
        }
        let mut end = pos;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        spans.push((start, end));
        if pos < bytes.len() && bytes[pos] == b'\n' {
            pos += 1;
        }
    }
    spans
}

fn line_end_with_eol(source: &str, line_end: usize) -> usize {
    let bytes = source.as_bytes();
    if bytes.get(line_end) == Some(&b'\r') && bytes.get(line_end + 1) == Some(&b'\n') {
        line_end + 2
    } else if bytes.get(line_end) == Some(&b'\n') {
        line_end + 1
    } else {
        line_end
    }
}

fn strip_trailing_eol_offset(source: &str, floor: usize, pos: usize) -> usize {
    let bytes = source.as_bytes();
    if pos >= floor + 2 && bytes[pos - 2] == b'\r' && bytes[pos - 1] == b'\n' {
        pos - 2
    } else if pos > floor && bytes[pos - 1] == b'\n' {
        pos - 1
    } else {
        pos
    }
}

fn parse_frontmatter(
    source: &str,
    line_spans: &[(usize, usize)],
    line_idx: &mut usize,
) -> Option<Frontmatter> {
    let (first_s, first_e) = *line_spans.first()?;
    if source[first_s..first_e].trim() != "---" {
        return None;
    }
    let mut closing = None;
    for (idx, &(ls, le)) in line_spans.iter().enumerate().skip(1) {
        let trimmed = source[ls..le].trim();
        if trimmed == "---" || trimmed == "..." {
            closing = Some(idx);
            break;
        }
    }
    let close_idx = closing?;
    let mut entries = Vec::new();
    for &(ls, le) in &line_spans[1..close_idx] {
        let line = &source[ls..le];
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        // Only top-level `key: value` lines (no leading indentation).
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some((raw_key, raw_val)) = line.split_once(':') {
            let key = raw_key.trim();
            if key.is_empty()
                || !key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                continue;
            }
            let val_trimmed = raw_val.trim();
            let is_simple_scalar = !val_trimmed.is_empty()
                && !matches!(val_trimmed, "|" | ">" | "|-" | ">-" | "|+" | ">+")
                && !val_trimmed.starts_with('[')
                && !val_trimmed.starts_with('{');
            let value = if is_simple_scalar {
                unquote_yaml_scalar(val_trimmed)
            } else {
                String::new()
            };
            entries.push(FrontmatterEntry {
                key: key.to_owned(),
                value,
                line_span: (ls, le),
                is_simple_scalar,
            });
        }
    }
    let (close_s, close_e) = line_spans[close_idx];
    let full_end = line_end_with_eol(source, close_e);
    *line_idx = close_idx + 1;
    Some(Frontmatter {
        full_span: (first_s, full_end),
        closing_line_start: close_s,
        entries,
    })
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

fn parse_fence_open(line: &str) -> Option<(char, usize, Option<String>)> {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let fence_len = trimmed.chars().take_while(|&c| c == first).count();
    if fence_len < 3 {
        return None;
    }
    let rest = trimmed[fence_len..].trim();
    // Backtick fences cannot contain backticks in the info string.
    if first == '`' && rest.contains('`') {
        return None;
    }
    let lang = rest
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((first, fence_len, lang))
}

fn is_fence_close(line: &str, fence_char: char, min_len: usize) -> bool {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn parse_atx_heading(line: &str) -> Option<(u8, usize, usize)> {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after_hashes = &trimmed[hashes..];
    if !after_hashes.is_empty() && !after_hashes.starts_with(' ') && !after_hashes.starts_with('\t')
    {
        return None;
    }
    let content_ws = after_hashes.len() - after_hashes.trim_start().len();
    let content_start = indent + hashes + content_ws;
    let mut content_end = line.len();
    // Trim trailing whitespace and optional closing `#` sequence preceded by whitespace.
    while content_end > content_start && matches!(line.as_bytes()[content_end - 1], b' ' | b'\t') {
        content_end -= 1;
    }
    let mut probe = content_end;
    while probe > content_start && line.as_bytes()[probe - 1] == b'#' {
        probe -= 1;
    }
    if probe < content_end
        && (probe == content_start || matches!(line.as_bytes()[probe - 1], b' ' | b'\t'))
    {
        content_end = probe;
        while content_end > content_start
            && matches!(line.as_bytes()[content_end - 1], b' ' | b'\t')
        {
            content_end -= 1;
        }
    }
    Some((hashes as u8, content_start, content_end))
}

fn is_thematic_break(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let mut marker = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if matches!(ch, ' ' | '\t') {
            continue;
        }
        if matches!(ch, '-' | '*' | '_') {
            match marker {
                None => {
                    marker = Some(ch);
                    count += 1;
                }
                Some(m) if m == ch => count += 1,
                _ => return false,
            }
        } else {
            return false;
        }
    }
    count >= 3
}

fn parse_setext_underline(line: &str) -> Option<u8> {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        Some(1)
    } else if trimmed.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn parse_raw_html_start(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    if trimmed.starts_with("<!--") {
        return Some("comment".to_owned());
    }
    let rest = trimmed.strip_prefix('<')?;
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    if name_len == 0 {
        return None;
    }
    let tag = rest[..name_len].to_ascii_lowercase();
    let after = rest.as_bytes().get(name_len).copied();
    if !matches!(after, Some(b' ' | b'\t' | b'>' | b'/') | None) {
        return None;
    }
    // Common HTML block tags preserved verbatim.
    if matches!(
        tag.as_str(),
        "details"
            | "summary"
            | "div"
            | "section"
            | "table"
            | "figure"
            | "figcaption"
            | "aside"
            | "header"
            | "footer"
            | "nav"
            | "main"
            | "article"
            | "pre"
            | "style"
            | "script"
            | "iframe"
            | "p"
            | "ul"
            | "ol"
            | "dl"
            | "hr"
            | "br"
    ) {
        Some(tag)
    } else {
        None
    }
}

fn looks_like_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('|') {
        return false;
    }
    // Must contain at least one unescaped pipe.
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            return true;
        }
        i += 1;
    }
    false
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed);
    let mut cell_count = 0usize;
    for part in inner.split('|') {
        let cell = part.trim();
        if cell.is_empty() {
            return false;
        }
        let core = cell
            .strip_prefix(':')
            .unwrap_or(cell)
            .strip_suffix(':')
            .unwrap_or(cell);
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return false;
        }
        cell_count += 1;
    }
    cell_count > 0
}

struct SplitCell {
    content_span: (usize, usize),
    inner_span: (usize, usize),
    text: String,
}

fn split_table_cells(source: &str, line_start: usize, line_end: usize) -> Vec<SplitCell> {
    let line = &source[line_start..line_end];
    let bytes = line.as_bytes();
    let mut pipe_positions = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            pipe_positions.push(i);
        }
        i += 1;
    }

    // Determine effective leading/trailing boundaries.
    let trim_start = line.len() - line.trim_start().len();
    let trim_end = line.trim_end().len();
    let has_leading_pipe = pipe_positions.first().copied() == Some(trim_start);
    let has_trailing_pipe = pipe_positions.last().copied() == Some(trim_end.saturating_sub(1));

    let mut boundaries = Vec::new();
    if !has_leading_pipe {
        boundaries.push(trim_start);
    }
    for &p in &pipe_positions {
        boundaries.push(p);
    }
    if !has_trailing_pipe {
        boundaries.push(trim_end);
    }

    let mut cells = Vec::new();
    for pair in boundaries.windows(2) {
        let left_bound = pair[0];
        let right_bound = pair[1];
        let raw_start = if bytes.get(left_bound) == Some(&b'|') {
            left_bound + 1
        } else {
            left_bound
        };
        let raw_end = right_bound;
        if raw_start > raw_end {
            continue;
        }
        let slice = &line[raw_start..raw_end];
        let leading_ws = slice.len() - slice.trim_start().len();
        let trimmed = slice.trim();
        let content_start = line_start + raw_start + leading_ws;
        let content_end = content_start + trimmed.len();
        cells.push(SplitCell {
            content_span: (content_start, content_end),
            inner_span: (line_start + raw_start, line_start + raw_end),
            text: unescape_table_cell(trimmed),
        });
    }
    cells
}

fn unescape_table_cell(raw: &str) -> String {
    raw.replace(r"\|", "|")
}

pub(super) fn escape_table_cell(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_backslash = false;
    for ch in text.chars() {
        if ch == '|' && !prev_backslash {
            out.push('\\');
        }
        out.push(ch);
        prev_backslash = ch == '\\' && !prev_backslash;
    }
    out
}

fn is_blockquote_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    line.len() - trimmed.len() <= 3 && trimmed.starts_with('>')
}

fn extract_blockquote_prefix(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    let after_gt = &trimmed[1..];
    if after_gt.starts_with(' ') {
        line[..indent + 2].to_owned()
    } else {
        line[..indent + 1].to_owned()
    }
}

fn strip_blockquote_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    let after_gt = trimmed.strip_prefix('>').unwrap_or(trimmed);
    after_gt.strip_prefix(' ').unwrap_or(after_gt)
}

struct ListMatch {
    ordered: bool,
    indent: usize,
    depth: u8,
    marker: String,
    content_offset: usize,
}

fn count_leading_spaces(line: &str) -> usize {
    let mut spaces = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => spaces += 1,
            '\t' => spaces += 4,
            _ => break,
        }
    }
    spaces
}

fn parse_list_item_start(line: &str) -> Option<ListMatch> {
    let trimmed = line.trim_start();
    let indent_bytes = line.len() - trimmed.len();
    let indent = count_leading_spaces(line);
    let depth = (indent / 2).min(u8::MAX as usize) as u8;

    // Unordered: -, *, + followed by space/tab
    if let Some(first) = trimmed.chars().next()
        && matches!(first, '-' | '*' | '+')
    {
        let after = &trimmed[1..];
        if after.starts_with(' ') || after.starts_with('\t') {
            let ws = after.len() - after.trim_start().len();
            let mut content_offset = indent_bytes + 1 + ws;
            let mut marker = first.to_string();
            let rest = &line[content_offset..];
            if let Some(task_rest) = rest
                .strip_prefix("[ ] ")
                .or_else(|| rest.strip_prefix("[x] "))
                .or_else(|| rest.strip_prefix("[X] "))
            {
                let consumed = rest.len() - task_rest.len();
                marker = format!("{first} {}", &rest[..3]);
                content_offset += consumed;
            }
            return Some(ListMatch {
                ordered: false,
                indent,
                depth,
                marker,
                content_offset,
            });
        }
    }

    // Ordered: 1..9 digits followed by '.' or ')' and space/tab
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        let punct = trimmed.as_bytes().get(digits).copied()?;
        if matches!(punct, b'.' | b')') {
            let after = &trimmed[digits + 1..];
            if after.starts_with(' ') || after.starts_with('\t') {
                let ws = after.len() - after.trim_start().len();
                let marker = trimmed[..digits + 1].to_owned();
                let content_offset = indent_bytes + digits + 1 + ws;
                return Some(ListMatch {
                    ordered: true,
                    indent,
                    depth,
                    marker,
                    content_offset,
                });
            }
        }
    }

    None
}

fn parse_standalone_image(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("![")?;
    let close_bracket = rest.find("](")?;
    let alt = &rest[..close_bracket];
    let after = &rest[close_bracket + 2..];
    if after.ends_with(')') && !after[..after.len() - 1].contains(')') {
        Some(alt.to_owned())
    } else {
        None
    }
}

fn build_sections(blocks: &[ParsedBlock]) -> Vec<Section> {
    if blocks.is_empty() {
        return Vec::new();
    }
    let mut heading_indices = Vec::new();
    for (idx, pb) in blocks.iter().enumerate() {
        if let BlockKind::Heading { level } = pb.block.kind {
            heading_indices.push((idx, level, pb.block.text.clone()));
        }
    }
    let mut sections = Vec::new();
    if heading_indices.is_empty() {
        sections.push(Section {
            index: 0,
            heading: None,
            level: None,
            block_range: (0, blocks.len()),
        });
        return sections;
    }
    if heading_indices[0].0 > 0 {
        sections.push(Section {
            index: sections.len(),
            heading: None,
            level: None,
            block_range: (0, heading_indices[0].0),
        });
    }
    for (i, &(start_idx, level, ref title)) in heading_indices.iter().enumerate() {
        let end_idx = heading_indices
            .get(i + 1)
            .map_or(blocks.len(), |&(next, _, _)| next);
        sections.push(Section {
            index: sections.len(),
            heading: Some(title.clone()),
            level: Some(level),
            block_range: (start_idx, end_idx),
        });
    }
    sections
}

/// Lightweight inline Markdown run tokenizer for `Block::runs`.
pub(super) fn parse_inline_runs(text: &str) -> Vec<InlineRun> {
    let mut runs = Vec::new();
    let mut plain_buf = String::new();
    let mut i = 0usize;
    let bytes = text.as_bytes();

    let flush_plain = |buf: &mut String, out: &mut Vec<InlineRun>| {
        if !buf.is_empty() {
            out.push(InlineRun::plain(std::mem::take(buf)));
        }
    };

    while i < bytes.len() {
        let rest = &text[i..];

        // Inline code: `...`
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
            && end > 0
        {
            flush_plain(&mut plain_buf, &mut runs);
            runs.push(InlineRun {
                text: after[..end].to_owned(),
                code: true,
                ..InlineRun::default()
            });
            i += 1 + end + 1;
            continue;
        }

        // Bold: **...**
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
            && end > 0
        {
            flush_plain(&mut plain_buf, &mut runs);
            runs.push(InlineRun {
                text: after[..end].to_owned(),
                bold: true,
                ..InlineRun::default()
            });
            i += 2 + end + 2;
            continue;
        }

        // Strikethrough: ~~...~~
        if let Some(after) = rest.strip_prefix("~~")
            && let Some(end) = after.find("~~")
            && end > 0
        {
            flush_plain(&mut plain_buf, &mut runs);
            runs.push(InlineRun {
                text: after[..end].to_owned(),
                strikethrough: true,
                ..InlineRun::default()
            });
            i += 2 + end + 2;
            continue;
        }

        // Italic: *...*
        if let Some(after) = rest.strip_prefix('*')
            && !after.starts_with('*')
            && !after.starts_with(' ')
            && let Some(end) = after.find('*')
            && end > 0
        {
            flush_plain(&mut plain_buf, &mut runs);
            runs.push(InlineRun {
                text: after[..end].to_owned(),
                italic: true,
                ..InlineRun::default()
            });
            i += 1 + end + 1;
            continue;
        }

        // Link: [label](url)
        if let Some(after) = rest.strip_prefix('[')
            && let Some(mid) = after.find("](")
            && mid > 0
            && let Some(end_rel) = after[mid + 2..].find(')')
        {
            let label = &after[..mid];
            let url = &after[mid + 2..mid + 2 + end_rel];
            if !label.contains('\n') && !url.contains('\n') {
                flush_plain(&mut plain_buf, &mut runs);
                runs.push(InlineRun {
                    text: label.to_owned(),
                    link: Some(url.to_owned()),
                    ..InlineRun::default()
                });
                i += 1 + mid + 2 + end_rel + 1;
                continue;
            }
        }

        let ch = rest.chars().next().expect("non-empty slice");
        plain_buf.push(ch);
        i += ch.len_utf8();
    }

    flush_plain(&mut plain_buf, &mut runs);
    runs
}
