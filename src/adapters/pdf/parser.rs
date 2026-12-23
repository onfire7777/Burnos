//! Single-revision classic PDF. Object boundaries are established sequentially,
//! never by looking for object-like substrings inside stream bytes. The xref
//! table is cross-checked against this index; bad offsets use the latter.
use super::*;
use miniz_oxide::inflate::{
    TINFLStatus,
    core::{
        DecompressorOxide, decompress,
        inflate_flags::{TINFL_FLAG_PARSE_ZLIB_HEADER, TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF},
    },
};
use std::collections::{BTreeMap, BTreeSet};
type Id = (u32, u32);
pub(super) type Parsed<T> = Result<T, PdfLimitation>;
fn invalid() -> PdfLimitation {
    malformed("Invalid or truncated PDF syntax")
}
#[derive(Debug)]
pub(super) enum Val {
    Name(String),
    Bytes(Vec<u8>),
    Word(String),
    Array(Vec<Val>),
    Dict(BTreeMap<String, Val>),
    Ref(Id),
}
impl Val {
    fn get(&self, key: &str) -> Option<&Val> {
        if let Self::Dict(d) = self {
            d.get(key)
        } else {
            None
        }
    }
    fn name(&self) -> Option<&str> {
        if let Self::Name(n) = self {
            Some(n)
        } else {
            None
        }
    }
    fn kind(&self) -> Option<&str> {
        self.get("Type")?.name()
    }
    fn number(&self) -> Option<usize> {
        if let Self::Word(s) = self {
            s.parse().ok()
        } else {
            None
        }
    }
}
fn space(c: u8) -> bool {
    c == 0 || c.is_ascii_whitespace()
}
fn delim(c: u8) -> bool {
    space(c) || b"()<>[]{}/%".contains(&c)
}
fn hex(c: u8) -> Parsed<u8> {
    (c as char)
        .to_digit(16)
        .map(|x| x as u8)
        .ok_or_else(invalid)
}

pub(super) struct Lex<'a> {
    data: &'a [u8],
    pos: usize,
    left: usize,
    objects: bool,
}
impl<'a> Lex<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            left: 250_000,
            objects: false,
        }
    }
    fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }
    fn byte(&mut self) -> Parsed<u8> {
        let b = *self.rest().first().ok_or_else(invalid)?;
        self.pos += 1;
        Ok(b)
    }
    fn take(&mut self, pat: &[u8]) -> bool {
        if self.rest().starts_with(pat) {
            self.pos += pat.len();
            true
        } else {
            false
        }
    }
    fn skip(&mut self) {
        loop {
            while self.rest().first().is_some_and(|&c| space(c)) {
                self.pos += 1
            }
            if !self.take(b"%") {
                break;
            }
            while self
                .rest()
                .first()
                .is_some_and(|c| !matches!(c, b'\n' | b'\r'))
            {
                self.pos += 1
            }
        }
    }
    pub fn more(&mut self) -> bool {
        self.skip();
        !self.rest().is_empty()
    }
    fn word(&mut self) -> Parsed<&'a str> {
        self.skip();
        let start = self.pos;
        while self.rest().first().is_some_and(|&c| !delim(c)) {
            self.pos += 1;
            if self.pos - start > 256 {
                return Err(invalid());
            }
        }
        if start == self.pos {
            return Err(invalid());
        }
        std::str::from_utf8(&self.data[start..self.pos]).map_err(|_| invalid())
    }
    fn num(&mut self) -> Parsed<u32> {
        self.word()?.parse().map_err(|_| invalid())
    }
    fn name(&mut self) -> Parsed<String> {
        if !self.take(b"/") {
            return Err(invalid());
        }
        let mut s = String::new();
        while self.rest().first().is_some_and(|&c| !delim(c)) {
            let mut c = self.byte()?;
            if c == b'#' {
                c = hex(self.byte()?)? * 16 + hex(self.byte()?)?;
            }
            if s.len() > 255 {
                return Err(invalid());
            }
            s.push(c as char)
        }
        Ok(s)
    }
    fn literal(&mut self) -> Parsed<Vec<u8>> {
        let mut bytes = vec![];
        let mut level = 1;
        loop {
            let c = self.byte()?;
            bytes.push(match c {
                b'(' => {
                    level += 1;
                    if level > 64 {
                        return Err(invalid());
                    }
                    c
                }
                b')' => {
                    level -= 1;
                    if level == 0 {
                        return Ok(bytes);
                    }
                    c
                }
                b'\\' => match self.byte()? {
                    b'n' => 10,
                    b'r' => 13,
                    b't' => 9,
                    b'b' => 8,
                    b'f' => 12,
                    b'\r' => {
                        self.take(b"\n");
                        continue;
                    }
                    b'\n' => continue,
                    d @ b'0'..=b'7' => {
                        let mut v = d - b'0';
                        for _ in 0..2 {
                            if !matches!(self.rest().first(), Some(b'0'..=b'7')) {
                                break;
                            }
                            v = v.wrapping_mul(8) + (self.byte()? - b'0');
                        }
                        v
                    }
                    b => b,
                },
                _ => c,
            });
        }
    }
    pub fn value(&mut self, depth: usize) -> Parsed<Val> {
        if depth > 64 || self.left == 0 {
            return Err(malformed("PDF nesting or token limit"));
        }
        self.left -= 1;
        self.skip();
        if self.take(b"<<") {
            let mut map = BTreeMap::new();
            loop {
                self.skip();
                if self.take(b">>") {
                    return Ok(Val::Dict(map));
                }
                let key = self.name()?;
                if map.insert(key, self.value(depth + 1)?).is_some() {
                    return Err(invalid());
                }
            }
        }
        if self.take(b"[") {
            let mut a = vec![];
            loop {
                self.skip();
                if self.take(b"]") {
                    return Ok(Val::Array(a));
                }
                a.push(self.value(depth + 1)?);
            }
        }
        if self.take(b"(") {
            return self.literal().map(Val::Bytes);
        }
        if self.take(b"<") {
            let mut bytes = vec![];
            let mut high = None;
            loop {
                let c = self.byte()?;
                if c == b'>' {
                    if let Some(h) = high {
                        bytes.push(h * 16)
                    }
                    return Ok(Val::Bytes(bytes));
                }
                if space(c) {
                    continue;
                }
                let digit = hex(c)?;
                if let Some(h) = high.take() {
                    bytes.push(h * 16 + digit)
                } else {
                    high = Some(digit)
                }
            }
        }
        if self.rest().starts_with(b"/") {
            return self.name().map(Val::Name);
        }
        let word = self.word()?;
        if self.objects
            && let Ok(n) = word.parse::<u32>()
        {
            let save = self.pos;
            if let Ok(g) = self.num()
                && self.word().ok() == Some("R")
            {
                return Ok(Val::Ref((n, g)));
            }
            self.pos = save;
        }
        Ok(Val::Word(word.into()))
    }
}
struct Object<'a> {
    value: Val,
    stream: Option<&'a [u8]>,
    offset: usize,
}
#[derive(Default)]
struct File<'a> {
    objects: BTreeMap<Id, Object<'a>>,
    trailer: Option<Val>,
}
impl<'a> File<'a> {
    fn resolve<'s>(&'s self, v: &'s Val) -> Option<&'s Val> {
        match v {
            Val::Ref(r) => Some(&self.objects.get(r)?.value),
            _ => Some(v),
        }
    }
    // Treat even a plausible index as a hint until the linear pass agrees
    // with every offset. In particular, never scan within a binary stream
    // for a textual endstream sentinel or arbitrary length objects.
    fn xref(data: &[u8]) -> Option<(usize, BTreeMap<Id, usize>)> {
        let footer = data.windows(9).rposition(|w| w == b"startxref")?;
        let offset = Lex::new(&data[footer + 9..]).num().ok()? as usize;
        let mut l = Lex::new(data.get(offset..footer)?);
        if l.word().ok()? != "xref" {
            return None;
        }
        let mut index = BTreeMap::new();
        let mut left = 10001;
        while l.more() {
            if l.rest().starts_with(b"trailer") {
                return Some((offset, index));
            }
            let start = l.num().ok()?;
            let count = l.num().ok()?;
            if count == 0 || count > left {
                return None;
            }
            left -= count;
            for n in 0..count {
                let pos = l.num().ok()? as usize;
                let generation = l.num().ok()?;
                let mark = l.word().ok()?;
                if mark == "f" {
                    continue;
                }
                if mark != "n"
                    || pos >= offset
                    || index
                        .insert((start.checked_add(n)?, generation), pos)
                        .is_some()
                {
                    return None;
                }
            }
        }
        None
    }
    fn indexed_length(data: &[u8], id: Id, offset: usize) -> Option<usize> {
        let slice = data.get(offset..)?;
        let mut l = Lex::new(&slice[..slice.len().min(256)]);
        if (l.num().ok()?, l.num().ok()?) != id || l.word().ok()? != "obj" {
            return None;
        }
        let len = l.num().ok()? as usize;
        (l.word().ok()? == "endobj").then_some(len)
    }
    fn parse(data: &'a [u8], job: &Job, doc: &mut PdfExtractDocument) -> Parsed<Self> {
        let mut file = Self::default();
        let mut l = Lex::new(data);
        l.objects = true;
        let mut valid_index = false;
        let index = Self::xref(data);
        let mut forward_lengths = BTreeMap::new();
        while l.more() {
            if job.check().is_err() {
                return Err(invalid());
            }
            let offset = l.pos;
            if l.rest().starts_with(b"xref") || l.rest().starts_with(b"trailer") {
                let idx = l
                    .rest()
                    .windows(7)
                    .position(|s| s == b"trailer")
                    .ok_or_else(invalid)?;
                l.pos += idx + 7;
                let trailer = l.value(0)?;
                if trailer.get("Encrypt").is_some() {
                    return Err(PdfLimitation::Encrypted);
                }
                if trailer.get("Prev").is_some() || trailer.get("XRefStm").is_some() {
                    return Err(malformed(
                        "Multiple revisions or hybrid index not supported",
                    ));
                }
                file.trailer = Some(trailer);
                valid_index = l.word().ok() == Some("startxref")
                    && l.num().ok() == Some(offset as u32)
                    && index.as_ref().is_some_and(|(pos, table)| {
                        *pos == offset
                            && table.len() == file.objects.len()
                            && table
                                .iter()
                                .all(|(id, n)| file.objects.get(id).is_some_and(|o| o.offset == *n))
                    });
                // Never resurrect stale text from an earlier revision.
                if l.more() {
                    return Err(malformed("Unexpected content after trailer"));
                }
                break;
            }
            if file.objects.len() >= 10_000 {
                return Err(malformed("Object limit"));
            }
            let id = (l.num()?, l.num()?);
            if l.word()? != "obj" {
                return Err(invalid());
            }
            let value = l.value(0)?;
            l.skip();
            if value.get("Encrypt").is_some() {
                return Err(PdfLimitation::Encrypted);
            }
            if matches!(value.kind(), Some("ObjStm" | "XRef")) {
                return Err(malformed("Compressed object indexes are unsupported"));
            }
            let mut stream = None;
            if l.take(b"stream") {
                if !(l.take(b"\r\n") || l.take(b"\n") || l.take(b"\r")) {
                    return Err(invalid());
                }
                let length = value.get("Length").ok_or_else(invalid)?;
                let len = match (file.resolve(length), length) {
                    (Some(val), _) => val.number().ok_or_else(invalid)?,
                    (None, Val::Ref(id)) => {
                        let pos = index
                            .as_ref()
                            .and_then(|(_, table)| table.get(id))
                            .ok_or_else(invalid)?;
                        let len = Self::indexed_length(data, *id, *pos).ok_or_else(invalid)?;
                        forward_lengths.insert(*id, len);
                        len
                    }
                    _ => return Err(invalid()),
                };
                stream = Some(l.rest().get(..len).ok_or_else(invalid)?);
                l.pos += len;
                if l.word()? != "endstream" {
                    return Err(invalid());
                }
            }
            if l.word()? != "endobj"
                || file
                    .objects
                    .insert(
                        id,
                        Object {
                            value,
                            stream,
                            offset,
                        },
                    )
                    .is_some()
            {
                return Err(invalid());
            }
        }
        if !forward_lengths.is_empty()
            && (!valid_index
                || forward_lengths.iter().any(|(id, len)| {
                    file.objects.get(id).and_then(|o| o.value.number()) != Some(*len)
                }))
        {
            return Err(malformed("Inconsistent indirect stream length"));
        }
        if !valid_index {
            doc.limitations
                .push(malformed("Missing or inconsistent xref; used linear index"))
        }
        if !data.trim_ascii_end().ends_with(b"%%EOF") {
            doc.limitations.push(malformed("Missing %%EOF"))
        }
        Ok(file)
    }
    fn pages<'s>(
        &'s self,
        node: &'s Val,
        inherited: Option<&'s Val>,
        depth: usize,
        seen: &mut BTreeSet<Id>,
        out: &mut Vec<Page<'s>>,
    ) -> Parsed<()> {
        let Val::Ref(id) = node else {
            return Err(invalid());
        };
        if depth >= 64 || !seen.insert(*id) {
            return Err(malformed("Cyclic or deep page tree"));
        }
        let v = self.resolve(node).ok_or_else(invalid)?;
        let res = v.get("Resources").or(inherited);
        match v.kind() {
            Some("Page") => out.push(Page {
                dict: v,
                resources: res,
            }),
            Some("Pages") => {
                let Some(Val::Array(kids)) = v.get("Kids").and_then(|a| self.resolve(a)) else {
                    return Err(invalid());
                };
                for child in kids {
                    self.pages(child, res, depth + 1, seen, out)?
                }
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
    fn decode(&self, v: &Val, page: u32, budget: &mut usize, job: &Job) -> Parsed<Vec<u8>> {
        if job.check().is_err() {
            return Err(invalid());
        }
        let Val::Ref(id) = v else {
            return Err(invalid());
        };
        let obj = self.objects.get(id).ok_or_else(invalid)?;
        let raw = obj.stream.ok_or(PdfLimitation::TruncatedStream { page })?;
        let limit = PdfLimitation::DecompressionLimitExceeded { page };
        let data = match obj.value.get("Filter") {
            None => {
                if raw.len() > *budget {
                    return Err(limit);
                }
                raw.to_vec()
            }
            Some(f) => {
                let name = match self.resolve(f) {
                    Some(Val::Array(a)) if a.len() == 1 => a[0].name(),
                    Some(other) => other.name(),
                    None => None,
                };
                if !matches!(name, Some("FlateDecode" | "Fl"))
                    || obj.value.get("DecodeParms").is_some()
                {
                    return Err(PdfLimitation::UnsupportedFilter {
                        page,
                        filter: redact_secrets(name.unwrap_or("filter chain"), &[]),
                    });
                }
                return inflate(raw, page, budget, job);
            }
        };
        *budget -= data.len();
        Ok(data)
    }
}
// Unlike a Vec-only helper, the core API exposes *consumed* input: trailing
// padding must not buy more inflate budget. Keep the complete output history,
// yield between chunks, and charge bytes even if a later checksum fails.
fn inflate(raw: &[u8], page: u32, budget: &mut usize, job: &Job) -> Parsed<Vec<u8>> {
    let limit = PdfLimitation::DecompressionLimitExceeded { page };
    let cap = (*budget).min(raw.len().saturating_mul(20));
    if cap == 0 {
        return Err(limit);
    }
    let flags = TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
    let mut decoder = Box::<DecompressorOxide>::default();
    let mut out = Vec::new();
    let (mut read, mut written) = (0, 0);
    loop {
        if job.check().is_err() {
            return Err(invalid());
        }
        out.resize(cap.min(out.len() + 32 * 1024), 0);
        let (status, used, produced) =
            decompress(&mut decoder, &raw[read..], &mut out, written, flags);
        read += used;
        written += produced;
        *budget -= produced;
        match status {
            TINFLStatus::HasMoreOutput if out.len() < cap => continue,
            TINFLStatus::HasMoreOutput => return Err(limit),
            TINFLStatus::Done if written > read.saturating_mul(20) => return Err(limit),
            TINFLStatus::Done if read == raw.len() => {
                out.truncate(written);
                return Ok(out);
            }
            _ => return Err(PdfLimitation::TruncatedStream { page }),
        }
    }
}
struct Page<'a> {
    dict: &'a Val,
    resources: Option<&'a Val>,
}
struct Budget {
    streams: usize,
    text: usize,
}
impl File<'_> {
    fn read_page(&self, p: &Page, page: u32, budget: &mut Budget, job: &Job) -> Parsed<String> {
        let mut maps = BTreeMap::new();
        if let Some(Val::Dict(fonts)) = p
            .resources
            .and_then(|v| self.resolve(v))
            .and_then(|r| r.get("Font"))
            .and_then(|v| self.resolve(v))
        {
            if fonts.len() > 64 {
                return Err(invalid());
            }
            let mut entries = 16384;
            for (name, font) in fonts {
                if let Some(map) = self.resolve(font).and_then(|v| v.get("ToUnicode")) {
                    let bytes = self.decode(map, page, &mut budget.streams, job)?;
                    maps.insert(name.clone(), text::cmap(&bytes, &mut entries)?);
                }
            }
        }
        let Some(contents) = p.dict.get("Contents") else {
            return Ok(String::new());
        };
        let refs = match self.resolve(contents) {
            Some(Val::Array(a)) => a.as_slice(),
            _ => std::slice::from_ref(contents),
        };
        if refs.len() > 1024 {
            return Err(invalid());
        }
        let mut joined = vec![];
        for v in refs {
            joined.extend(self.decode(v, page, &mut budget.streams, job)?);
            joined.push(b'\n')
        }
        text::extract(&joined, &maps, job, &mut budget.text)
    }
}
pub(super) fn extract(
    bytes: &[u8],
    opts: &PdfExtractOptions,
    job: &Job,
    doc: &mut PdfExtractDocument,
) -> Parsed<()> {
    let file = File::parse(bytes, job, doc)?;
    let trailer = file.trailer.as_ref();
    if let Some(info) = trailer
        .and_then(|t| t.get("Info"))
        .and_then(|v| file.resolve(v))
    {
        let field = |key| match info.get(key).and_then(|v| file.resolve(v)) {
            Some(Val::Bytes(s)) if s.len() <= 2048 => Some(redact_secrets(&text::string(s), &[])),
            _ => None,
        };
        doc.metadata = PdfMetadata {
            title: field("Title"),
            author: field("Author"),
            subject: field("Subject"),
        };
    }
    let catalog = match trailer.and_then(|t| t.get("Root")) {
        Some(root) => file.resolve(root),
        None => file
            .objects
            .values()
            .map(|o| &o.value)
            .find(|v| v.kind() == Some("Catalog")),
    }
    .ok_or_else(invalid)?;
    let mut pages = vec![];
    file.pages(
        catalog.get("Pages").ok_or_else(invalid)?,
        None,
        0,
        &mut BTreeSet::new(),
        &mut pages,
    )?;
    if pages.is_empty() {
        return Err(invalid());
    }
    doc.page_count = pages.len() as u32;
    let last = opts.last_page.unwrap_or(doc.page_count).min(doc.page_count);
    let requested = last.saturating_add(1).saturating_sub(opts.first_page);
    let count = requested.min(MAX_PAGES);
    let mut budget = Budget {
        streams: MAX_DECODED,
        text: MAX_TEXT,
    };
    for i in 0..count {
        let page = opts.first_page + i;
        job.emit(
            "ExtractingPage",
            &format!("Reading page {page}"),
            i + 1,
            count,
        )
        .map_err(|_| invalid())?;
        match file.read_page(&pages[page as usize - 1], page, &mut budget, job) {
            Ok(raw) => {
                let injection_flags = scan_untrusted_text(&raw);
                let text = redact_secrets(&raw, &[]);
                doc.pages.push(PdfPageText {
                    page,
                    text,
                    injection_flags,
                });
            }
            Err(e) => doc.limitations.push(e),
        }
    }
    if requested > MAX_PAGES {
        doc.limitations.push(PdfLimitation::PageLimitReached {
            extracted: doc.pages.len() as u32,
            total_estimate: doc.page_count,
        })
    }
    Ok(())
}
