//! Bounded pure-Rust XML parser, entity codec, and exact byte-span locator
//! tailored for OOXML spreadsheet parts.
//!
//! Rejects `<!DOCTYPE` and `<!ENTITY` declarations to keep untrusted OOXML
//! content completely inert, and exposes exact byte offsets so worksheet edits
//! surgically replace only targeted cells while keeping all surrounding XML
//! byte-for-byte identical.

use crate::office::capability::FormatKind;
use crate::office::error::{OfficeError, OfficeResult};

const MAX_XML_DEPTH: usize = 64;

/// Parsed XML attribute (raw key, local name without namespace prefix, decoded value).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct XmlAttr {
    pub(super) raw_name: String,
    pub(super) local_name: String,
    pub(super) value: String,
}

/// Exact byte-span element in a UTF-8 XML document.
#[derive(Clone, Debug)]
pub(super) struct XmlNode {
    pub(super) raw_name: String,
    pub(super) local_name: String,
    pub(super) attrs: Vec<XmlAttr>,
    pub(super) children: Vec<XmlNode>,
    /// Unescaped text directly inside this element (excluding child element text).
    pub(super) text: String,
    /// Full byte span `<tag ...>...</tag>` or `<tag .../>` in the source XML string.
    pub(super) span: (usize, usize),
    /// Inner byte span between `>` and `</tag>`, or `None` for self-closing elements.
    pub(super) inner_span: Option<(usize, usize)>,
}

impl XmlNode {
    /// Look up the first attribute matching `local_name` (or exact `raw_name`).
    pub(super) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.raw_name == name || a.local_name == name)
            .map(|a| a.value.as_str())
    }

    /// Look up the first direct child matching `local_name`.
    pub(super) fn child(&self, local_name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.local_name == local_name)
    }

    /// Iterate over all direct children matching `local_name`.
    pub(super) fn children_named<'a>(
        &'a self,
        local_name: &'a str,
    ) -> impl Iterator<Item = &'a XmlNode> {
        self.children
            .iter()
            .filter(move |c| c.local_name == local_name)
    }

    /// Collect all descendant text in document order (skipping `<rPh>` phonetic runs if requested).
    pub(super) fn collect_text(&self, skip_phonetic: bool) -> String {
        let mut out = String::new();
        self.push_text(&mut out, skip_phonetic);
        out
    }

    fn push_text(&self, out: &mut String, skip_phonetic: bool) {
        if skip_phonetic && self.local_name == "rPh" {
            return;
        }
        out.push_str(&self.text);
        for child in &self.children {
            child.push_text(out, skip_phonetic);
        }
    }

    /// Find the first descendant (depth-first, including `self`) matching `local_name`.
    pub(super) fn find_descendant(&self, local_name: &str) -> Option<&XmlNode> {
        if self.local_name == local_name {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find_descendant(local_name) {
                return Some(found);
            }
        }
        None
    }

    /// True if `self` or any descendant has local name `local_name`.
    pub(super) fn has_descendant(&self, local_name: &str) -> bool {
        self.find_descendant(local_name).is_some()
    }
}

/// Parse an OOXML UTF-8 XML document into a root [`XmlNode`] with exact byte spans.
pub(super) fn parse_xml(xml: &str, part_name: &str) -> OfficeResult<XmlNode> {
    let mut parser = Parser {
        src: xml,
        bytes: xml.as_bytes(),
        pos: 0,
        part_name,
    };
    if xml.starts_with('\u{FEFF}') {
        parser.pos = 3;
    }
    parser.skip_prolog_and_ws()?;
    let root = parser.parse_element(0)?;
    parser.skip_prolog_and_ws()?;
    if parser.pos < parser.bytes.len() {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Trailing content after XML root element in '{part_name}'"),
        ));
    }
    Ok(root)
}

/// Strip XML local name (the segment after `:` if present).
pub(super) fn local_name(raw: &str) -> &str {
    raw.rsplit_once(':').map_or(raw, |(_, local)| local)
}

/// Escape text content for XML (`&`, `<`, `>`).
pub(super) fn escape_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape an XML attribute value enclosed in double quotes.
pub(super) fn escape_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#xD;"),
            '\n' => out.push_str("&#xA;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Unescape standard XML entities and numeric character references.
pub(super) fn unescape_xml(input: &str, part_name: &str) -> OfficeResult<String> {
    if !input.contains('&') {
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let semi = rest.find(';').ok_or_else(|| {
            OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Unterminated XML entity in '{part_name}'"),
            )
        })?;
        let entity = &rest[..semi];
        rest = &rest[semi + 1..];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let code = u32::from_str_radix(&num[2..], 16).map_err(|_| {
                    OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!(
                            "Invalid hex XML character reference '&{entity};' in '{part_name}'"
                        ),
                    )
                })?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!(
                            "Out-of-range XML character reference '&{entity};' in '{part_name}'"
                        ),
                    )
                })?;
                out.push(ch);
            }
            num if num.starts_with('#') => {
                let code = num[1..].parse::<u32>().map_err(|_| {
                    OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!(
                            "Invalid decimal XML character reference '&{entity};' in '{part_name}'"
                        ),
                    )
                })?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!(
                            "Out-of-range XML character reference '&{entity};' in '{part_name}'"
                        ),
                    )
                })?;
                out.push(ch);
            }
            other => {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Unsupported XML entity '&{other};' in '{part_name}'"),
                ));
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    part_name: &'a str,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn err(&self, msg: impl Into<String>) -> OfficeError {
        OfficeError::malformed(
            FormatKind::Xlsx,
            format!("{} in '{}'", msg.into(), self.part_name),
        )
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn skip_prolog_and_ws(&mut self) -> OfficeResult<()> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<?") {
                let end = self
                    .rest()
                    .find("?>")
                    .ok_or_else(|| self.err("Unterminated XML processing instruction"))?;
                self.pos += end + 2;
            } else if self.rest().starts_with("<!--") {
                let end = self
                    .rest()
                    .find("-->")
                    .ok_or_else(|| self.err("Unterminated XML comment"))?;
                self.pos += end + 3;
            } else if self.rest().starts_with("<!DOCTYPE") || self.rest().starts_with("<!ENTITY") {
                return Err(self.err("DOCTYPE and ENTITY declarations are rejected for safety"));
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_name(&mut self) -> OfficeResult<&'a str> {
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':') || b >= 0x80 {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(self.err("Expected XML identifier"));
        }
        Ok(&self.src[start..self.pos])
    }

    fn parse_element(&mut self, depth: usize) -> OfficeResult<XmlNode> {
        if depth >= MAX_XML_DEPTH {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Xlsx),
                format!(
                    "XML nesting depth exceeds {MAX_XML_DEPTH} in '{}'",
                    self.part_name
                ),
            ));
        }
        let start = self.pos;
        if !self.rest().starts_with('<') {
            return Err(self.err("Expected '<' at start of XML element"));
        }
        self.pos += 1;
        let raw_name = self.parse_name()?.to_owned();
        let loc_name = local_name(&raw_name).to_owned();

        let mut attrs = Vec::new();
        loop {
            self.skip_ws();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(XmlNode {
                    raw_name,
                    local_name: loc_name,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                    span: (start, self.pos),
                    inner_span: None,
                });
            }
            if self.rest().starts_with('>') {
                self.pos += 1;
                break;
            }
            if self.pos >= self.bytes.len() {
                return Err(self.err("Unterminated XML start tag"));
            }
            let attr_raw = self.parse_name()?.to_owned();
            let attr_local = local_name(&attr_raw).to_owned();
            self.skip_ws();
            if !self.rest().starts_with('=') {
                return Err(self.err(format!("Expected '=' after attribute '{attr_raw}'")));
            }
            self.pos += 1;
            self.skip_ws();
            let quote = match self.bytes.get(self.pos) {
                Some(b'"') => '"',
                Some(b'\'') => '\'',
                _ => {
                    return Err(
                        self.err(format!("Expected quoted value for attribute '{attr_raw}'"))
                    );
                }
            };
            self.pos += 1;
            let val_start = self.pos;
            let rel_end = self.rest().find(quote).ok_or_else(|| {
                self.err(format!("Unterminated attribute value for '{attr_raw}'"))
            })?;
            let raw_val = &self.src[val_start..val_start + rel_end];
            self.pos = val_start + rel_end + 1;
            let value = unescape_xml(raw_val, self.part_name)?;
            attrs.push(XmlAttr {
                raw_name: attr_raw,
                local_name: attr_local,
                value,
            });
        }

        let inner_start = self.pos;
        let mut children = Vec::new();
        let mut text = String::new();

        loop {
            if self.pos >= self.bytes.len() {
                return Err(self.err(format!("Unclosed XML element '<{raw_name}>'")));
            }
            if self.rest().starts_with("</") {
                let inner_end = self.pos;
                self.pos += 2;
                let close_name = self.parse_name()?;
                self.skip_ws();
                if !self.rest().starts_with('>') {
                    return Err(self.err(format!("Malformed closing tag '</{close_name}'")));
                }
                self.pos += 1;
                if close_name != raw_name {
                    return Err(self.err(format!(
                        "Mismatched closing tag '</{close_name}>' for '<{raw_name}>'"
                    )));
                }
                return Ok(XmlNode {
                    raw_name,
                    local_name: loc_name,
                    attrs,
                    children,
                    text,
                    span: (start, self.pos),
                    inner_span: Some((inner_start, inner_end)),
                });
            } else if self.rest().starts_with("<!--") {
                let end = self
                    .rest()
                    .find("-->")
                    .ok_or_else(|| self.err("Unterminated XML comment"))?;
                self.pos += end + 3;
            } else if self.rest().starts_with("<![CDATA[") {
                self.pos += 9;
                let end = self
                    .rest()
                    .find("]]>")
                    .ok_or_else(|| self.err("Unterminated CDATA section"))?;
                text.push_str(&self.src[self.pos..self.pos + end]);
                self.pos += end + 3;
            } else if self.rest().starts_with("<?") {
                let end = self
                    .rest()
                    .find("?>")
                    .ok_or_else(|| self.err("Unterminated XML processing instruction"))?;
                self.pos += end + 2;
            } else if self.rest().starts_with("<!DOCTYPE") || self.rest().starts_with("<!ENTITY") {
                return Err(self.err("DOCTYPE and ENTITY declarations are rejected for safety"));
            } else if self.rest().starts_with('<') {
                children.push(self.parse_element(depth + 1)?);
            } else {
                let next_lt = self.rest().find('<').unwrap_or(self.bytes.len() - self.pos);
                let raw_chunk = &self.src[self.pos..self.pos + next_lt];
                self.pos += next_lt;
                text.push_str(&unescape_xml(raw_chunk, self.part_name)?);
            }
        }
    }
}
