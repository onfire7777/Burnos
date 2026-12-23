//! BurnOS content v1, independent of the transport. BCH + version byte +
//! field count, then ascending unique (tag:u8, length:u32 BE, bytes) fields.
//! Optional tag 8 is derived image text. It is not part of copy identity.
//! Paths are a sequence of length-prefixed UTF-8 strings, in selection order.
use super::Error;
use iri_string::types::UriStr;
use std::io::Cursor;

const FILE_LIMIT: usize = 128;
const HEADER: &[u8; 4] = b"BCH\x01";

/// One copy can have one of each flavor. All text is UTF-8. Rich formats are
/// inert data, not sanitized documents. Adapters must unwrap native framing.
#[derive(PartialEq, Eq)]
pub enum Format {
    /// Preserve spacing; normalize CRLF and CR to LF.
    Text(String),
    /// HTML snippet, not a Windows CF_HTML envelope.
    Html(String),
    /// Textual RTF 1; no embedded binary runs.
    Rtf(String),
    /// HTTP(S) reference, never dereferenced.
    Url(String),
    /// Eight bits per channel in red, green, blue, alpha order.
    Color([u8; 4]),
    /// Inert path labels, not file contents or permission to open a path.
    Files(Vec<String>),
    /// Encoded PNG. Header checks do not prove that all pixels decode.
    Png(Vec<u8>),
}

/// Borrow of the encoded bytes; the consumer must bound and validate decoding.
pub struct ImagePayload<'a> {
    pub png: &'a [u8],
    pub width: u32,
    pub height: u32,
}

fn geometry(bytes: &[u8]) -> Result<(u32, u32), Error> {
    let mut decoder =
        png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: 1024 * 1024 });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let (w, h) = decoder
        .read_header_info()
        .map_err(|_| Error::Invalid)?
        .size();
    if w == 0 || h == 0 || w > 8192 || h > 8192 || w * h > 16_777_216 {
        return Err(Error::TooLarge);
    }
    // Require an image data chunk and a complete final IEND, without inflating pixels.
    let reader = decoder.read_info().map_err(|_| Error::Invalid)?;
    if reader.info().animation_control.is_some() || !bytes.ends_with(b"\0\0\0\0IEND\xaeB`\x82") {
        return Err(Error::Invalid);
    }
    Ok((w, h))
}

// Structural check only. Reject a second root group, trailing data and excessive depth.
fn textual_rtf(text: &str) -> bool {
    if !text.starts_with(r"{\rtf1") || text.as_bytes().get(6).is_some_and(u8::is_ascii_digit) {
        return false;
    }
    let mut bytes = text.as_bytes().iter();
    let mut depth = 0;
    while let Some(&b) = bytes.next() {
        match b {
            b'\\' => {
                if bytes.as_slice().starts_with(b"bin") || bytes.next().is_none() {
                    return false;
                }
            }
            b'{' => {
                depth += 1;
                if depth > 64 {
                    return false;
                }
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return bytes.len() == 0;
                }
            }
            _ => (),
        }
    }
    false
}

fn web_url(value: &str) -> bool {
    let Ok(uri) = UriStr::new(value) else {
        return false;
    };
    let Some(auth) = uri.authority_components() else {
        return false;
    };
    matches!(
        uri.scheme_str().to_ascii_lowercase().as_str(),
        "http" | "https"
    ) && !auth.host().is_empty()
        && auth.userinfo().is_none()
        && auth.port().is_none_or(|p| p.parse::<u16>().is_ok())
}

pub(super) fn normalize_text(s: &mut String) -> Result<(), Error> {
    if s.trim().is_empty() || s.contains('\0') {
        return Err(Error::Invalid);
    }
    if s.contains('\r') {
        *s = s.replace("\r\n", "\n").replace('\r', "\n");
    }
    s.shrink_to_fit();
    Ok(())
}

impl Format {
    fn tag(&self) -> u8 {
        match self {
            Self::Text(_) => 1,
            Self::Html(_) => 2,
            Self::Rtf(_) => 3,
            Self::Url(_) => 4,
            Self::Color(_) => 5,
            Self::Files(_) => 6,
            Self::Png(_) => 7,
        }
    }
    fn size(&self) -> usize {
        match self {
            Self::Text(s) | Self::Html(s) | Self::Rtf(s) | Self::Url(s) => s.len(),
            Self::Color(_) => 4,
            Self::Files(paths) => paths.iter().map(|s| 4 + s.len()).sum(),
            Self::Png(bytes) => bytes.len(),
        }
    }
    fn sensitive(&self) -> bool {
        match self {
            Self::Text(s) | Self::Html(s) | Self::Rtf(s) | Self::Url(s) => {
                crate::privacy::sensitive(s)
            }
            Self::Files(paths) => paths.iter().any(|p| crate::privacy::sensitive(p)),
            Self::Color(_) | Self::Png(_) => false,
        }
    }
}

pub(super) struct Bundle {
    pub formats: Vec<Format>,
    size: Option<(u32, u32)>,
}

impl Bundle {
    /// None means a credential in any flavor excludes the entire bundle.
    pub fn prepare(mut formats: Vec<Format>, budget: usize) -> Result<Option<Self>, Error> {
        if formats.is_empty() || formats.len() > 7 {
            return Err(Error::Invalid);
        }
        formats.shrink_to_fit();
        formats.sort_unstable_by_key(Format::tag);
        if formats.windows(2).any(|p| p[0].tag() == p[1].tag()) {
            return Err(Error::Invalid);
        }
        let mut total = 5;
        for f in &formats {
            if matches!(f, Format::Files(paths) if paths.len() > FILE_LIMIT) {
                return Err(Error::TooLarge);
            }
            total += 5 + f.size();
            if total > budget {
                return Err(Error::TooLarge);
            }
        }
        if formats.iter().any(Format::sensitive) {
            return Ok(None);
        }
        let mut size = None;
        for f in &mut formats {
            match f {
                Format::Text(s) => normalize_text(s)?,
                Format::Html(s) => {
                    normalize_text(s)?;
                    // A fragment must at least contain a nonempty tag. Never render it.
                    if !s
                        .split_once('<')
                        .and_then(|(_, tail)| tail.split_once('>'))
                        .is_some_and(|(tag, _)| !tag.trim().is_empty())
                    {
                        return Err(Error::Invalid);
                    }
                }
                Format::Rtf(s) => {
                    normalize_text(s)?;
                    if !textual_rtf(s.trim()) {
                        return Err(Error::Invalid);
                    }
                }
                Format::Url(s) => {
                    if !web_url(s) {
                        return Err(Error::Invalid);
                    }
                    s.shrink_to_fit();
                }
                Format::Color(_) => (),
                Format::Files(paths) => {
                    if paths.is_empty() {
                        return Err(Error::Invalid);
                    }
                    paths.shrink_to_fit();
                    for p in paths {
                        if p.trim().is_empty()
                            || p.chars().any(char::is_control)
                            || p.split(['/', '\\']).any(|s| s == "..")
                        {
                            return Err(Error::Invalid);
                        }
                        p.shrink_to_fit();
                    }
                }
                Format::Png(bytes) => {
                    size = Some(geometry(bytes)?);
                    bytes.shrink_to_fit();
                }
            }
        }
        Ok(Some(Self { formats, size }))
    }

    pub fn image(&self) -> Option<ImagePayload<'_>> {
        let (width, height) = self.size?;
        let Format::Png(png) = self.formats.last()? else {
            return None;
        };
        Some(ImagePayload { png, width, height })
    }

    pub fn encode(&self, note: Option<&str>) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        out.push(self.formats.len() as u8 + u8::from(note.is_some()));
        for f in &self.formats {
            out.push(f.tag());
            out.extend_from_slice(&(f.size() as u32).to_be_bytes());
            match f {
                Format::Text(s) | Format::Html(s) | Format::Rtf(s) | Format::Url(s) => {
                    out.extend_from_slice(s.as_bytes())
                }
                Format::Color(rgba) => out.extend_from_slice(rgba),
                Format::Png(bytes) => out.extend_from_slice(bytes),
                Format::Files(paths) => {
                    for path in paths {
                        out.extend_from_slice(&(path.len() as u32).to_be_bytes());
                        out.extend_from_slice(path.as_bytes());
                    }
                }
            }
        }
        if let Some(note) = note {
            out.push(8);
            out.extend_from_slice(&(note.len() as u32).to_be_bytes());
            out.extend_from_slice(note.as_bytes());
        }
        out
    }
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let length = input.split_off(..4).ok_or(Error::Invalid)?;
    let n = u32::from_be_bytes(length.try_into().unwrap()) as usize;
    input.split_off(..n).ok_or(Error::Invalid)
}

fn string(bytes: &[u8]) -> Result<String, Error> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| Error::Invalid)
}

// Never allocate from a claimed length. Enforce the overall budget before parsing,
// and run all the same content checks as an explicit capture before retention.
pub(super) fn decode(bytes: &[u8], budget: usize) -> Result<(Vec<Format>, Option<String>), Error> {
    if bytes.len() > budget {
        return Err(Error::TooLarge);
    }
    let mut input = bytes.strip_prefix(HEADER).ok_or(Error::Invalid)?;
    let count = *input.split_off_first().ok_or(Error::Invalid)?;
    if !(1..=8).contains(&count) {
        return Err(Error::Invalid);
    }
    let mut formats = Vec::new();
    let mut note = None;
    let mut previous = 0;
    for _ in 0..count {
        let tag = *input.split_off_first().ok_or(Error::Invalid)?;
        if tag <= previous {
            return Err(Error::Invalid);
        }
        previous = tag;
        let mut data = field(&mut input)?;
        formats.push(match tag {
            1 => Format::Text(string(data)?),
            2 => Format::Html(string(data)?),
            3 => Format::Rtf(string(data)?),
            4 => Format::Url(string(data)?),
            5 => Format::Color(data.try_into().map_err(|_| Error::Invalid)?),
            6 => {
                let mut files = Vec::new();
                while !data.is_empty() {
                    if files.len() == FILE_LIMIT {
                        return Err(Error::TooLarge);
                    }
                    files.push(string(field(&mut data)?)?);
                }
                Format::Files(files)
            }
            7 => Format::Png(data.to_vec()),
            8 => {
                note = Some(string(data)?);
                continue;
            }
            _ => return Err(Error::Invalid),
        });
    }
    if !input.is_empty() {
        return Err(Error::Invalid);
    }
    Ok((formats, note))
}
