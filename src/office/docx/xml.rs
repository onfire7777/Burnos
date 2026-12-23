//! Pure-Rust span-preserving XML parser and escaping helpers for OOXML parts.
//!
//! Tracks exact byte spans `(start, end)` and `inner_span` for every XML element
//! so surgical edits touch only targeted elements while preserving every untouched
//! XML slice byte-for-byte. Rejects DTD/ENTITY declarations and deep nesting.

use crate::office::capability::FormatKind;
use crate::office::error::{OfficeError, OfficeResult};

const MAX_XML_DEPTH: usize = 256;
const MAX_XML_ELEMENTS: usize = 200_000;

/// A node inside a parsed XML element tree.
#[derive(Clone, Debug)]
pub(super) enum XmlNode {
    Element(XmlElement),
    Text(String),
}

/// An XML element with exact source byte spans and decoded attributes/children.
#[derive(Clone, Debug)]
pub(super) struct XmlElement {
    pub name: String,
    pub local_name: String,
    pub attrs: Vec<(String, String)>,
    /// Exact byte span `[start, end)` covering `<tag ...>...</tag>` or `<tag .../>`.
    pub span: (usize, usize),
    /// Exact byte span `[open_end, close_start)` of the element's inner content (`None` if self-closing).
    pub inner_span: Option<(usize, usize)>,
    pub children: Vec<XmlNode>,
}

impl XmlElement {
    /// Look up an attribute by exact qualified name or local name.
    pub(super) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name || split_local_name(k) == name)
            .map(|(_, v)| v.as_str())
    }

    /// Return the first direct child element with matching local name.
    pub(super) fn child_local(&self, local: &str) -> Option<&XmlElement> {
        self.children.iter().find_map(|n| match n {
            XmlNode::Element(el) if el.local_name == local => Some(el),
            _ => None,
        })
    }

    /// Iterate direct child elements with matching local name.
    pub(super) fn children_local<'a>(
        &'a self,
        local: &'a str,
    ) -> impl Iterator<Item = &'a XmlElement> {
        self.children.iter().filter_map(move |n| match n {
            XmlNode::Element(el) if el.local_name == local => Some(el),
            _ => None,
        })
    }

    /// Iterate all direct child elements.
    pub(super) fn child_elements(&self) -> impl Iterator<Item = &XmlElement> {
        self.children.iter().filter_map(|n| match n {
            XmlNode::Element(el) => Some(el),
            _ => None,
        })
    }

    /// True if this element or any descendant has local name in `names`.
    pub(super) fn has_descendant_local(&self, names: &[&str]) -> bool {
        for child in self.child_elements() {
            if names.contains(&child.local_name.as_str()) || child.has_descendant_local(names) {
                return true;
            }
        }
        false
    }

    /// Collect concatenated text content of all descendant text nodes.
    pub(super) fn text_content(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        out
    }

    fn collect_text(&self, out: &mut String) {
        for child in &self.children {
            match child {
                XmlNode::Text(t) => out.push_str(t),
                XmlNode::Element(el) => el.collect_text(out),
            }
        }
    }
}

/// Parse an XML document string into its root [`XmlElement`].
pub(super) fn parse_xml(input: &str) -> OfficeResult<XmlElement> {
    let mut parser = XmlParser {
        src: input,
        bytes: input.as_bytes(),
        pos: if input.starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        },
        element_count: 0,
    };
    parser.parse_document()
}

/// Escape text content for safe embedding inside XML character data (`<w:t>...</w:t>`).
pub(super) fn escape_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape an XML attribute value for safe embedding inside double-quoted attributes (`w:val="..."`).
pub(super) fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\r' => out.push_str("&#xD;"),
            '\n' => out.push_str("&#xA;"),
            '\t' => out.push_str("&#x9;"),
            _ => out.push(ch),
        }
    }
    out
}

fn split_local_name(qname: &str) -> &str {
    qname.rsplit_once(':').map_or(qname, |(_, local)| local)
}

struct XmlParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    element_count: usize,
}

impl<'a> XmlParser<'a> {
    fn parse_document(&mut self) -> OfficeResult<XmlElement> {
        self.skip_misc()?;
        if self.pos >= self.bytes.len() {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "Empty XML document",
            ));
        }
        let root = self.parse_element(0)?;
        self.skip_misc()?;
        if self.pos < self.bytes.len() {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "Unexpected trailing content after XML root element",
            ));
        }
        Ok(root)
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

    fn skip_misc(&mut self) -> OfficeResult<()> {
        loop {
            self.skip_ws();
            if self.starts_with("<!--") {
                self.skip_comment()?;
            } else if self.starts_with("<?") {
                self.skip_pi()?;
            } else if self.starts_with("<!DOCTYPE") || self.starts_with("<!ENTITY") {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "XML DOCTYPE/ENTITY declarations are rejected for security",
                ));
            } else {
                break;
            }
        }
        Ok(())
    }

    fn starts_with(&self, needle: &str) -> bool {
        self.src[self.pos..].starts_with(needle)
    }

    fn skip_comment(&mut self) -> OfficeResult<()> {
        let rest = &self.src[self.pos + 4..];
        let end = rest
            .find("-->")
            .ok_or_else(|| OfficeError::malformed(FormatKind::Docx, "Unterminated XML comment"))?;
        self.pos += 4 + end + 3;
        Ok(())
    }

    fn skip_pi(&mut self) -> OfficeResult<()> {
        let rest = &self.src[self.pos + 2..];
        let end = rest.find("?>").ok_or_else(|| {
            OfficeError::malformed(FormatKind::Docx, "Unterminated XML processing instruction")
        })?;
        self.pos += 2 + end + 2;
        Ok(())
    }

    fn parse_element(&mut self, depth: usize) -> OfficeResult<XmlElement> {
        if depth > MAX_XML_DEPTH {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Docx),
                "XML nesting depth exceeds safety bound",
            ));
        }
        self.element_count += 1;
        if self.element_count > MAX_XML_ELEMENTS {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Docx),
                "XML element count exceeds safety bound",
            ));
        }

        let elem_start = self.pos;
        if self.bytes.get(self.pos) != Some(&b'<') {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "Expected '<' at start of XML element",
            ));
        }
        self.pos += 1;

        let name = self.parse_name()?.to_owned();
        let local_name = split_local_name(&name).to_owned();
        let mut attrs = Vec::new();

        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.pos += 2;
                return Ok(XmlElement {
                    name,
                    local_name,
                    attrs,
                    span: (elem_start, self.pos),
                    inner_span: None,
                    children: Vec::new(),
                });
            }
            if self.bytes.get(self.pos) == Some(&b'>') {
                self.pos += 1;
                break;
            }
            if self.pos >= self.bytes.len() {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Unterminated start tag <{name}>"),
                ));
            }
            let attr_name = self.parse_name()?.to_owned();
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'=') {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Expected '=' after XML attribute '{attr_name}'"),
                ));
            }
            self.pos += 1;
            self.skip_ws();
            let attr_val = self.parse_attr_value()?;
            attrs.push((attr_name, attr_val));
        }

        let inner_start = self.pos;
        let mut children = Vec::new();

        loop {
            if self.pos >= self.bytes.len() {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Unclosed XML element <{name}>"),
                ));
            }
            if self.starts_with("</") {
                let inner_end = self.pos;
                self.pos += 2;
                let close_name = self.parse_name()?;
                if close_name != name {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        format!("Mismatched XML closing tag </{close_name}> for <{name}>"),
                    ));
                }
                self.skip_ws();
                if self.bytes.get(self.pos) != Some(&b'>') {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        format!("Expected '>' closing </{name}>"),
                    ));
                }
                self.pos += 1;
                return Ok(XmlElement {
                    name,
                    local_name,
                    attrs,
                    span: (elem_start, self.pos),
                    inner_span: Some((inner_start, inner_end)),
                    children,
                });
            } else if self.starts_with("<!--") {
                self.skip_comment()?;
            } else if self.starts_with("<?") {
                self.skip_pi()?;
            } else if self.starts_with("<![CDATA[") {
                let text = self.parse_cdata()?;
                if !text.is_empty() {
                    children.push(XmlNode::Text(text));
                }
            } else if self.starts_with("<!DOCTYPE") || self.starts_with("<!ENTITY") {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "XML DOCTYPE/ENTITY declarations are rejected for security",
                ));
            } else if self.bytes[self.pos] == b'<' {
                let child = self.parse_element(depth + 1)?;
                children.push(XmlNode::Element(child));
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'<' {
                    self.pos += 1;
                }
                let decoded = decode_entities(&self.src[start..self.pos])?;
                children.push(XmlNode::Text(decoded));
            }
        }
    }

    fn parse_name(&mut self) -> OfficeResult<&'a str> {
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.') || b >= 0x80 {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "Expected XML identifier name",
            ));
        }
        Ok(&self.src[start..self.pos])
    }

    fn parse_attr_value(&mut self) -> OfficeResult<String> {
        let quote = *self.bytes.get(self.pos).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Docx, "Unexpected EOF reading XML attribute")
        })?;
        if quote != b'"' && quote != b'\'' {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "Expected quoted XML attribute value",
            ));
        }
        self.pos += 1;
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == quote {
                let raw = &self.src[start..self.pos];
                self.pos += 1;
                return decode_entities(raw);
            }
            self.pos += 1;
        }
        Err(OfficeError::malformed(
            FormatKind::Docx,
            "Unterminated XML attribute value",
        ))
    }

    fn parse_cdata(&mut self) -> OfficeResult<String> {
        let rest = &self.src[self.pos + 9..];
        let end = rest.find("]]>").ok_or_else(|| {
            OfficeError::malformed(FormatKind::Docx, "Unterminated XML CDATA section")
        })?;
        let text = rest[..end].to_owned();
        self.pos += 9 + end + 3;
        Ok(text)
    }
}

fn decode_entities(raw: &str) -> OfficeResult<String> {
    if !raw.contains('&') {
        return Ok(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';').ok_or_else(|| {
            OfficeError::malformed(FormatKind::Docx, "Unterminated XML entity reference")
        })?;
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with('#') => {
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16)
                } else {
                    entity[1..].parse::<u32>()
                }
                .map_err(|_| {
                    OfficeError::malformed(
                        FormatKind::Docx,
                        format!("Invalid numeric XML character reference '&{entity};'"),
                    )
                })?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    OfficeError::malformed(
                        FormatKind::Docx,
                        format!("Invalid Unicode scalar value in XML entity '&{entity};'"),
                    )
                })?;
                out.push(ch);
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Unknown XML entity reference '&{entity};'"),
                ));
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_xml_attr_roundtrips_quotes_and_special_chars() {
        let raw = "Style \"Quoted\" & <Tag> 'Single'\t\n\r";
        let escaped = escape_xml_attr(raw);
        assert_eq!(
            escaped,
            "Style &quot;Quoted&quot; &amp; &lt;Tag&gt; &apos;Single&apos;&#x9;&#xA;&#xD;"
        );
        let xml = format!("<w:pStyle w:val=\"{escaped}\"/>");
        let parsed = parse_xml(&xml).expect("escaped attribute must parse cleanly");
        assert_eq!(parsed.attr("w:val"), Some(raw));
    }
}
