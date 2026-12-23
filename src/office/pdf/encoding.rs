//! PDF text encodings, `/ToUnicode` CMap decoding, Adobe Glyph List resolution,
//! and detection of complex/unmapped glyph and CJK encodings.

use std::collections::BTreeMap;

/// Decoded text string plus whether complex/unmapped glyphs were encountered.
#[derive(Clone, Debug, Default)]
pub(crate) struct DecodedText {
    pub text: String,
    pub unmapped_glyphs: usize,
    pub complex_encoding: bool,
}

/// Decoded `/ToUnicode` CMap mapping 1..=4 byte character codes to Unicode strings.
#[derive(Clone, Debug, Default)]
pub(crate) struct ToUnicodeCMap {
    /// Allowed byte lengths from `begincodespacerange` (sorted ascending).
    code_lengths: Vec<usize>,
    /// Exact mappings from `(byte_len, code_value)` to Unicode string.
    entries: BTreeMap<(usize, u32), String>,
    /// True if parsing hit [`Self::MAX_ENTRIES`] and stopped inserting further mappings.
    truncated: bool,
}

impl ToUnicodeCMap {
    /// Strict upper bound on total code-to-Unicode mapping insertions per CMap.
    pub(crate) const MAX_ENTRIES: usize = 65_536;

    /// Parse a PDF `/ToUnicode` CMap stream.
    pub(crate) fn parse(data: &[u8]) -> Self {
        let mut cmap = Self::default();
        let tokens = tokenize_cmap(data);
        let mut processed = 0usize;
        let mut i = 0usize;
        while i < tokens.len() {
            match tokens[i].as_str() {
                "begincodespacerange" => {
                    i += 1;
                    while i + 1 < tokens.len() && tokens[i] != "endcodespacerange" {
                        if let (Some(lo), Some(_hi)) =
                            (parse_hex_token(&tokens[i]), parse_hex_token(&tokens[i + 1]))
                        {
                            if !lo.is_empty()
                                && lo.len() <= 4
                                && !cmap.code_lengths.contains(&lo.len())
                            {
                                cmap.code_lengths.push(lo.len());
                            }
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                }
                "beginbfchar" => {
                    i += 1;
                    while i + 1 < tokens.len() && tokens[i] != "endbfchar" {
                        if let (Some(src), Some(dst)) =
                            (parse_hex_token(&tokens[i]), parse_hex_token(&tokens[i + 1]))
                        {
                            if let Some((len, code)) = bytes_to_code(&src) {
                                if processed >= Self::MAX_ENTRIES {
                                    cmap.truncated = true;
                                } else {
                                    cmap.entries.insert((len, code), decode_utf16be(&dst));
                                    processed += 1;
                                }
                            }
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                }
                "beginbfrange" => {
                    i += 1;
                    while i + 2 < tokens.len() && tokens[i] != "endbfrange" {
                        let Some(lo_bytes) = parse_hex_token(&tokens[i]) else {
                            i += 1;
                            continue;
                        };
                        let Some(hi_bytes) = parse_hex_token(&tokens[i + 1]) else {
                            i += 1;
                            continue;
                        };
                        let Some((len, lo)) = bytes_to_code(&lo_bytes) else {
                            i += 2;
                            continue;
                        };
                        let Some((hi_len, hi)) = bytes_to_code(&hi_bytes) else {
                            i += 2;
                            continue;
                        };
                        if len != hi_len || lo > hi {
                            i += 2;
                            continue;
                        }
                        // Cap range expansion per range and across the entire CMap to
                        // prevent CPU/memory amplification on crafted streams.
                        let raw_span = hi - lo;
                        let span = raw_span.min(65_535);
                        if raw_span > span {
                            cmap.truncated = true;
                        }
                        if tokens[i + 2] == "[" {
                            let mut j = i + 3;
                            let mut offset = 0u32;
                            while j < tokens.len() && tokens[j] != "]" {
                                if offset <= span
                                    && let Some(dst) = parse_hex_token(&tokens[j])
                                {
                                    if processed >= Self::MAX_ENTRIES {
                                        cmap.truncated = true;
                                    } else {
                                        cmap.entries
                                            .insert((len, lo + offset), decode_utf16be(&dst));
                                        processed += 1;
                                    }
                                    offset += 1;
                                }
                                j += 1;
                            }
                            i = (j + 1).min(tokens.len());
                        } else if let Some(mut dst_bytes) = parse_hex_token(&tokens[i + 2]) {
                            let remaining = Self::MAX_ENTRIES.saturating_sub(processed);
                            let count = (span as usize) + 1;
                            if count > remaining {
                                cmap.truncated = true;
                            }
                            for step in 0..count.min(remaining) {
                                cmap.entries
                                    .insert((len, lo + step as u32), decode_utf16be(&dst_bytes));
                                processed += 1;
                                increment_be_bytes(&mut dst_bytes);
                            }
                            i += 3;
                        } else {
                            i += 3;
                        }
                    }
                }
                _ => i += 1,
            }
        }
        cmap.code_lengths.sort_unstable();
        if cmap.code_lengths.is_empty() {
            // Infer code lengths from inserted entries.
            for &(len, _) in cmap.entries.keys() {
                if !cmap.code_lengths.contains(&len) {
                    cmap.code_lengths.push(len);
                }
            }
            cmap.code_lengths.sort_unstable();
        }
        cmap
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub(crate) fn decode(&self, bytes: &[u8]) -> DecodedText {
        let mut out = DecodedText {
            complex_encoding: self.truncated,
            ..DecodedText::default()
        };
        let mut i = 0usize;
        while i < bytes.len() {
            let mut matched = false;
            for &len in &self.code_lengths {
                if i + len <= bytes.len()
                    && let Some((_, code)) = bytes_to_code(&bytes[i..i + len])
                    && let Some(mapped) = self.entries.get(&(len, code))
                {
                    out.text.push_str(mapped);
                    i += len;
                    matched = true;
                    break;
                }
            }
            if !matched {
                // Consume shortest code space length (or 1 byte) and flag unmapped glyph.
                let step = self
                    .code_lengths
                    .first()
                    .copied()
                    .unwrap_or(1)
                    .min(bytes.len() - i);
                if step == 1 && (0x20..=0x7e).contains(&bytes[i]) {
                    out.text.push(bytes[i] as char);
                } else {
                    out.unmapped_glyphs += 1;
                }
                i += step;
            }
        }
        out
    }
}

/// Standard single-byte PDF base encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BaseEncoding {
    WinAnsi,
    MacRoman,
    Standard,
    PdfDoc,
}

/// Decoder for a single font resource in a PDF page.
#[derive(Clone, Debug)]
pub(crate) struct FontDecoder {
    pub name: String,
    pub to_unicode: Option<ToUnicodeCMap>,
    pub base: BaseEncoding,
    pub differences: BTreeMap<u8, String>,
    /// True for Type0/CIDFont/CJK/custom symbolic fonts lacking a ToUnicode CMap.
    pub complex_without_tounicode: bool,
    /// Optional human-readable reason for complex-encoding warnings.
    pub complex_reason: Option<String>,
}

impl Default for FontDecoder {
    fn default() -> Self {
        Self {
            name: String::new(),
            to_unicode: None,
            base: BaseEncoding::WinAnsi,
            differences: BTreeMap::new(),
            complex_without_tounicode: false,
            complex_reason: None,
        }
    }
}

impl FontDecoder {
    /// Decode raw PDF string operand bytes emitted under this font.
    pub(crate) fn decode_bytes(&self, raw: &[u8]) -> DecodedText {
        if let Some(cmap) = &self.to_unicode
            && !cmap.is_empty()
        {
            return cmap.decode(raw);
        }

        if self.complex_without_tounicode {
            // Try UTF-16BE if even-length and looks like UCS-2/Identity-H printable characters,
            // otherwise flag as unmapped so we never silently fabricate garbled text.
            let mut res = DecodedText {
                complex_encoding: true,
                ..DecodedText::default()
            };
            if raw.len() >= 2 && raw.len().is_multiple_of(2) {
                let mut pairs_ok = 0usize;
                let total_pairs = raw.len() / 2;
                let mut ascii_fallback = String::new();
                for pair in raw.as_chunks::<2>().0 {
                    let cp = u16::from_be_bytes(*pair);
                    if (0x20..=0x7e).contains(&cp) {
                        ascii_fallback.push(cp as u8 as char);
                        pairs_ok += 1;
                    }
                }
                if pairs_ok == total_pairs && pairs_ok > 0 {
                    res.text = ascii_fallback;
                    return res;
                }
            }
            res.unmapped_glyphs = raw.len().max(1);
            return res;
        }

        let mut res = DecodedText::default();
        for &b in raw {
            if let Some(mapped) = self.differences.get(&b) {
                res.text.push_str(mapped);
                continue;
            }
            match decode_single_byte(self.base, b) {
                Some(ch) => res.text.push(ch),
                None => {
                    if b == b'\t' || b == b'\n' || b == b'\r' {
                        res.text.push(' ');
                    } else {
                        res.unmapped_glyphs += 1;
                    }
                }
            }
        }
        res
    }
}

/// Decode a PDF text string (metadata, annotation contents, bookmarks) per ISO 32000-1 §7.9.2.2.
pub(crate) fn decode_pdf_text_string(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xfe, 0xff]) {
        return decode_utf16be(rest);
    }
    if let Some(rest) = raw.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if let Some(ch) = decode_single_byte(BaseEncoding::PdfDoc, b) {
            out.push(ch);
        } else if matches!(b, b'\t' | b'\n' | b'\r') {
            out.push(b as char);
        }
    }
    out
}

/// Encode a Rust string as a PDF text string token (`(...)` for clean ASCII,
/// `<FEFF...>` UTF-16BE hex string when non-ASCII characters are present).
pub(crate) fn encode_pdf_text_string(text: &str) -> String {
    if text
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) || matches!(b, b'\n' | b'\r' | b'\t'))
    {
        let mut out = String::with_capacity(text.len() + 2);
        out.push('(');
        for b in text.bytes() {
            match b {
                b'(' => out.push_str("\\("),
                b')' => out.push_str("\\)"),
                b'\\' => out.push_str("\\\\"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                _ => out.push(b as char),
            }
        }
        out.push(')');
        out
    } else {
        let mut out = String::with_capacity(text.len() * 4 + 6);
        out.push_str("<FEFF");
        for unit in text.encode_utf16() {
            use std::fmt::Write;
            let _ = write!(out, "{unit:04X}");
        }
        out.push('>');
        out
    }
}

/// Decode UTF-16BE bytes (handling surrogate pairs cleanly).
pub(crate) fn decode_utf16be(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        units.push(u16::from_be_bytes(*chunk));
    }
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

/// Resolve an Adobe Glyph List name (or `uniXXXX` / `uXXXX`) into Unicode text.
pub(crate) fn glyph_name_to_string(name: &str) -> Option<String> {
    if let Some(ch) = match name {
        "space" | "nbspace" => Some(' '),
        "exclam" => Some('!'),
        "quotedbl" => Some('"'),
        "numbersign" => Some('#'),
        "dollar" => Some('$'),
        "percent" => Some('%'),
        "ampersand" => Some('&'),
        "quotesingle" => Some('\''),
        "parenleft" => Some('('),
        "parenright" => Some(')'),
        "asterisk" => Some('*'),
        "plus" => Some('+'),
        "comma" => Some(','),
        "hyphen" | "minus" | "sfthyphen" => Some('-'),
        "period" => Some('.'),
        "slash" => Some('/'),
        "zero" => Some('0'),
        "one" => Some('1'),
        "two" => Some('2'),
        "three" => Some('3'),
        "four" => Some('4'),
        "five" => Some('5'),
        "six" => Some('6'),
        "seven" => Some('7'),
        "eight" => Some('8'),
        "nine" => Some('9'),
        "colon" => Some(':'),
        "semicolon" => Some(';'),
        "less" => Some('<'),
        "equal" => Some('='),
        "greater" => Some('>'),
        "question" => Some('?'),
        "at" => Some('@'),
        "bracketleft" => Some('['),
        "backslash" => Some('\\'),
        "bracketright" => Some(']'),
        "asciicircum" => Some('^'),
        "underscore" => Some('_'),
        "grave" => Some('`'),
        "braceleft" => Some('{'),
        "bar" => Some('|'),
        "braceright" => Some('}'),
        "asciitilde" => Some('~'),
        "quoteleft" => Some('\u{2018}'),
        "quoteright" => Some('\u{2019}'),
        "quotedblleft" => Some('\u{201C}'),
        "quotedblright" => Some('\u{201D}'),
        "quotedblbase" => Some('\u{201E}'),
        "quotesinglbase" => Some('\u{201A}'),
        "bullet" => Some('\u{2022}'),
        "endash" => Some('\u{2013}'),
        "emdash" => Some('\u{2014}'),
        "ellipsis" => Some('\u{2026}'),
        "Euro" => Some('\u{20AC}'),
        "copyright" => Some('\u{00A9}'),
        "registered" => Some('\u{00AE}'),
        "trademark" => Some('\u{2122}'),
        "section" => Some('\u{00A7}'),
        "degree" => Some('\u{00B0}'),
        "plusminus" => Some('\u{00B1}'),
        "multiply" => Some('\u{00D7}'),
        "divide" => Some('\u{00F7}'),
        "guillemotleft" => Some('\u{00AB}'),
        "guillemotright" => Some('\u{00BB}'),
        "Agrave" => Some('\u{00C0}'),
        "Aacute" => Some('\u{00C1}'),
        "Acircumflex" => Some('\u{00C2}'),
        "Atilde" => Some('\u{00C3}'),
        "Adieresis" => Some('\u{00C4}'),
        "Aring" => Some('\u{00C5}'),
        "AE" => Some('\u{00C6}'),
        "Ccedilla" => Some('\u{00C7}'),
        "Egrave" => Some('\u{00C8}'),
        "Eacute" => Some('\u{00C9}'),
        "Ecircumflex" => Some('\u{00CA}'),
        "Edieresis" => Some('\u{00CB}'),
        "Iacute" => Some('\u{00CD}'),
        "Ntilde" => Some('\u{00D1}'),
        "Oacute" => Some('\u{00D3}'),
        "Odieresis" => Some('\u{00D6}'),
        "Uacute" => Some('\u{00DA}'),
        "Udieresis" => Some('\u{00DC}'),
        "germandbls" => Some('\u{00DF}'),
        "agrave" => Some('\u{00E0}'),
        "aacute" => Some('\u{00E1}'),
        "acircumflex" => Some('\u{00E2}'),
        "atilde" => Some('\u{00E3}'),
        "adieresis" => Some('\u{00E4}'),
        "aring" => Some('\u{00E5}'),
        "ae" => Some('\u{00E6}'),
        "ccedilla" => Some('\u{00E7}'),
        "egrave" => Some('\u{00E8}'),
        "eacute" => Some('\u{00E9}'),
        "ecircumflex" => Some('\u{00EA}'),
        "edieresis" => Some('\u{00EB}'),
        "igrave" => Some('\u{00EC}'),
        "iacute" => Some('\u{00ED}'),
        "icircumflex" => Some('\u{00EE}'),
        "idieresis" => Some('\u{00EF}'),
        "ntilde" => Some('\u{00F1}'),
        "ograve" => Some('\u{00F2}'),
        "oacute" => Some('\u{00F3}'),
        "ocircumflex" => Some('\u{00F4}'),
        "otilde" => Some('\u{00F5}'),
        "odieresis" => Some('\u{00F6}'),
        "ugrave" => Some('\u{00F9}'),
        "uacute" => Some('\u{00FA}'),
        "ucircumflex" => Some('\u{00FB}'),
        "udieresis" => Some('\u{00FC}'),
        "Idotaccent" => Some('\u{0130}'),
        "dotlessi" => Some('\u{0131}'),
        _ => None,
    } {
        return Some(ch.to_string());
    }

    // Standard ligatures.
    match name {
        "fi" => return Some("fi".to_owned()),
        "fl" => return Some("fl".to_owned()),
        "ff" => return Some("ff".to_owned()),
        "ffi" => return Some("ffi".to_owned()),
        "ffl" => return Some("ffl".to_owned()),
        _ => {}
    }

    // Single ASCII letter glyph names (`A`..`Z`, `a`..`z`).
    if name.len() == 1 {
        let ch = name.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return Some((ch as char).to_string());
        }
    }

    // `uniXXXX` (4-hex-digit sequences).
    if let Some(hex) = name.strip_prefix("uni")
        && !hex.is_empty()
        && hex.len().is_multiple_of(4)
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let mut s = String::new();
        for chunk in hex.as_bytes().as_chunks::<4>().0 {
            let chunk_str = std::str::from_utf8(chunk).ok()?;
            let cp = u32::from_str_radix(chunk_str, 16).ok()?;
            if let Some(ch) = char::from_u32(cp) {
                s.push(ch);
            }
        }
        if !s.is_empty() {
            return Some(s);
        }
    }

    // `uXXXX` / `uXXXXX`.
    if let Some(hex) = name.strip_prefix('u')
        && (4..=6).contains(&hex.len())
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(cp) = u32::from_str_radix(hex, 16)
        && let Some(ch) = char::from_u32(cp)
    {
        return Some(ch.to_string());
    }

    None
}

fn decode_single_byte(enc: BaseEncoding, b: u8) -> Option<char> {
    if (0x20..=0x7e).contains(&b) {
        return Some(b as char);
    }
    match enc {
        BaseEncoding::WinAnsi => decode_win_ansi_high(b),
        BaseEncoding::PdfDoc => decode_pdf_doc_byte(b),
        BaseEncoding::MacRoman => decode_mac_roman_high(b),
        BaseEncoding::Standard => decode_standard_high(b),
    }
}

fn decode_win_ansi_high(b: u8) -> Option<char> {
    if b < 0x80 {
        return None;
    }
    const CP1252_80_9F: [Option<char>; 32] = [
        Some('\u{20AC}'),
        None,
        Some('\u{201A}'),
        Some('\u{0192}'),
        Some('\u{201E}'),
        Some('\u{2026}'),
        Some('\u{2020}'),
        Some('\u{2021}'),
        Some('\u{02C6}'),
        Some('\u{2030}'),
        Some('\u{0160}'),
        Some('\u{2039}'),
        Some('\u{0152}'),
        None,
        Some('\u{017D}'),
        None,
        None,
        Some('\u{2018}'),
        Some('\u{2019}'),
        Some('\u{201C}'),
        Some('\u{201D}'),
        Some('\u{2022}'),
        Some('\u{2013}'),
        Some('\u{2014}'),
        Some('\u{02DC}'),
        Some('\u{2122}'),
        Some('\u{0161}'),
        Some('\u{203A}'),
        Some('\u{0153}'),
        None,
        Some('\u{017E}'),
        Some('\u{0178}'),
    ];
    if b < 0xa0 {
        CP1252_80_9F[(b - 0x80) as usize]
    } else {
        char::from_u32(u32::from(b))
    }
}

fn decode_pdf_doc_byte(b: u8) -> Option<char> {
    if (0x20..=0x7e).contains(&b) {
        return Some(b as char);
    }
    if b >= 0xa1 {
        return char::from_u32(u32::from(b));
    }
    match b {
        0x18 => Some('\u{02D8}'),
        0x19 => Some('\u{02C7}'),
        0x1a => Some('\u{02C6}'),
        0x1b => Some('\u{02D9}'),
        0x1c => Some('\u{02DD}'),
        0x1d => Some('\u{02DB}'),
        0x1e => Some('\u{02DA}'),
        0x1f => Some('\u{02DC}'),
        0x80 => Some('\u{2022}'),
        0x81 => Some('\u{2020}'),
        0x82 => Some('\u{2021}'),
        0x83 => Some('\u{2026}'),
        0x84 => Some('\u{2014}'),
        0x85 => Some('\u{2013}'),
        0x86 => Some('\u{0192}'),
        0x87 => Some('\u{2044}'),
        0x88 => Some('\u{2039}'),
        0x89 => Some('\u{203A}'),
        0x8a => Some('\u{2212}'),
        0x8b => Some('\u{2030}'),
        0x8c => Some('\u{201E}'),
        0x8d => Some('\u{201C}'),
        0x8e => Some('\u{201D}'),
        0x8f => Some('\u{2018}'),
        0x90 => Some('\u{2019}'),
        0x91 => Some('\u{201A}'),
        0x92 => Some('\u{2122}'),
        0x93 => Some('\u{FB01}'),
        0x94 => Some('\u{FB02}'),
        0x95 => Some('\u{0141}'),
        0x96 => Some('\u{0152}'),
        0x97 => Some('\u{0160}'),
        0x98 => Some('\u{0178}'),
        0x99 => Some('\u{017D}'),
        0x9a => Some('\u{0131}'),
        0x9b => Some('\u{0142}'),
        0x9c => Some('\u{0153}'),
        0x9d => Some('\u{0161}'),
        0x9e => Some('\u{017E}'),
        0xa0 => Some('\u{20AC}'),
        _ => None,
    }
}

fn decode_mac_roman_high(b: u8) -> Option<char> {
    if b < 0x80 {
        return None;
    }
    const MAC_ROMAN_80_FF: [char; 128] = [
        '\u{00C4}', '\u{00C5}', '\u{00C7}', '\u{00C9}', '\u{00D1}', '\u{00D6}', '\u{00DC}',
        '\u{00E1}', '\u{00E0}', '\u{00E2}', '\u{00E4}', '\u{00E3}', '\u{00E5}', '\u{00E7}',
        '\u{00E9}', '\u{00E8}', '\u{00EA}', '\u{00EB}', '\u{00ED}', '\u{00EC}', '\u{00EE}',
        '\u{00EF}', '\u{00F1}', '\u{00F3}', '\u{00F2}', '\u{00F4}', '\u{00F6}', '\u{00F5}',
        '\u{00FA}', '\u{00F9}', '\u{00FB}', '\u{00FC}', '\u{2020}', '\u{00B0}', '\u{00A2}',
        '\u{00A3}', '\u{00A7}', '\u{2022}', '\u{00B6}', '\u{00DF}', '\u{00AE}', '\u{00A9}',
        '\u{2122}', '\u{00B4}', '\u{00A8}', '\u{2260}', '\u{00C6}', '\u{00D8}', '\u{221E}',
        '\u{00B1}', '\u{2264}', '\u{2265}', '\u{00A5}', '\u{00B5}', '\u{2202}', '\u{2211}',
        '\u{220F}', '\u{03C0}', '\u{222B}', '\u{00AA}', '\u{00BA}', '\u{03A9}', '\u{00E6}',
        '\u{00F8}', '\u{00BF}', '\u{00A1}', '\u{00AC}', '\u{221A}', '\u{0192}', '\u{2248}',
        '\u{2206}', '\u{00AB}', '\u{00BB}', '\u{2026}', '\u{00A0}', '\u{00C0}', '\u{00C3}',
        '\u{00D5}', '\u{0152}', '\u{0153}', '\u{2013}', '\u{2014}', '\u{201C}', '\u{201D}',
        '\u{2018}', '\u{2019}', '\u{00F7}', '\u{25CA}', '\u{00FF}', '\u{0178}', '\u{2044}',
        '\u{20AC}', '\u{2039}', '\u{203A}', '\u{FB01}', '\u{FB02}', '\u{2021}', '\u{00B7}',
        '\u{201A}', '\u{201E}', '\u{2030}', '\u{00C2}', '\u{00CA}', '\u{00C1}', '\u{00CB}',
        '\u{00C8}', '\u{00CD}', '\u{00CE}', '\u{00CF}', '\u{00CC}', '\u{00D3}', '\u{00D4}',
        '\u{F8FF}', '\u{00D2}', '\u{00DA}', '\u{00DB}', '\u{00D9}', '\u{0131}', '\u{02C6}',
        '\u{02DC}', '\u{00AF}', '\u{02D8}', '\u{02D9}', '\u{02DA}', '\u{00B8}', '\u{02DD}',
        '\u{02DB}', '\u{02C7}',
    ];
    Some(MAC_ROMAN_80_FF[(b - 0x80) as usize])
}

fn decode_standard_high(b: u8) -> Option<char> {
    match b {
        0xa1 => Some('\u{00A1}'),
        0xa2 => Some('\u{00A2}'),
        0xa3 => Some('\u{00A3}'),
        0xa4 => Some('\u{2044}'),
        0xa5 => Some('\u{00A5}'),
        0xa6 => Some('\u{0192}'),
        0xa7 => Some('\u{00A7}'),
        0xa8 => Some('\u{00A4}'),
        0xa9 => Some('\''),
        0xaa => Some('\u{201C}'),
        0xab => Some('\u{00AB}'),
        0xac => Some('\u{2039}'),
        0xad => Some('\u{203A}'),
        0xae => Some('\u{FB01}'),
        0xaf => Some('\u{FB02}'),
        0xb1 => Some('\u{2013}'),
        0xb2 => Some('\u{2020}'),
        0xb3 => Some('\u{2021}'),
        0xb4 => Some('\u{00B7}'),
        0xb6 => Some('\u{00B6}'),
        0xb7 => Some('\u{2022}'),
        0xb8 => Some('\u{201A}'),
        0xb9 => Some('\u{201E}'),
        0xba => Some('\u{201D}'),
        0xbb => Some('\u{00BB}'),
        0xbc => Some('\u{2026}'),
        0xbd => Some('\u{2030}'),
        0xbf => Some('\u{00BF}'),
        0xd0 => Some('\u{2014}'),
        _ => None,
    }
}

fn tokenize_cmap(data: &[u8]) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b.is_ascii_whitespace() || b == 0 {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        // Dictionary delimiters (`/CIDSystemInfo << ... >> def`) and any stray `>` carry
        // no mapping data. Every branch must advance `i`, or this loop never ends.
        if b == b'>' || data[i..].starts_with(b"<<") {
            i += if b == b'<' { 2 } else { 1 };
            continue;
        }
        if b == b'<' {
            let start = i;
            i += 1;
            while i < data.len() && data[i] != b'>' {
                i += 1;
            }
            if i < data.len() {
                i += 1;
            }
            tokens.push(String::from_utf8_lossy(&data[start..i]).into_owned());
            continue;
        }
        if b == b'[' || b == b']' {
            tokens.push((b as char).to_string());
            i += 1;
            continue;
        }
        let start = i;
        while i < data.len()
            && !data[i].is_ascii_whitespace()
            && !matches!(data[i], b'<' | b'>' | b'[' | b']' | b'%')
        {
            i += 1;
        }
        tokens.push(String::from_utf8_lossy(&data[start..i]).into_owned());
    }
    tokens
}

fn parse_hex_token(tok: &str) -> Option<Vec<u8>> {
    let inner = tok.strip_prefix('<')?.strip_suffix('>')?;
    let mut bytes = Vec::new();
    let mut hi: Option<u8> = None;
    for b in inner.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let n = crate::office::pdf::flate::hex_nibble(b)?;
        match hi {
            None => hi = Some(n),
            Some(h) => {
                bytes.push((h << 4) | n);
                hi = None;
            }
        }
    }
    if let Some(h) = hi {
        bytes.push(h << 4);
    }
    Some(bytes)
}

fn bytes_to_code(bytes: &[u8]) -> Option<(usize, u32)> {
    if bytes.is_empty() || bytes.len() > 4 {
        return None;
    }
    let mut val = 0u32;
    for &b in bytes {
        val = (val << 8) | u32::from(b);
    }
    Some((bytes.len(), val))
}

fn increment_be_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut().rev() {
        if *b < 0xff {
            *b += 1;
            break;
        }
        *b = 0;
    }
}
