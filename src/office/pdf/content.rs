//! PDF page content-stream tokenizer, font resource loader, text extractor,
//! Form XObject recursion, image/scanned-page detection, and annotation reader.

use crate::office::error::OfficeResult;
use crate::office::pdf::encoding::{
    BaseEncoding, FontDecoder, ToUnicodeCMap, decode_pdf_text_string, glyph_name_to_string,
};
use crate::office::pdf::parser::{
    Cursor, PdfDocument, PdfObj, PdfPageNode, is_pdf_delimiter, is_pdf_ws, parse_hex_string,
    parse_literal_string, parse_name, parse_number_token,
};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum nesting depth when descending into Form XObjects via `Do`.
const MAX_FORM_DEPTH: usize = 8;

/// Extracted text annotation note from a page's `/Annots` array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtractedAnnotation {
    pub subtype: String,
    pub author: Option<String>,
    pub contents: String,
}

/// Complete extraction result for a single PDF page.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExtractedPage {
    /// Logical text blocks extracted from the page's content streams (excluding annotations).
    pub text_blocks: Vec<String>,
    /// Joined page text extracted from content streams.
    pub content_text: String,
    /// Text/FreeText annotations present in the page's `/Annots` array.
    pub annotations: Vec<ExtractedAnnotation>,
    /// True if image XObjects or inline images were drawn on this page.
    pub has_images: bool,
    /// Number of glyph codes that could not be mapped to Unicode.
    pub unmapped_glyphs: usize,
    /// Distinct reasons why complex/unmapped glyph encoding was flagged.
    pub complex_encoding_reasons: Vec<String>,
    /// Distinct unsupported stream filters encountered while decoding content streams.
    pub unsupported_filters: Vec<String>,
}

/// Extract text, annotations, and limitation signals for one PDF page.
pub(crate) fn extract_page(
    doc: &mut PdfDocument<'_>,
    page: &PdfPageNode,
) -> OfficeResult<ExtractedPage> {
    // 1. Read page annotations (`/Annots`) regardless of content-stream state.
    let mut result = ExtractedPage {
        annotations: extract_page_annotations(doc, &page.dict)?,
        ..ExtractedPage::default()
    };

    // 2. Load page `/Resources` (fonts + XObjects).
    let resources_dict = resolve_dict_opt(doc, page.resources.as_ref())?;
    let fonts = load_fonts(doc, resources_dict.as_ref())?;

    // 3. Collect and decode all `/Contents` streams.
    let content_bytes = collect_page_contents(doc, &page.dict, &mut result.unsupported_filters)?;
    if !content_bytes.is_empty() {
        let mut state = TextExtractor::new();
        let mut visited_forms = BTreeSet::new();
        run_content_stream(
            doc,
            &content_bytes,
            resources_dict.as_ref(),
            &fonts,
            &mut state,
            &mut result,
            &mut visited_forms,
            0,
        )?;
        state.finish(&mut result.text_blocks);
    }

    result.content_text = result.text_blocks.join("\n\n");
    Ok(result)
}

/// Extract readable `/Subtype /Text` and `/FreeText` annotations from a page dictionary.
pub(crate) fn extract_page_annotations(
    doc: &mut PdfDocument<'_>,
    page_dict: &BTreeMap<String, PdfObj>,
) -> OfficeResult<Vec<ExtractedAnnotation>> {
    let mut out = Vec::new();
    let Some(annots_obj) = page_dict.get("Annots").cloned() else {
        return Ok(out);
    };
    let Some(resolved) = doc.resolve(&annots_obj)? else {
        return Ok(out);
    };
    let Some(arr) = resolved.as_array() else {
        return Ok(out);
    };
    for item in arr.iter().take(2_048) {
        let Some(annot_obj) = doc.resolve(item)? else {
            continue;
        };
        let Some(dict) = annot_obj.as_dict() else {
            continue;
        };
        let subtype = dict
            .get("Subtype")
            .and_then(PdfObj::as_name)
            .unwrap_or("")
            .to_owned();
        if !matches!(
            subtype.as_str(),
            "Text" | "FreeText" | "Highlight" | "Popup"
        ) {
            continue;
        }
        let Some(contents_obj) = dict.get("Contents").cloned() else {
            continue;
        };
        let Some(contents_res) = doc.resolve(&contents_obj)? else {
            continue;
        };
        let Some(raw) = contents_res.as_bytes() else {
            continue;
        };
        let contents = decode_pdf_text_string(raw);
        if contents.trim().is_empty() {
            continue;
        }
        let author = if let Some(t_obj) = dict.get("T").cloned()
            && let Some(t_res) = doc.resolve(&t_obj)?
            && let Some(t_bytes) = t_res.as_bytes()
        {
            let a = decode_pdf_text_string(t_bytes);
            if a.trim().is_empty() { None } else { Some(a) }
        } else {
            None
        };
        out.push(ExtractedAnnotation {
            subtype,
            author,
            contents,
        });
    }
    Ok(out)
}

fn resolve_dict_opt(
    doc: &mut PdfDocument<'_>,
    obj: Option<&PdfObj>,
) -> OfficeResult<Option<BTreeMap<String, PdfObj>>> {
    let Some(raw) = obj.cloned() else {
        return Ok(None);
    };
    let Some(resolved) = doc.resolve(&raw)? else {
        return Ok(None);
    };
    Ok(resolved.as_dict().cloned())
}

fn collect_page_contents(
    doc: &mut PdfDocument<'_>,
    page_dict: &BTreeMap<String, PdfObj>,
    unsupported_filters: &mut Vec<String>,
) -> OfficeResult<Vec<u8>> {
    let Some(contents_obj) = page_dict.get("Contents").cloned() else {
        return Ok(Vec::new());
    };
    let Some(resolved) = doc.resolve(&contents_obj)? else {
        return Ok(Vec::new());
    };
    let mut combined = Vec::new();
    match resolved {
        PdfObj::Stream { dict, data } => {
            let decoded = doc.decode_stream_raw(&dict, &data)?;
            if let Some(f) = decoded.unsupported_filter {
                push_unique(unsupported_filters, f);
            } else {
                combined.extend_from_slice(&decoded.bytes);
            }
        }
        PdfObj::Array(arr) => {
            for item in arr {
                if let Some(PdfObj::Stream { dict, data }) = doc.resolve(&item)? {
                    let decoded = doc.decode_stream_raw(&dict, &data)?;
                    if let Some(f) = decoded.unsupported_filter {
                        push_unique(unsupported_filters, f);
                    } else {
                        if !combined.is_empty() {
                            combined.push(b'\n');
                        }
                        combined.extend_from_slice(&decoded.bytes);
                    }
                }
            }
        }
        _ => {}
    }
    Ok(combined)
}

fn load_fonts(
    doc: &mut PdfDocument<'_>,
    resources: Option<&BTreeMap<String, PdfObj>>,
) -> OfficeResult<BTreeMap<String, FontDecoder>> {
    let mut out = BTreeMap::new();
    let Some(res) = resources else {
        return Ok(out);
    };
    let Some(font_dict) = resolve_dict_opt(doc, res.get("Font"))? else {
        return Ok(out);
    };
    for (font_key, font_ref) in font_dict {
        let Some(font_obj) = doc.resolve(&font_ref)? else {
            continue;
        };
        let Some(fdict) = font_obj.as_dict().cloned() else {
            continue;
        };
        let decoder = build_font_decoder(doc, &font_key, &fdict)?;
        out.insert(font_key, decoder);
    }
    Ok(out)
}

fn build_font_decoder(
    doc: &mut PdfDocument<'_>,
    font_key: &str,
    fdict: &BTreeMap<String, PdfObj>,
) -> OfficeResult<FontDecoder> {
    let mut decoder = FontDecoder {
        name: fdict
            .get("BaseFont")
            .and_then(PdfObj::as_name)
            .unwrap_or(font_key)
            .to_owned(),
        ..FontDecoder::default()
    };

    // 1. Parse `/ToUnicode` CMap stream if present.
    if let Some(tu_ref) = fdict.get("ToUnicode").cloned()
        && let Some(PdfObj::Stream { dict, data }) = doc.resolve(&tu_ref)?
        && let Ok(decoded) = doc.decode_stream_raw(&dict, &data)
        && decoded.unsupported_filter.is_none()
    {
        let cmap = ToUnicodeCMap::parse(&decoded.bytes);
        if cmap.is_truncated() {
            decoder.complex_reason = Some(format!(
                "Font '{}' /ToUnicode CMap exceeded the {} entry limit and was truncated",
                decoder.name,
                ToUnicodeCMap::MAX_ENTRIES,
            ));
        }
        if !cmap.is_empty() {
            decoder.to_unicode = Some(cmap);
        }
    }

    // 2. Inspect `/Subtype` and `/Encoding`.
    let subtype = fdict.get("Subtype").and_then(PdfObj::as_name).unwrap_or("");
    if subtype == "Type0" && decoder.to_unicode.is_none() {
        let enc_name = fdict
            .get("Encoding")
            .and_then(PdfObj::as_name)
            .unwrap_or("unknown");
        let cjk_hint = detect_cid_ordering(doc, fdict)?;
        decoder.complex_without_tounicode = true;
        decoder.complex_reason = Some(match cjk_hint {
            Some(ordering) => format!(
                "Font '{}' (Type0 / {} / CID ordering '{}') lacks a /ToUnicode CMap",
                decoder.name, enc_name, ordering
            ),
            None => format!(
                "Font '{}' (Type0 / {}) lacks a /ToUnicode CMap",
                decoder.name, enc_name
            ),
        });
        return Ok(decoder);
    }

    if let Some(enc_ref) = fdict.get("Encoding").cloned()
        && let Some(enc_obj) = doc.resolve(&enc_ref)?
    {
        match enc_obj {
            PdfObj::Name(name) => {
                decoder.base = parse_base_encoding(&name);
            }
            PdfObj::Dict(enc_dict) => {
                if let Some(base_name) = enc_dict.get("BaseEncoding").and_then(PdfObj::as_name) {
                    decoder.base = parse_base_encoding(base_name);
                }
                if let Some(diffs_obj) = enc_dict.get("Differences").cloned()
                    && let Some(diffs_res) = doc.resolve(&diffs_obj)?
                    && let Some(arr) = diffs_res.as_array()
                {
                    let mut code: u32 = 0;
                    for item in arr {
                        match item {
                            PdfObj::Int(n) if *n >= 0 => code = *n as u32,
                            PdfObj::Name(glyph_name) => {
                                if let Ok(byte_code) = u8::try_from(code)
                                    && let Some(mapped) = glyph_name_to_string(glyph_name)
                                {
                                    decoder.differences.insert(byte_code, mapped);
                                }
                                code = code.saturating_add(1);
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    } else if decoder.to_unicode.is_none() {
        // Check if FontDescriptor marks a symbolic custom subset font (bit 3 = 0x04)
        // with no Encoding and no ToUnicode CMap.
        if let Some(fd_ref) = fdict.get("FontDescriptor").cloned()
            && let Some(fd_obj) = doc.resolve(&fd_ref)?
            && let Some(fd_dict) = fd_obj.as_dict()
            && let Some(flags) = fd_dict.get("Flags").and_then(PdfObj::as_int)
            && (flags & 4) != 0
        {
            decoder.complex_without_tounicode = true;
            decoder.complex_reason = Some(format!(
                "Symbolic subset font '{}' lacks /Encoding and /ToUnicode CMap",
                decoder.name
            ));
        }
    }

    Ok(decoder)
}

fn detect_cid_ordering(
    doc: &mut PdfDocument<'_>,
    fdict: &BTreeMap<String, PdfObj>,
) -> OfficeResult<Option<String>> {
    let Some(desc_ref) = fdict.get("DescendantFonts").cloned() else {
        return Ok(None);
    };
    let Some(desc_obj) = doc.resolve(&desc_ref)? else {
        return Ok(None);
    };
    let Some(arr) = desc_obj.as_array() else {
        return Ok(None);
    };
    let Some(first) = arr.first() else {
        return Ok(None);
    };
    let Some(cid_obj) = doc.resolve(first)? else {
        return Ok(None);
    };
    let Some(cid_dict) = cid_obj.as_dict() else {
        return Ok(None);
    };
    let Some(csi_ref) = cid_dict.get("CIDSystemInfo").cloned() else {
        return Ok(None);
    };
    let Some(csi_obj) = doc.resolve(&csi_ref)? else {
        return Ok(None);
    };
    let Some(csi_dict) = csi_obj.as_dict() else {
        return Ok(None);
    };
    let Some(ord_obj) = csi_dict.get("Ordering").cloned() else {
        return Ok(None);
    };
    let Some(ord_res) = doc.resolve(&ord_obj)? else {
        return Ok(None);
    };
    Ok(ord_res.as_bytes().map(decode_pdf_text_string))
}

fn parse_base_encoding(name: &str) -> BaseEncoding {
    match name {
        "MacRomanEncoding" => BaseEncoding::MacRoman,
        "StandardEncoding" => BaseEncoding::Standard,
        "PDFDocEncoding" => BaseEncoding::PdfDoc,
        _ => BaseEncoding::WinAnsi,
    }
}

/// Content stream token (operand or operator).
#[derive(Clone, Debug)]
enum ContentToken {
    Operand(PdfObj),
    Operator(String),
}

#[allow(clippy::too_many_arguments)]
fn run_content_stream(
    doc: &mut PdfDocument<'_>,
    stream_bytes: &[u8],
    resources: Option<&BTreeMap<String, PdfObj>>,
    fonts: &BTreeMap<String, FontDecoder>,
    state: &mut TextExtractor,
    page_out: &mut ExtractedPage,
    visited_forms: &mut BTreeSet<u32>,
    depth: usize,
) -> OfficeResult<()> {
    let tokens = tokenize_content_stream(stream_bytes);
    let mut operands: Vec<PdfObj> = Vec::new();
    let default_font = FontDecoder::default();

    for token in tokens {
        match token {
            ContentToken::Operand(obj) => {
                if operands.len() < 256 {
                    operands.push(obj);
                }
            }
            ContentToken::Operator(op) => {
                match op.as_str() {
                    "BT" => {
                        state.begin_text();
                    }
                    "ET" => {
                        state.end_text();
                    }
                    "Tf" => {
                        if operands.len() >= 2 {
                            let font_name = operands[operands.len() - 2]
                                .as_name()
                                .unwrap_or("")
                                .to_owned();
                            let font_size = operands[operands.len() - 1]
                                .as_f64()
                                .unwrap_or(12.0)
                                .abs()
                                .max(1.0);
                            state.current_font = font_name;
                            state.font_size = font_size;
                        }
                    }
                    "TL" => {
                        if let Some(leading) = operands.last().and_then(PdfObj::as_f64) {
                            state.leading = leading;
                        }
                    }
                    "Td" => {
                        if operands.len() >= 2 {
                            let tx = operands[operands.len() - 2].as_f64().unwrap_or(0.0);
                            let ty = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                            state.move_text(tx, ty);
                        }
                    }
                    "TD" => {
                        if operands.len() >= 2 {
                            let tx = operands[operands.len() - 2].as_f64().unwrap_or(0.0);
                            let ty = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                            state.leading = -ty;
                            state.move_text(tx, ty);
                        }
                    }
                    "Tm" => {
                        if operands.len() >= 6 {
                            let n = operands.len();
                            let e = operands[n - 2].as_f64().unwrap_or(0.0);
                            let f = operands[n - 1].as_f64().unwrap_or(0.0);
                            state.set_matrix(e, f);
                        }
                    }
                    "T*" => {
                        let dy = -state.leading;
                        state.move_text(0.0, dy);
                    }
                    "Tj" => {
                        if let Some(raw) = operands.last().and_then(PdfObj::as_bytes) {
                            let font = fonts.get(&state.current_font).unwrap_or(&default_font);
                            show_string(font, raw, state, page_out);
                        }
                    }
                    "'" => {
                        let dy = -state.leading;
                        state.move_text(0.0, dy);
                        if let Some(raw) = operands.last().and_then(PdfObj::as_bytes) {
                            let font = fonts.get(&state.current_font).unwrap_or(&default_font);
                            show_string(font, raw, state, page_out);
                        }
                    }
                    "\"" => {
                        let dy = -state.leading;
                        state.move_text(0.0, dy);
                        if let Some(raw) = operands.last().and_then(PdfObj::as_bytes) {
                            let font = fonts.get(&state.current_font).unwrap_or(&default_font);
                            show_string(font, raw, state, page_out);
                        }
                    }
                    "TJ" => {
                        if let Some(arr) = operands.last().and_then(PdfObj::as_array) {
                            let font = fonts.get(&state.current_font).unwrap_or(&default_font);
                            for item in arr {
                                match item {
                                    PdfObj::Str(raw) => show_string(font, raw, state, page_out),
                                    PdfObj::Int(adj) if *adj <= -120 => {
                                        state.insert_space_if_needed()
                                    }
                                    PdfObj::Real(adj) if *adj <= -120.0 => {
                                        state.insert_space_if_needed()
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "BI" => {
                        page_out.has_images = true;
                    }
                    "Do" => {
                        if let Some(xobj_name) = operands.last().and_then(PdfObj::as_name) {
                            handle_xobject(
                                doc,
                                xobj_name,
                                resources,
                                fonts,
                                state,
                                page_out,
                                visited_forms,
                                depth,
                            )?;
                        }
                    }
                    _ => {}
                }
                operands.clear();
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_xobject(
    doc: &mut PdfDocument<'_>,
    xobj_name: &str,
    resources: Option<&BTreeMap<String, PdfObj>>,
    parent_fonts: &BTreeMap<String, FontDecoder>,
    state: &mut TextExtractor,
    page_out: &mut ExtractedPage,
    visited_forms: &mut BTreeSet<u32>,
    depth: usize,
) -> OfficeResult<()> {
    let Some(res) = resources else {
        return Ok(());
    };
    let Some(xobj_dict) = resolve_dict_opt(doc, res.get("XObject"))? else {
        return Ok(());
    };
    let Some(target) = xobj_dict.get(xobj_name).cloned() else {
        return Ok(());
    };
    let obj_id = target.as_ref().map(|(n, _)| n);
    let Some(PdfObj::Stream { dict, data }) = doc.resolve(&target)? else {
        return Ok(());
    };
    match dict.get("Subtype").and_then(PdfObj::as_name) {
        Some("Image") => {
            page_out.has_images = true;
        }
        Some("Form") if depth < MAX_FORM_DEPTH => {
            if let Some(id) = obj_id
                && !visited_forms.insert(id)
            {
                return Ok(());
            }
            let decoded = doc.decode_stream_raw(&dict, &data)?;
            if let Some(f) = decoded.unsupported_filter {
                push_unique(&mut page_out.unsupported_filters, f);
            } else {
                let form_res = resolve_dict_opt(doc, dict.get("Resources"))?;
                let merged_fonts = if form_res.is_some() {
                    let mut m = parent_fonts.clone();
                    for (k, v) in load_fonts(doc, form_res.as_ref())? {
                        m.insert(k, v);
                    }
                    m
                } else {
                    parent_fonts.clone()
                };
                let active_res = form_res.as_ref().or(resources);
                run_content_stream(
                    doc,
                    &decoded.bytes,
                    active_res,
                    &merged_fonts,
                    state,
                    page_out,
                    visited_forms,
                    depth + 1,
                )?;
            }
            if let Some(id) = obj_id {
                visited_forms.remove(&id);
            }
        }
        _ => {}
    }
    Ok(())
}

fn show_string(
    font: &FontDecoder,
    raw: &[u8],
    state: &mut TextExtractor,
    page_out: &mut ExtractedPage,
) {
    let decoded = font.decode_bytes(raw);
    if decoded.unmapped_glyphs > 0 {
        page_out.unmapped_glyphs = page_out
            .unmapped_glyphs
            .saturating_add(decoded.unmapped_glyphs);
    }
    if decoded.complex_encoding {
        let reason = font.complex_reason.clone().unwrap_or_else(|| {
            format!(
                "Font '{}' uses an unmapped or complex glyph encoding",
                font.name
            )
        });
        push_unique(&mut page_out.complex_encoding_reasons, reason);
    }
    if !decoded.text.is_empty() {
        state.push_text(&decoded.text);
    }
}

struct TextExtractor {
    blocks: Vec<String>,
    current_block: String,
    current_font: String,
    font_size: f64,
    leading: f64,
    x: f64,
    y: f64,
    has_position: bool,
    last_y: Option<f64>,
    in_text: bool,
}

impl TextExtractor {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            current_block: String::new(),
            current_font: String::new(),
            font_size: 12.0,
            leading: 14.0,
            x: 0.0,
            y: 0.0,
            has_position: false,
            last_y: None,
            in_text: false,
        }
    }

    fn begin_text(&mut self) {
        self.in_text = true;
        self.x = 0.0;
        self.y = 0.0;
        self.has_position = false;
    }

    fn end_text(&mut self) {
        self.in_text = false;
        self.flush_block();
        self.last_y = None;
    }

    fn move_text(&mut self, tx: f64, ty: f64) {
        let new_x = self.x + tx;
        let new_y = self.y + ty;
        self.apply_position_change(new_x, new_y);
    }

    fn set_matrix(&mut self, e: f64, f: f64) {
        self.apply_position_change(e, f);
    }

    fn apply_position_change(&mut self, new_x: f64, new_y: f64) {
        if self.has_position && !self.current_block.is_empty() {
            let dy = (new_y - self.y).abs();
            let line_threshold = (self.font_size * 0.35).max(2.0);
            let para_threshold = (self.font_size * 1.75).max(18.0);
            if dy > para_threshold {
                self.flush_block();
            } else if dy > line_threshold {
                if !self.current_block.ends_with('\n') {
                    self.current_block.push('\n');
                }
            } else if (new_x - self.x).abs() > (self.font_size * 0.2).max(1.5) {
                self.insert_space_if_needed();
            }
        }
        self.x = new_x;
        self.y = new_y;
        self.has_position = true;
        self.last_y = Some(new_y);
    }

    fn insert_space_if_needed(&mut self) {
        if !self.current_block.is_empty()
            && !self.current_block.ends_with(|c: char| c.is_whitespace())
        {
            self.current_block.push(' ');
        }
    }

    fn push_text(&mut self, text: &str) {
        if !self.in_text {
            self.in_text = true;
        }
        self.current_block.push_str(text);
    }

    fn flush_block(&mut self) {
        let trimmed = normalize_block_whitespace(&self.current_block);
        self.current_block.clear();
        if !trimmed.is_empty() {
            self.blocks.push(trimmed);
        }
    }

    fn finish(mut self, out: &mut Vec<String>) {
        self.flush_block();
        out.extend(self.blocks);
    }
}

fn normalize_block_whitespace(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let cleaned = line.trim();
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
    }
    lines.join("\n")
}

fn tokenize_content_stream(data: &[u8]) -> Vec<ContentToken> {
    let mut tokens = Vec::new();
    let mut cur = Cursor::new(data, 0);
    while cur.pos < data.len() {
        cur.skip_ws_and_comments();
        let Some(b) = cur.peek() else {
            break;
        };
        match b {
            b'(' => {
                if let Ok(s) = parse_literal_string(&mut cur) {
                    tokens.push(ContentToken::Operand(PdfObj::Str(s)));
                } else {
                    break;
                }
            }
            b'<' => {
                if cur.peek_at(1) == Some(b'<') {
                    // Inline dictionary (e.g., BDC properties).
                    if let Ok(obj) = crate::office::pdf::parser::parse_object(&mut cur, 0) {
                        tokens.push(ContentToken::Operand(obj));
                    } else {
                        cur.advance(2);
                    }
                } else if let Ok(s) = parse_hex_string(&mut cur) {
                    tokens.push(ContentToken::Operand(PdfObj::Str(s)));
                } else {
                    break;
                }
            }
            b'[' => {
                if let Ok(obj) = crate::office::pdf::parser::parse_object(&mut cur, 0) {
                    tokens.push(ContentToken::Operand(obj));
                } else {
                    cur.advance(1);
                }
            }
            b'/' => {
                if let Ok(name) = parse_name(&mut cur) {
                    tokens.push(ContentToken::Operand(PdfObj::Name(name)));
                } else {
                    cur.advance(1);
                }
            }
            b'+' | b'-' | b'.' | b'0'..=b'9' => {
                if let Ok(num) = parse_number_token(&mut cur) {
                    tokens.push(ContentToken::Operand(num));
                } else {
                    cur.advance(1);
                }
            }
            _ => {
                let start = cur.pos;
                while let Some(c) = cur.peek() {
                    if is_pdf_ws(c) || is_pdf_delimiter(c) {
                        break;
                    }
                    cur.advance(1);
                }
                if cur.pos == start {
                    cur.advance(1);
                    continue;
                }
                let word = String::from_utf8_lossy(&data[start..cur.pos]).into_owned();
                match word.as_str() {
                    "true" => tokens.push(ContentToken::Operand(PdfObj::Bool(true))),
                    "false" => tokens.push(ContentToken::Operand(PdfObj::Bool(false))),
                    "null" => tokens.push(ContentToken::Operand(PdfObj::Null)),
                    "BI" => {
                        tokens.push(ContentToken::Operator(word));
                        skip_inline_image(&mut cur);
                    }
                    _ => tokens.push(ContentToken::Operator(word)),
                }
            }
        }
    }
    tokens
}

/// Skip inline image dictionary and binary data from `BI` through `EI`.
fn skip_inline_image(cur: &mut Cursor<'_>) {
    let mut ascii_filter = false;
    let mut found_id = false;
    while cur.pos < cur.data.len() {
        cur.skip_ws_and_comments();
        let Some(b) = cur.peek() else {
            return;
        };
        match b {
            b'/' => {
                if let Ok(name) = parse_name(cur) {
                    if matches!(
                        name.as_str(),
                        "AHx" | "ASCIIHexDecode" | "A85" | "ASCII85Decode"
                    ) {
                        ascii_filter = true;
                    }
                } else {
                    cur.advance(1);
                }
            }
            b'(' => {
                if parse_literal_string(cur).is_err() {
                    cur.advance(1);
                }
            }
            b'<' => {
                if cur.peek_at(1) == Some(b'<') {
                    if crate::office::pdf::parser::parse_object(cur, 0).is_err() {
                        cur.advance(2);
                    }
                } else if parse_hex_string(cur).is_err() {
                    cur.advance(1);
                }
            }
            b'[' => {
                if let Ok(PdfObj::Array(items)) =
                    crate::office::pdf::parser::parse_object(cur, 0)
                {
                    for item in items {
                        if matches!(
                            item.as_name(),
                            Some("AHx" | "ASCIIHexDecode" | "A85" | "ASCII85Decode")
                        ) {
                            ascii_filter = true;
                        }
                    }
                } else {
                    cur.advance(1);
                }
            }
            _ => {
                let start = cur.pos;
                while let Some(c) = cur.peek() {
                    if is_pdf_ws(c) || is_pdf_delimiter(c) {
                        break;
                    }
                    cur.advance(1);
                }
                if cur.pos == start {
                    cur.advance(1);
                    continue;
                }
                if &cur.data[start..cur.pos] == b"ID" {
                    // ISO 32000-1 §8.9.7: ID is followed by a single whitespace byte
                    // before raw inline image bytes.
                    if cur.peek().is_some_and(is_pdf_ws) {
                        cur.advance(1);
                    }
                    found_id = true;
                    break;
                }
            }
        }
    }
    if !found_id {
        cur.pos = cur.data.len();
        return;
    }

    let mut fallback_end: Option<usize> = None;
    while cur.pos + 2 <= cur.data.len() {
        let prev_ok = cur.pos == 0
            || is_pdf_ws(cur.data[cur.pos - 1])
            || (ascii_filter && cur.data[cur.pos - 1] == b'>');
        let next_ok = cur
            .peek_at(2)
            .is_none_or(|b| is_pdf_ws(b) || is_pdf_delimiter(b));
        if cur.starts_with(b"EI") && prev_ok && next_ok {
            let after = cur.pos + 2;
            if looks_like_post_ei_stream(cur.data, after) {
                cur.pos = after;
                return;
            }
            fallback_end = Some(after);
        }
        cur.advance(1);
    }
    cur.pos = fallback_end.unwrap_or(cur.data.len());
}

fn looks_like_post_ei_stream(data: &[u8], start: usize) -> bool {
    let mut i = start;
    let mut checked = 0usize;
    while i < data.len() && checked < 24 {
        let b = data[i];
        if b == b'%' {
            while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            let end = data.len().min(i + 1024);
            let mut sub = Cursor::new(&data[i..end], 0);
            return parse_literal_string(&mut sub).is_ok();
        }
        if b == b'<' && data.get(i + 1) != Some(&b'<') {
            let end = data.len().min(i + 1024);
            let mut sub = Cursor::new(&data[i..end], 0);
            return parse_hex_string(&mut sub).is_ok();
        }
        if !is_pdf_ws(b) && !(0x21..=0x7E).contains(&b) {
            return false;
        }
        i += 1;
        checked += 1;
    }
    true
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_tokens_strings(stream: &[u8]) -> (bool, Vec<String>) {
        let tokens = tokenize_content_stream(stream);
        let mut saw_bi = false;
        let mut texts = Vec::new();
        let mut last_str: Option<Vec<u8>> = None;
        for tok in tokens {
            match tok {
                ContentToken::Operand(PdfObj::Str(s)) => last_str = Some(s),
                ContentToken::Operator(op) if op == "BI" => saw_bi = true,
                ContentToken::Operator(op) if op == "Tj" => {
                    if let Some(s) = last_str.take() {
                        texts.push(String::from_utf8_lossy(&s).into_owned());
                    }
                }
                ContentToken::Operator(_) => last_str = None,
                _ => {}
            }
        }
        (saw_bi, texts)
    }

    #[test]
    fn inline_image_with_stray_delimiters_and_false_ei_preserves_following_text() {
        let mut stream = Vec::new();
        stream.extend_from_slice(b"BT /F1 12 Tf (Before image) Tj ET\n");
        stream.extend_from_slice(b"q BI /W 2 /H 2 /BPC 8 /CS /RGB ID ");
        // Raw binary payload containing unclosed '(', '<', NUL, high bytes, and false " EI ".
        stream.extend_from_slice(b"\x28\x3c\x00\xff EI \x01\xfe\x80(broken EI<ZZZ\nEI\nQ\n");
        stream.extend_from_slice(b"BT /F1 12 Tf (After image) Tj ET\n");

        let (saw_bi, texts) = extract_tokens_strings(&stream);
        assert!(saw_bi);
        assert_eq!(texts, vec!["Before image", "After image"]);
    }

    #[test]
    fn inline_image_dict_names_ending_in_id_and_ascii_hex_ei_parse_cleanly() {
        // Dictionary contains `/CID` and `(ID )` before actual `ID`, and `/AHx` ends with `>EI`.
        let stream = b"BT (Start) Tj ET\nBI /W 1 /H 1 /BPC 8 /CS /CID /Title (ID ) /F /AHx ID FF>EI\nBT (End) Tj ET";
        let (saw_bi, texts) = extract_tokens_strings(stream);
        assert!(saw_bi);
        assert_eq!(texts, vec!["Start", "End"]);
    }

    #[test]
    fn truncated_inline_image_terminates_cleanly() {
        let stream = b"BT (Only before) Tj ET\nBI /W 1 /H 1 ID \x28\x3c\xff";
        let (saw_bi, texts) = extract_tokens_strings(stream);
        assert!(saw_bi);
        assert_eq!(texts, vec!["Only before"]);
    }
}
