//! Pure-Rust span-preserving XML 1.0 parser and exact byte-slice patcher for OOXML parts.
//!
//! - Rejects `<!DOCTYPE ...>` declarations (no external entities or DTD expansion,
//!   per ECMA-376 Part 2 §9.1.4).
//! - Records exact UTF-8 byte spans for every element so PPTX text edits modify
//!   only targeted text-body slices while keeping untouched XML byte-identical.

use crate::office::capability::FormatKind;
use crate::office::error::{OfficeError, OfficeResult};

const MAX_XML_DEPTH: usize = 256;

/// Parsed XML attribute with decoded value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct XmlAttr {
    pub raw_name: String,
    pub local_name: String,
    pub value: String,
}

/// Child node inside an [`XmlElement`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum XmlNode {
    Element(XmlElement),
    Text { text: String, span: (usize, usize) },
}

/// Parsed XML element retaining exact source byte offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct XmlElement {
    pub raw_name: String,
    pub local_name: String,
    pub attrs: Vec<XmlAttr>,
    /// Full `[start, end)` byte range of the element in the source XML string.
    pub span: (usize, usize),
    /// Byte index immediately after `>` of the opening tag (`span.1` if self-closing).
    pub open_tag_end: usize,
    /// Byte index of `</...>` for non-self-closing elements, or `None` if self-closing.
    pub close_tag_start: Option<usize>,
    pub children: Vec<XmlNode>,
}

impl XmlElement {
    /// Look up the first attribute matching `local_name`.
    pub fn attr(&self, local_name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.local_name == local_name)
            .map(|a| a.value.as_str())
    }

    /// Look up the first attribute matching exact `raw_name` (e.g. `"r:id"`).
    pub fn attr_raw(&self, raw_name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.raw_name == raw_name)
            .map(|a| a.value.as_str())
    }

    /// Iterate direct child elements.
    pub fn child_elements(&self) -> impl Iterator<Item = &XmlElement> {
        self.children.iter().filter_map(|n| match n {
            XmlNode::Element(el) => Some(el),
            XmlNode::Text { .. } => None,
        })
    }

    /// Find the first direct child element with the given `local_name`.
    pub fn find_child(&self, local_name: &str) -> Option<&XmlElement> {
        self.child_elements().find(|e| e.local_name == local_name)
    }

    /// Iterate direct child elements with the given `local_name`.
    pub fn children_named<'a>(
        &'a self,
        local_name: &'a str,
    ) -> impl Iterator<Item = &'a XmlElement> {
        self.child_elements()
            .filter(move |e| e.local_name == local_name)
    }

    /// Concatenate all direct text children (already XML-unescaped).
    pub fn direct_text(&self) -> String {
        let mut out = String::new();
        for node in &self.children {
            if let XmlNode::Text { text, .. } = node {
                out.push_str(text);
            }
        }
        out
    }

    /// Inner content byte span `(open_tag_end, close_tag_start)` if not self-closing.
    pub fn inner_span(&self) -> Option<(usize, usize)> {
        self.close_tag_start.map(|end| (self.open_tag_end, end))
    }

    /// Depth-first check for any descendant element matching `local_name`.
    pub fn has_descendant(&self, local_name: &str) -> bool {
        for child in self.child_elements() {
            if child.local_name == local_name || child.has_descendant(local_name) {
                return true;
            }
        }
        false
    }
}

/// Exact byte-range replacement applied to an XML source string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BytePatch {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

/// Apply non-overlapping [`BytePatch`]es to `original`, preserving all bytes outside
/// patched spans verbatim.
pub(crate) fn apply_byte_patches(
    original: &str,
    patches: &mut [BytePatch],
) -> OfficeResult<String> {
    patches.sort_by_key(|p| (p.start, p.end));
    let mut prev_end = 0usize;
    for patch in patches.iter() {
        if patch.start > patch.end
            || patch.end > original.len()
            || !original.is_char_boundary(patch.start)
            || !original.is_char_boundary(patch.end)
        {
            return Err(OfficeError::malformed(
                FormatKind::Pptx,
                "Invalid XML byte patch bounds",
            ));
        }
        if patch.start < prev_end {
            return Err(OfficeError::invalid_operation(
                "Overlapping XML byte patches cannot be applied simultaneously",
            )
            .with_format(FormatKind::Pptx));
        }
        prev_end = patch.end;
    }

    let mut out = String::with_capacity(original.len());
    let mut cursor = 0usize;
    for patch in patches.iter() {
        out.push_str(&original[cursor..patch.start]);
        out.push_str(&patch.replacement);
        cursor = patch.end;
    }
    out.push_str(&original[cursor..]);
    Ok(out)
}

/// Verify that every byte outside `orig_spans` in `original` matches every byte
/// outside `upd_spans` in `updated` byte-for-byte.
pub(crate) fn verify_untouched_slices(
    original: &str,
    updated: &str,
    orig_spans: &[(usize, usize)],
    upd_spans: &[(usize, usize)],
) -> bool {
    if orig_spans.len() != upd_spans.len() {
        return false;
    }
    let mut orig_cursor = 0usize;
    let mut upd_cursor = 0usize;
    for (&(os, oe), &(us, ue)) in orig_spans.iter().zip(upd_spans.iter()) {
        if os < orig_cursor || oe < os || oe > original.len() {
            return false;
        }
        if us < upd_cursor || ue < us || ue > updated.len() {
            return false;
        }
        if original[orig_cursor..os] != updated[upd_cursor..us] {
            return false;
        }
        orig_cursor = oe;
        upd_cursor = ue;
    }
    original[orig_cursor..] == updated[upd_cursor..]
}

/// Escape plain text for safe inclusion inside an XML element body.
///
/// Rejects illegal XML 1.0 control characters so patched parts always stay well-formed.
pub(crate) fn escape_xml_text(text: &str) -> OfficeResult<String> {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            c if is_valid_xml_char(c) => out.push(c),
            bad => {
                return Err(OfficeError::invalid_operation(format!(
                    "Text contains illegal XML 1.0 control character U+{:04X}",
                    u32::from(bad)
                ))
                .with_format(FormatKind::Pptx));
            }
        }
    }
    Ok(out)
}

/// Parse a well-formed XML 1.0 document and return its root [`XmlElement`].
pub(crate) fn parse_xml(input: &str, part_name: &str) -> OfficeResult<XmlElement> {
    let mut parser = XmlParser::new(input, part_name);
    parser.skip_prolog_misc()?;
    let root = parser.parse_element(0)?;
    parser.skip_prolog_misc()?;
    if !parser.is_eof() {
        return Err(parser.err("unexpected trailing content after XML root element"));
    }
    Ok(root)
}

struct XmlParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    part_name: &'a str,
}

impl<'a> XmlParser<'a> {
    fn new(src: &'a str, part_name: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            part_name,
        }
    }

    fn err(&self, msg: impl Into<String>) -> OfficeError {
        OfficeError::malformed(
            FormatKind::Pptx,
            format!(
                "Malformed XML in '{}' at byte {}: {}",
                self.part_name,
                self.pos,
                msg.into()
            ),
        )
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn starts_with(&self, s: &str) -> bool {
        self.rest().starts_with(s)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_prolog_misc(&mut self) -> OfficeResult<()> {
        loop {
            self.skip_ws();
            if self.starts_with("<?") {
                self.skip_pi()?;
            } else if self.starts_with("<!--") {
                self.skip_comment()?;
            } else if self.starts_with("<!DOCTYPE") || self.starts_with("<!doctype") {
                return Err(self.err("DOCTYPE declarations are forbidden in OOXML parts"));
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_pi(&mut self) -> OfficeResult<()> {
        self.pos += 2;
        if let Some(rel) = self.rest().find("?>") {
            self.pos += rel + 2;
            Ok(())
        } else {
            Err(self.err("unterminated processing instruction"))
        }
    }

    fn skip_comment(&mut self) -> OfficeResult<()> {
        self.pos += 4;
        if let Some(rel) = self.rest().find("-->") {
            self.pos += rel + 3;
            Ok(())
        } else {
            Err(self.err("unterminated XML comment"))
        }
    }

    fn parse_name(&mut self) -> OfficeResult<&'a str> {
        let start = self.pos;
        let mut iter = self.rest().char_indices();
        let Some((_, first)) = iter.next() else {
            return Err(self.err("expected XML name"));
        };
        if !is_name_start_char(first) {
            return Err(self.err(format!("invalid XML name start '{first}'")));
        }
        let mut end_rel = first.len_utf8();
        for (idx, ch) in iter {
            if is_name_char(ch) {
                end_rel = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        self.pos = start + end_rel;
        Ok(&self.src[start..self.pos])
    }

    fn parse_element(&mut self, depth: usize) -> OfficeResult<XmlElement> {
        if depth > MAX_XML_DEPTH {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Pptx),
                format!(
                    "XML nesting in '{}' exceeds depth limit {MAX_XML_DEPTH}",
                    self.part_name
                ),
            ));
        }
        let start = self.pos;
        if !self.starts_with("<") {
            return Err(self.err("expected '<' to start element"));
        }
        self.pos += 1;
        let raw_name = self.parse_name()?.to_owned();
        let local_name = split_local_name(&raw_name).to_owned();

        let mut attrs = Vec::new();
        loop {
            let before_ws = self.pos;
            self.skip_ws();
            if self.starts_with("/>") {
                self.pos += 2;
                let end = self.pos;
                return Ok(XmlElement {
                    raw_name,
                    local_name,
                    attrs,
                    span: (start, end),
                    open_tag_end: end,
                    close_tag_start: None,
                    children: Vec::new(),
                });
            }
            if self.starts_with(">") {
                self.pos += 1;
                break;
            }
            if self.pos == before_ws {
                return Err(self.err("expected whitespace or '>' in element opening tag"));
            }
            let attr_raw = self.parse_name()?.to_owned();
            let attr_local = split_local_name(&attr_raw).to_owned();
            self.skip_ws();
            if !self.starts_with("=") {
                return Err(self.err(format!("expected '=' after attribute '{attr_raw}'")));
            }
            self.pos += 1;
            self.skip_ws();
            let quote = match self.bytes.get(self.pos) {
                Some(&b'"') => '"',
                Some(&b'\'') => '\'',
                _ => return Err(self.err(format!("expected quoted value for '{attr_raw}'"))),
            };
            self.pos += 1;
            let val_start = self.pos;
            let Some(rel_end) = self.rest().find(quote) else {
                return Err(self.err(format!("unterminated attribute value for '{attr_raw}'")));
            };
            let raw_val = &self.src[val_start..val_start + rel_end];
            self.pos = val_start + rel_end + 1;
            let value = unescape_xml(raw_val).map_err(|m| self.err(m))?;
            attrs.push(XmlAttr {
                raw_name: attr_raw,
                local_name: attr_local,
                value,
            });
        }

        let open_tag_end = self.pos;
        let mut children = Vec::new();

        loop {
            if self.is_eof() {
                return Err(self.err(format!("unclosed XML element <{raw_name}>")));
            }
            if self.starts_with("</") {
                let close_tag_start = self.pos;
                self.pos += 2;
                let close_name = self.parse_name()?;
                if close_name != raw_name {
                    return Err(self.err(format!(
                        "mismatched closing tag </{close_name}> for <{raw_name}>"
                    )));
                }
                self.skip_ws();
                if !self.starts_with(">") {
                    return Err(self.err(format!("expected '>' after </{close_name}")));
                }
                self.pos += 1;
                return Ok(XmlElement {
                    raw_name,
                    local_name,
                    attrs,
                    span: (start, self.pos),
                    open_tag_end,
                    close_tag_start: Some(close_tag_start),
                    children,
                });
            } else if self.starts_with("<!--") {
                self.skip_comment()?;
            } else if self.starts_with("<?") {
                self.skip_pi()?;
            } else if self.starts_with("<![CDATA[") {
                let cdata_start = self.pos;
                self.pos += 9;
                let Some(rel_end) = self.rest().find("]]>") else {
                    return Err(self.err("unterminated CDATA section"));
                };
                let text = self.src[self.pos..self.pos + rel_end].to_owned();
                self.pos += rel_end + 3;
                children.push(XmlNode::Text {
                    text,
                    span: (cdata_start, self.pos),
                });
            } else if self.starts_with("<!") {
                return Err(self.err("unexpected XML declaration inside document body"));
            } else if self.starts_with("<") {
                let child = self.parse_element(depth + 1)?;
                children.push(XmlNode::Element(child));
            } else {
                let text_start = self.pos;
                let rel_next = self.rest().find('<').unwrap_or(self.rest().len());
                let raw_text = &self.src[text_start..text_start + rel_next];
                self.pos = text_start + rel_next;
                let text = unescape_xml(raw_text).map_err(|m| self.err(m))?;
                children.push(XmlNode::Text {
                    text,
                    span: (text_start, self.pos),
                });
            }
        }
    }
}

fn split_local_name(raw: &str) -> &str {
    raw.rsplit_once(':').map_or(raw, |(_, local)| local)
}

fn is_valid_xml_char(c: char) -> bool {
    matches!(
        u32::from(c),
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

fn is_name_start_char(c: char) -> bool {
    c.is_ascii_alphabetic()
        || c == '_'
        || c == ':'
        || (!c.is_ascii() && (c.is_alphabetic() || c == '_'))
}

fn is_name_char(c: char) -> bool {
    is_name_start_char(c) || c.is_ascii_digit() || matches!(c, '-' | '.' | '\u{00B7}')
}

/// Unescape XML 1.0 predefined entities and decimal/hex character references.
pub(crate) fn unescape_xml(input: &str) -> Result<String, String> {
    if !input.contains('&') {
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            return Err("unterminated XML entity reference".to_owned());
        };
        let entity = &rest[..semi];
        rest = &rest[semi + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                let code = u32::from_str_radix(&entity[2..], 16)
                    .map_err(|_| format!("invalid hex XML entity '&{entity};'"))?;
                let ch = char::from_u32(code)
                    .filter(|&c| is_valid_xml_char(c))
                    .ok_or_else(|| format!("illegal XML char reference '&{entity};'"))?;
                out.push(ch);
            }
            _ if entity.starts_with('#') => {
                let code = entity[1..]
                    .parse::<u32>()
                    .map_err(|_| format!("invalid decimal XML entity '&{entity};'"))?;
                let ch = char::from_u32(code)
                    .filter(|&c| is_valid_xml_char(c))
                    .ok_or_else(|| format!("illegal XML char reference '&{entity};'"))?;
                out.push(ch);
            }
            _ => return Err(format!("unsupported XML entity '&{entity};'")),
        }
    }
    out.push_str(rest);
    Ok(out)
}
