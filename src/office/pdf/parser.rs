//! Pure-Rust PDF object, cross-reference (`xref` table + PDF 1.5+ `/Type /XRef`
//! stream + `/Type /ObjStm` compressed object stream), metadata, and page-tree parser.

use crate::office::capability::{FormatKind, PackageLimits};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::pdf::encoding::decode_pdf_text_string;
use crate::office::pdf::flate::{
    FlatePredictorParams, StreamDecodeLimits, decode_ascii_hex, decode_ascii85, decode_flate,
    hex_nibble,
};
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound on indirect-reference dereference recursion.
const MAX_REF_DEPTH: usize = 48;
/// Upper bound on PDF container nesting (arrays/dicts).
const MAX_PARSE_DEPTH: usize = 64;
/// Upper bound on `/Prev` incremental update chains.
const MAX_XREF_CHAIN: usize = 64;
/// Upper bound on pages collected from a single PDF.
const MAX_PAGES: usize = 10_000;

/// Core PDF object value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PdfObj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<PdfObj>),
    Dict(BTreeMap<String, PdfObj>),
    Stream {
        dict: BTreeMap<String, PdfObj>,
        data: Vec<u8>,
    },
    Ref(u32, u16),
}

impl PdfObj {
    pub(crate) fn as_dict(&self) -> Option<&BTreeMap<String, PdfObj>> {
        match self {
            Self::Dict(d) | Self::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    pub(crate) fn as_array(&self) -> Option<&[PdfObj]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    pub(crate) fn as_name(&self) -> Option<&str> {
        match self {
            Self::Name(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(n) => Some(*n as f64),
            Self::Real(f) => Some(*f),
            _ => None,
        }
    }

    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Str(s) => Some(s.as_slice()),
            _ => None,
        }
    }

    pub(crate) fn as_ref(&self) -> Option<(u32, u16)> {
        match self {
            Self::Ref(n, g) => Some((*n, *g)),
            _ => None,
        }
    }
}

/// Cross-reference entry location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum XrefEntry {
    Free,
    InUse { offset: usize, generation: u16 },
    Compressed { objstm_num: u32, index: usize },
}

/// How the latest cross-reference section in the PDF is formatted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum XrefFormat {
    ClassicTable,
    XrefStream,
}

/// Result of decoding a PDF stream object.
#[derive(Clone, Debug)]
pub(crate) struct DecodedStream {
    pub bytes: Vec<u8>,
    pub unsupported_filter: Option<String>,
}

/// Collected leaf page entry from the PDF `/Pages` tree.
#[derive(Clone, Debug)]
pub(crate) struct PdfPageNode {
    pub obj_id: (u32, u16),
    pub dict: BTreeMap<String, PdfObj>,
    pub media_box: Option<[f64; 4]>,
    pub crop_box: Option<[f64; 4]>,
    pub rotate: i64,
    pub resources: Option<PdfObj>,
}

/// Parsed PDF document with lazy indirect-object and object-stream resolution.
pub(crate) struct PdfDocument<'a> {
    pub bytes: &'a [u8],
    pub header_offset: usize,
    pub startxref: usize,
    pub xref_format: XrefFormat,
    pub xref: BTreeMap<u32, XrefEntry>,
    pub trailer: BTreeMap<String, PdfObj>,
    pub limits: PackageLimits,
    object_cache: BTreeMap<u32, PdfObj>,
    objstm_cache: BTreeMap<u32, BTreeMap<u32, PdfObj>>,
    total_decompressed_bytes: u64,
}

impl<'a> PdfDocument<'a> {
    /// Parse header, cross-reference chain, and trailer, enforcing encryption
    /// and resource guards before any page decoding occurs.
    pub(crate) fn parse(bytes: &'a [u8], limits: PackageLimits) -> OfficeResult<Self> {
        let (header_offset, _version) = locate_pdf_header(bytes)?;
        let startxref_rel = find_startxref(bytes)?;
        let startxref = header_offset
            .checked_add(startxref_rel)
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "startxref offset overflow"))?;
        if startxref >= bytes.len() {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                format!(
                    "startxref offset {startxref} is past end of file ({})",
                    bytes.len()
                ),
            ));
        }

        let mut doc = Self {
            bytes,
            header_offset,
            startxref,
            xref_format: XrefFormat::ClassicTable,
            xref: BTreeMap::new(),
            trailer: BTreeMap::new(),
            limits,
            object_cache: BTreeMap::new(),
            objstm_cache: BTreeMap::new(),
            total_decompressed_bytes: 0,
        };

        doc.load_xref_chain(startxref_rel)?;
        Ok(doc)
    }

    /// True if the trailer declares an `/Encrypt` entry.
    pub(crate) fn is_encrypted(&self) -> bool {
        matches!(self.trailer.get("Encrypt"), Some(obj) if !matches!(obj, PdfObj::Null))
    }

    /// Maximum object number present in the xref table or `/Size`.
    pub(crate) fn next_object_number(&self) -> u32 {
        let size = self
            .trailer
            .get("Size")
            .and_then(PdfObj::as_int)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1);
        let max_xref = self
            .xref
            .keys()
            .next_back()
            .map_or(0, |&k| k.saturating_add(1));
        size.max(max_xref).max(1)
    }

    /// Detect whether the PDF contains digital signature fields or permissions.
    pub(crate) fn has_digital_signature(&mut self) -> OfficeResult<bool> {
        let root_ref = match self.trailer.get("Root").cloned() {
            Some(r) => r,
            None => return Ok(false),
        };
        let Some(root_obj) = self.resolve(&root_ref)? else {
            return Ok(false);
        };
        let Some(root_dict) = root_obj.as_dict() else {
            return Ok(false);
        };
        if let Some(perms_obj) = root_dict.get("Perms").cloned()
            && let Some(resolved) = self.resolve(&perms_obj)?
            && let Some(perms) = resolved.as_dict()
            && (perms.contains_key("DocMDP") || perms.contains_key("UR3"))
        {
            return Ok(true);
        }
        if let Some(acro_obj) = root_dict.get("AcroForm").cloned()
            && let Some(resolved) = self.resolve(&acro_obj)?
            && let Some(acro) = resolved.as_dict()
        {
            if let Some(flags) = acro.get("SigFlags").and_then(PdfObj::as_int)
                && (flags & 1) != 0
            {
                return Ok(true);
            }
            if let Some(fields_obj) = acro.get("Fields").cloned()
                && let Some(fields_resolved) = self.resolve(&fields_obj)?
                && let Some(fields) = fields_resolved.as_array()
            {
                for field_ref in fields.iter().take(256) {
                    if let Some(field) = self.resolve(field_ref)?
                        && let Some(fd) = field.as_dict()
                    {
                        if fd.get("FT").and_then(PdfObj::as_name) == Some("Sig") {
                            return Ok(true);
                        }
                        if let Some(v_obj) = fd.get("V").cloned()
                            && let Some(v_res) = self.resolve(&v_obj)?
                            && let Some(vd) = v_res.as_dict()
                            && (vd.get("Type").and_then(PdfObj::as_name) == Some("Sig")
                                || vd.contains_key("ByteRange"))
                        {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    fn load_xref_chain(&mut self, initial_rel_offset: usize) -> OfficeResult<()> {
        let mut queue = vec![(initial_rel_offset, true)];
        let mut visited = BTreeSet::new();
        let mut steps = 0usize;

        while let Some((rel_offset, is_primary)) = queue.pop() {
            if !visited.insert(rel_offset) {
                continue;
            }
            steps += 1;
            if steps > MAX_XREF_CHAIN {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Pdf),
                    "PDF cross-reference /Prev chain exceeds maximum depth",
                ));
            }
            let abs = self.header_offset.checked_add(rel_offset).ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "PDF xref offset overflow")
            })?;
            if abs >= self.bytes.len() {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "PDF xref offset out of bounds",
                ));
            }

            let mut cur = Cursor::new(self.bytes, abs);
            cur.skip_ws_and_comments();
            if cur.starts_with(b"xref")
                && cur
                    .peek_at(4)
                    .is_none_or(|b| b.is_ascii_whitespace() || b == b'%')
            {
                if is_primary {
                    self.xref_format = XrefFormat::ClassicTable;
                }
                let trailer_dict = self.parse_classic_xref(&mut cur)?;
                self.merge_trailer(&trailer_dict, &mut queue)?;
            } else {
                if is_primary {
                    self.xref_format = XrefFormat::XrefStream;
                }
                let stream_dict = self.parse_xref_stream(&mut cur)?;
                self.merge_trailer(&stream_dict, &mut queue)?;
            }
        }
        Ok(())
    }

    fn merge_trailer(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        queue: &mut Vec<(usize, bool)>,
    ) -> OfficeResult<()> {
        // Newer trailer keys win over older `/Prev` trailers.
        for (k, v) in dict {
            self.trailer.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if let Some(prev) = dict.get("Prev").and_then(PdfObj::as_int)
            && prev >= 0
        {
            queue.push((prev as usize, false));
        }
        if let Some(xref_stm) = dict.get("XRefStm").and_then(PdfObj::as_int)
            && xref_stm >= 0
        {
            queue.push((xref_stm as usize, false));
        }
        Ok(())
    }

    fn parse_classic_xref(
        &mut self,
        cur: &mut Cursor<'a>,
    ) -> OfficeResult<BTreeMap<String, PdfObj>> {
        cur.advance(4); // "xref"
        cur.skip_ws_and_comments();

        loop {
            cur.skip_ws_and_comments();
            if cur.starts_with(b"trailer")
                && cur
                    .peek_at(7)
                    .is_none_or(|b| b.is_ascii_whitespace() || b == b'<' || b == b'%')
            {
                cur.advance(7);
                cur.skip_ws_and_comments();
                let trailer = parse_object(cur, 0)?;
                return trailer.as_dict().cloned().ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pdf, "PDF trailer is not a dictionary")
                });
            }
            let first = cur.read_u32_decimal().ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "Invalid PDF xref subsection start")
            })?;
            cur.skip_ws_and_comments();
            let count = cur.read_u32_decimal().ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "Invalid PDF xref subsection count")
            })?;
            if count > 500_000 {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Pdf),
                    "PDF xref subsection declares excessive object count",
                ));
            }
            for idx in 0..count {
                cur.skip_ws_and_comments();
                let offset = cur.read_usize_decimal().ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pdf, "Malformed PDF xref entry offset")
                })?;
                cur.skip_ws_and_comments();
                let generation = cur.read_u32_decimal().ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pdf, "Malformed PDF xref entry generation")
                })? as u16;
                cur.skip_ws_and_comments();
                let flag = cur.read_byte().ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pdf, "Truncated PDF xref entry flag")
                })?;
                let obj_num = first.saturating_add(idx);
                let entry = match flag {
                    b'n' => XrefEntry::InUse { offset, generation },
                    b'f' => XrefEntry::Free,
                    _ => {
                        return Err(OfficeError::malformed(
                            FormatKind::Pdf,
                            "Invalid PDF xref entry flag (expected 'n' or 'f')",
                        ));
                    }
                };
                self.xref.entry(obj_num).or_insert(entry);
            }
        }
    }

    fn parse_xref_stream(
        &mut self,
        cur: &mut Cursor<'a>,
    ) -> OfficeResult<BTreeMap<String, PdfObj>> {
        let (_obj_num, _gen, obj) = parse_indirect_object(cur)?;
        let (dict, raw_data) = match obj {
            PdfObj::Stream { dict, data } => (dict, data),
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Expected PDF /Type /XRef stream object at startxref",
                ));
            }
        };
        if dict.get("Type").and_then(PdfObj::as_name) != Some("XRef") {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Object at startxref is neither an xref table nor a /Type /XRef stream",
            ));
        }

        let decoded = self.decode_stream_raw(&dict, &raw_data)?;
        if let Some(filter) = decoded.unsupported_filter {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                format!("Unsupported filter /{filter} on PDF XRef stream"),
            ));
        }

        let w_arr = dict
            .get("W")
            .and_then(PdfObj::as_array)
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "XRef stream missing /W"))?;
        if w_arr.len() != 3 {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "XRef stream /W must have 3 integer entries",
            ));
        }
        let w = [
            w_arr[0].as_int().unwrap_or(-1),
            w_arr[1].as_int().unwrap_or(-1),
            w_arr[2].as_int().unwrap_or(-1),
        ];
        if w.iter().any(|&v| !(0..=8).contains(&v)) {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "XRef stream /W field width out of bounds",
            ));
        }
        let w0 = w[0] as usize;
        let w1 = w[1] as usize;
        let w2 = w[2] as usize;
        let row_len = w0 + w1 + w2;
        if row_len == 0 {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "XRef stream /W row width cannot be zero",
            ));
        }

        let size = dict
            .get("Size")
            .and_then(PdfObj::as_int)
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "XRef stream missing /Size"))?;
        if size < 0 {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "XRef stream /Size cannot be negative",
            ));
        }

        let mut sections: Vec<(u32, u32)> = Vec::new();
        if let Some(index_arr) = dict.get("Index").and_then(PdfObj::as_array) {
            if !index_arr.len().is_multiple_of(2) {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "XRef stream /Index must have an even number of integers",
                ));
            }
            for pair in index_arr.as_chunks::<2>().0 {
                let start = pair[0].as_int().unwrap_or(-1);
                let count = pair[1].as_int().unwrap_or(-1);
                if start < 0 || count < 0 {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "Negative entry in XRef stream /Index",
                    ));
                }
                sections.push((start as u32, count as u32));
            }
        } else {
            sections.push((0, size as u32));
        }

        let mut pos = 0usize;
        for (start, count) in sections {
            if count > 500_000 {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Pdf),
                    "XRef stream declares excessive object count",
                ));
            }
            for i in 0..count {
                if pos + row_len > decoded.bytes.len() {
                    break;
                }
                let f0 = if w0 == 0 {
                    1
                } else {
                    read_be_u64(&decoded.bytes[pos..pos + w0])
                };
                let f1 = read_be_u64(&decoded.bytes[pos + w0..pos + w0 + w1]);
                let f2 = read_be_u64(&decoded.bytes[pos + w0 + w1..pos + row_len]);
                pos += row_len;

                let obj_num = start.saturating_add(i);
                let entry = match f0 {
                    0 => XrefEntry::Free,
                    1 => XrefEntry::InUse {
                        offset: f1 as usize,
                        generation: f2 as u16,
                    },
                    2 => XrefEntry::Compressed {
                        objstm_num: f1 as u32,
                        index: f2 as usize,
                    },
                    _ => continue,
                };
                self.xref.entry(obj_num).or_insert(entry);
            }
        }

        Ok(dict)
    }

    /// Resolve a `PdfObj`, dereferencing indirect `Ref` chains up to `MAX_REF_DEPTH`.
    pub(crate) fn resolve(&mut self, obj: &PdfObj) -> OfficeResult<Option<PdfObj>> {
        self.resolve_depth(obj, 0)
    }

    fn resolve_depth(&mut self, obj: &PdfObj, depth: usize) -> OfficeResult<Option<PdfObj>> {
        if depth > MAX_REF_DEPTH {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "PDF indirect reference cycle or excessive nesting depth",
            ));
        }
        match obj {
            PdfObj::Ref(num, _gen) => match self.get_object(*num)? {
                Some(inner) => self.resolve_depth(&inner, depth + 1),
                None => Ok(None),
            },
            other => Ok(Some(other.clone())),
        }
    }

    /// Load indirect object `obj_num` (from cache, file offset, or `/Type /ObjStm`).
    pub(crate) fn get_object(&mut self, obj_num: u32) -> OfficeResult<Option<PdfObj>> {
        if let Some(cached) = self.object_cache.get(&obj_num) {
            return Ok(Some(cached.clone()));
        }
        let Some(&entry) = self.xref.get(&obj_num) else {
            return Ok(None);
        };
        match entry {
            XrefEntry::Free => Ok(None),
            XrefEntry::InUse { offset, .. } => {
                let abs = self.header_offset.checked_add(offset).ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pdf, "PDF object offset overflow")
                })?;
                if abs >= self.bytes.len() {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        format!("PDF object {obj_num} offset {abs} out of bounds"),
                    ));
                }
                let mut cur = Cursor::new(self.bytes, abs);
                let (_num, _gen, parsed) = parse_indirect_object(&mut cur)?;
                self.object_cache.insert(obj_num, parsed.clone());
                Ok(Some(parsed))
            }
            XrefEntry::Compressed { objstm_num, .. } => {
                if !self.objstm_cache.contains_key(&objstm_num) {
                    let parsed_map = self.load_objstm(objstm_num)?;
                    self.objstm_cache.insert(objstm_num, parsed_map);
                }
                Ok(self
                    .objstm_cache
                    .get(&objstm_num)
                    .and_then(|m| m.get(&obj_num))
                    .cloned())
            }
        }
    }

    fn load_objstm(&mut self, objstm_num: u32) -> OfficeResult<BTreeMap<u32, PdfObj>> {
        let Some(XrefEntry::InUse { offset, .. }) = self.xref.get(&objstm_num).copied() else {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                format!("Object stream {objstm_num} is missing or nested"),
            ));
        };
        let abs = self.header_offset.checked_add(offset).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Pdf, "Object stream offset overflow")
        })?;
        let mut cur = Cursor::new(self.bytes, abs);
        let (_, _, obj) = parse_indirect_object(&mut cur)?;
        let (dict, raw_data) = match obj {
            PdfObj::Stream { dict, data } => (dict, data),
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    format!("Object {objstm_num} referenced as ObjStm is not a stream"),
                ));
            }
        };
        let n = dict
            .get("N")
            .and_then(PdfObj::as_int)
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "ObjStm missing /N"))?;
        let first = dict
            .get("First")
            .and_then(PdfObj::as_int)
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "ObjStm missing /First"))?;
        if n < 0 || first < 0 || n > 100_000 {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Invalid /N or /First in ObjStm",
            ));
        }
        let decoded = self.decode_stream_raw(&dict, &raw_data)?;
        if let Some(filter) = decoded.unsupported_filter {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                format!("Unsupported filter /{filter} on PDF object stream"),
            ));
        }

        let mut hdr_cur = Cursor::new(&decoded.bytes, 0);
        let mut pairs = Vec::with_capacity(n as usize);
        for _ in 0..n {
            hdr_cur.skip_ws_and_comments();
            let id = hdr_cur.read_u32_decimal().ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "Malformed ObjStm object number")
            })?;
            hdr_cur.skip_ws_and_comments();
            let rel = hdr_cur.read_usize_decimal().ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "Malformed ObjStm object offset")
            })?;
            pairs.push((id, rel));
        }

        let first = first as usize;
        let mut map = BTreeMap::new();
        for (id, rel) in pairs {
            let start = first.saturating_add(rel);
            if start >= decoded.bytes.len() {
                continue;
            }
            let mut obj_cur = Cursor::new(&decoded.bytes, start);
            if let Ok(val) = parse_object(&mut obj_cur, 0) {
                map.insert(id, val);
            }
        }
        Ok(map)
    }

    /// Decode a PDF stream's filter pipeline while enforcing `PackageLimits`.
    pub(crate) fn decode_stream_raw(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        raw_data: &[u8],
    ) -> OfficeResult<DecodedStream> {
        let filters = self.extract_filter_names(dict)?;
        let decode_parms = self.extract_decode_parms(dict, filters.len())?;
        let limits = StreamDecodeLimits::from_package_limits(&self.limits);

        let mut current = raw_data.to_vec();
        for (idx, filter) in filters.iter().enumerate() {
            match filter.as_str() {
                "FlateDecode" | "Fl" => {
                    let params = decode_parms.get(idx).copied().flatten();
                    current = decode_flate(&current, params, limits)?;
                }
                "ASCIIHexDecode" | "AHx" => {
                    current = decode_ascii_hex(&current, limits)?;
                }
                "ASCII85Decode" | "A85" => {
                    current = decode_ascii85(&current, limits)?;
                }
                other => {
                    return Ok(DecodedStream {
                        bytes: Vec::new(),
                        unsupported_filter: Some(other.to_owned()),
                    });
                }
            }
            self.total_decompressed_bytes = self
                .total_decompressed_bytes
                .saturating_add(current.len() as u64);
            if self.total_decompressed_bytes > self.limits.max_total_uncompressed_bytes {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Pdf),
                    format!(
                        "Cumulative decoded PDF stream bytes ({}) exceed limit {}",
                        self.total_decompressed_bytes, self.limits.max_total_uncompressed_bytes
                    ),
                ));
            }
        }

        Ok(DecodedStream {
            bytes: current,
            unsupported_filter: None,
        })
    }

    fn extract_filter_names(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
    ) -> OfficeResult<Vec<String>> {
        let Some(filter_obj) = dict.get("Filter").cloned() else {
            return Ok(Vec::new());
        };
        let Some(resolved) = self.resolve(&filter_obj)? else {
            return Ok(Vec::new());
        };
        match resolved {
            PdfObj::Name(n) => Ok(vec![n]),
            PdfObj::Array(arr) => {
                let mut names = Vec::with_capacity(arr.len());
                for item in arr {
                    if let Some(PdfObj::Name(n)) = self.resolve(&item)? {
                        names.push(n);
                    }
                }
                Ok(names)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn extract_decode_parms(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        count: usize,
    ) -> OfficeResult<Vec<Option<FlatePredictorParams>>> {
        let Some(parms_obj) = dict.get("DecodeParms").cloned() else {
            return Ok(vec![None; count]);
        };
        let Some(resolved) = self.resolve(&parms_obj)? else {
            return Ok(vec![None; count]);
        };
        match resolved {
            PdfObj::Dict(d) => Ok(vec![Some(parse_flate_parms(&d))]),
            PdfObj::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let parsed = match self.resolve(&item)? {
                        Some(PdfObj::Dict(d)) => Some(parse_flate_parms(&d)),
                        _ => None,
                    };
                    out.push(parsed);
                }
                Ok(out)
            }
            _ => Ok(vec![None; count]),
        }
    }

    /// Walk `/Root /Pages` tree and return all leaf pages in document order.
    pub(crate) fn collect_pages(&mut self) -> OfficeResult<Vec<PdfPageNode>> {
        let root_ref =
            self.trailer.get("Root").cloned().ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "PDF trailer missing /Root")
            })?;
        let root_obj = self
            .resolve(&root_ref)?
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "PDF /Root object not found"))?;
        let root_dict = root_obj
            .as_dict()
            .ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pdf, "PDF /Root is not a dictionary")
            })?
            .clone();
        let pages_ref = root_dict
            .get("Pages")
            .cloned()
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "PDF /Root missing /Pages"))?;

        let mut pages = Vec::new();
        let mut visited = BTreeSet::new();
        let inherited = InheritedPageProps::default();
        self.walk_page_tree(&pages_ref, inherited, &mut visited, &mut pages, 0)?;
        Ok(pages)
    }

    fn walk_page_tree(
        &mut self,
        node_ref: &PdfObj,
        inherited: InheritedPageProps,
        visited: &mut BTreeSet<u32>,
        out: &mut Vec<PdfPageNode>,
        depth: usize,
    ) -> OfficeResult<()> {
        if depth > MAX_REF_DEPTH {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "PDF /Pages tree exceeds maximum nesting depth",
            ));
        }
        let obj_id = node_ref.as_ref().unwrap_or((0, 0));
        if obj_id.0 != 0 && !visited.insert(obj_id.0) {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Cycle detected in PDF /Pages tree",
            ));
        }
        let Some(node_obj) = self.resolve(node_ref)? else {
            return Ok(());
        };
        let Some(dict) = node_obj.as_dict().cloned() else {
            return Ok(());
        };

        let mut props = inherited;
        if let Some(mb) = self.resolve_rect(dict.get("MediaBox"))? {
            props.media_box = Some(mb);
        }
        if let Some(cb) = self.resolve_rect(dict.get("CropBox"))? {
            props.crop_box = Some(cb);
        }
        if let Some(rot) = dict.get("Rotate").and_then(PdfObj::as_int) {
            props.rotate = rot;
        }
        if let Some(res) = dict.get("Resources") {
            props.resources = Some(res.clone());
        }

        let node_type = dict.get("Type").and_then(PdfObj::as_name);
        if node_type == Some("Pages") || dict.contains_key("Kids") {
            if let Some(kids_obj) = dict.get("Kids").cloned()
                && let Some(kids_res) = self.resolve(&kids_obj)?
                && let Some(kids) = kids_res.as_array()
            {
                for kid in kids {
                    if out.len() >= MAX_PAGES {
                        return Err(OfficeError::resource_limit(
                            Some(FormatKind::Pdf),
                            format!("PDF exceeds maximum page limit ({MAX_PAGES})"),
                        ));
                    }
                    self.walk_page_tree(kid, props.clone(), visited, out, depth + 1)?;
                }
            }
        } else {
            out.push(PdfPageNode {
                obj_id,
                dict,
                media_box: props.media_box,
                crop_box: props.crop_box,
                rotate: props.rotate,
                resources: props.resources,
            });
        }
        Ok(())
    }

    fn resolve_rect(&mut self, obj: Option<&PdfObj>) -> OfficeResult<Option<[f64; 4]>> {
        let Some(raw) = obj.cloned() else {
            return Ok(None);
        };
        let Some(resolved) = self.resolve(&raw)? else {
            return Ok(None);
        };
        let Some(arr) = resolved.as_array() else {
            return Ok(None);
        };
        if arr.len() != 4 {
            return Ok(None);
        }
        let mut vals = [0.0f64; 4];
        for (i, item) in arr.iter().enumerate() {
            let resolved_item = self.resolve(item)?.unwrap_or(PdfObj::Null);
            let Some(v) = resolved_item.as_f64() else {
                return Ok(None);
            };
            vals[i] = v;
        }
        Ok(Some(vals))
    }

    /// Read `/Info` dictionary string entries (decoded to UTF-8).
    pub(crate) fn read_info_dict(&mut self) -> OfficeResult<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        let Some(info_ref) = self.trailer.get("Info").cloned() else {
            return Ok(out);
        };
        let Some(info_obj) = self.resolve(&info_ref)? else {
            return Ok(out);
        };
        let Some(info_dict) = info_obj.as_dict().cloned() else {
            return Ok(out);
        };
        for (k, v) in info_dict {
            if let Some(resolved) = self.resolve(&v)?
                && let Some(bytes) = resolved.as_bytes()
            {
                let decoded = decode_pdf_text_string(bytes);
                out.insert(k, decoded);
            }
        }
        Ok(out)
    }

    /// Extract optional `/Root /Lang` and XMP `/Root /Metadata` stream hints.
    pub(crate) fn read_xmp_and_lang(&mut self) -> OfficeResult<(Option<String>, XmpMetadata)> {
        let mut lang = None;
        let mut xmp = XmpMetadata::default();
        let Some(root_ref) = self.trailer.get("Root").cloned() else {
            return Ok((lang, xmp));
        };
        let Some(root_obj) = self.resolve(&root_ref)? else {
            return Ok((lang, xmp));
        };
        let Some(root_dict) = root_obj.as_dict().cloned() else {
            return Ok((lang, xmp));
        };
        if let Some(lang_obj) = root_dict.get("Lang").cloned()
            && let Some(resolved) = self.resolve(&lang_obj)?
            && let Some(bytes) = resolved.as_bytes()
        {
            let s = decode_pdf_text_string(bytes);
            if !s.is_empty() {
                lang = Some(s);
            }
        }
        if let Some(meta_ref) = root_dict.get("Metadata").cloned()
            && let Some(PdfObj::Stream { dict, data }) = self.resolve(&meta_ref)?
            && let Ok(decoded) = self.decode_stream_raw(&dict, &data)
            && decoded.unsupported_filter.is_none()
            && let Ok(xml) = std::str::from_utf8(&decoded.bytes)
        {
            xmp = parse_xmp_xml(xml);
        }
        Ok((lang, xmp))
    }
}

#[derive(Clone, Default)]
struct InheritedPageProps {
    media_box: Option<[f64; 4]>,
    crop_box: Option<[f64; 4]>,
    rotate: i64,
    resources: Option<PdfObj>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct XmpMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub language: Option<String>,
    pub created: Option<String>,
    pub modified: Option<String>,
}

fn parse_xmp_xml(xml: &str) -> XmpMetadata {
    XmpMetadata {
        title: extract_xmp_tag(xml, "dc:title"),
        author: extract_xmp_tag(xml, "dc:creator"),
        description: extract_xmp_tag(xml, "dc:description"),
        language: extract_xmp_tag(xml, "dc:language"),
        created: extract_xmp_tag(xml, "xmp:CreateDate"),
        modified: extract_xmp_tag(xml, "xmp:ModifyDate"),
    }
}

fn extract_xmp_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start_idx = xml.find(&open)?;
    let after_open = &xml[start_idx + open.len()..];
    let gt = after_open.find('>')?;
    let body_start = &after_open[gt + 1..];
    let end_idx = body_start.find(&close)?;
    let inner = &body_start[..end_idx];

    // Unwrap `<rdf:li ...>value</rdf:li>` when present inside `<rdf:Alt>`/`<rdf:Seq>`.
    let raw_val = if let Some(li_pos) = inner.find("<rdf:li") {
        let li_rest = &inner[li_pos + 7..];
        let li_gt = li_rest.find('>')?;
        let li_body = &li_rest[li_gt + 1..];
        let li_end = li_body.find("</rdf:li>")?;
        li_body[..li_end].trim()
    } else {
        inner.trim()
    };

    if raw_val.is_empty() {
        None
    } else {
        Some(unescape_xml_entities(raw_val))
    }
}

fn unescape_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let replaced = match entity {
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" => Some("'".to_owned()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(rep) = replaced {
                out.push_str(&rep);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn parse_flate_parms(d: &BTreeMap<String, PdfObj>) -> FlatePredictorParams {
    FlatePredictorParams {
        predictor: d
            .get("Predictor")
            .and_then(PdfObj::as_int)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1),
        colors: d
            .get("Colors")
            .and_then(PdfObj::as_int)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1),
        bits_per_component: d
            .get("BitsPerComponent")
            .and_then(PdfObj::as_int)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(8),
        columns: d
            .get("Columns")
            .and_then(PdfObj::as_int)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1),
    }
}

fn locate_pdf_header(bytes: &[u8]) -> OfficeResult<(usize, String)> {
    let search_len = bytes.len().min(1024);
    let head = &bytes[..search_len];
    let pos = head
        .windows(5)
        .position(|w| w == b"%PDF-")
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "Missing %PDF- header"))?;
    let ver_start = pos + 5;
    let ver_end = bytes[ver_start..]
        .iter()
        .position(|&b| matches!(b, b'\r' | b'\n' | b' '))
        .map_or(bytes.len(), |n| ver_start + n)
        .min(ver_start + 8);
    let version = String::from_utf8_lossy(&bytes[ver_start..ver_end]).into_owned();
    if version.is_empty() || !version.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Invalid %PDF- version header",
        ));
    }
    Ok((pos, version))
}

fn find_startxref(bytes: &[u8]) -> OfficeResult<usize> {
    let tail_start = bytes.len().saturating_sub(4096);
    let tail = &bytes[tail_start..];
    let rel_pos = tail
        .windows(9)
        .rposition(|w| w == b"startxref")
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "Missing startxref marker"))?;
    let mut cur = Cursor::new(bytes, tail_start + rel_pos + 9);
    cur.skip_ws_and_comments();
    cur.read_usize_decimal().ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Pdf,
            "Missing numeric byte offset after startxref",
        )
    })
}

fn read_be_u64(bytes: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in bytes {
        v = (v << 8) | u64::from(b);
    }
    v
}

/// Low-level byte cursor for PDF syntax tokenization.
pub(crate) struct Cursor<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    pub(crate) fn peek_at(&self, offset: usize) -> Option<u8> {
        self.data.get(self.pos.checked_add(offset)?).copied()
    }

    pub(crate) fn starts_with(&self, prefix: &[u8]) -> bool {
        self.data
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(prefix))
    }

    pub(crate) fn advance(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.data.len());
    }

    pub(crate) fn read_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    pub(crate) fn skip_ws_and_comments(&mut self) {
        while let Some(b) = self.peek() {
            if is_pdf_ws(b) {
                self.pos += 1;
            } else if b == b'%' {
                while let Some(c) = self.peek() {
                    self.pos += 1;
                    if c == b'\n' || c == b'\r' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    pub(crate) fn read_u32_decimal(&mut self) -> Option<u32> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.data[start..self.pos])
            .ok()?
            .parse()
            .ok()
    }

    pub(crate) fn read_usize_decimal(&mut self) -> Option<usize> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.data[start..self.pos])
            .ok()?
            .parse()
            .ok()
    }
}

pub(crate) fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | 0x09 | 0x0a | 0x0c | 0x0d | 0x20)
}

pub(crate) fn is_pdf_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

pub(crate) fn parse_indirect_object(cur: &mut Cursor<'_>) -> OfficeResult<(u32, u16, PdfObj)> {
    cur.skip_ws_and_comments();
    let obj_num = cur.read_u32_decimal().ok_or_else(|| {
        OfficeError::malformed(FormatKind::Pdf, "Expected object number in indirect object")
    })?;
    cur.skip_ws_and_comments();
    let gen_num = cur.read_u32_decimal().ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Pdf,
            "Expected generation number in indirect object",
        )
    })? as u16;
    cur.skip_ws_and_comments();
    if !cur.starts_with(b"obj")
        || cur
            .peek_at(3)
            .is_some_and(|b| !is_pdf_ws(b) && !is_pdf_delimiter(b))
    {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            format!("Expected 'obj' keyword for indirect object {obj_num} {gen_num}"),
        ));
    }
    cur.advance(3);
    let obj = parse_object(cur, 0)?;

    // Check for `stream ... endstream` immediately following a dictionary.
    if let PdfObj::Dict(dict) = obj {
        let saved = cur.pos;
        cur.skip_ws_and_comments();
        if cur.starts_with(b"stream") && cur.peek_at(6).is_some_and(|b| b == b'\n' || b == b'\r') {
            cur.advance(6);
            // Skip exact single EOL (`\r\n` or `\n` or `\r`).
            if cur.peek() == Some(b'\r') {
                cur.advance(1);
                if cur.peek() == Some(b'\n') {
                    cur.advance(1);
                }
            } else if cur.peek() == Some(b'\n') {
                cur.advance(1);
            }
            let stream_start = cur.pos;
            let data = extract_stream_slice(cur, &dict, stream_start)?;
            return Ok((obj_num, gen_num, PdfObj::Stream { dict, data }));
        }
        cur.pos = saved;
        return Ok((obj_num, gen_num, PdfObj::Dict(dict)));
    }

    Ok((obj_num, gen_num, obj))
}

fn extract_stream_slice(
    cur: &mut Cursor<'_>,
    dict: &BTreeMap<String, PdfObj>,
    start: usize,
) -> OfficeResult<Vec<u8>> {
    // Prefer direct integer `/Length` when valid and followed by `endstream`.
    if let Some(len) = dict.get("Length").and_then(PdfObj::as_int)
        && len >= 0
    {
        let len = len as usize;
        if let Some(end) = start.checked_add(len)
            && end <= cur.data.len()
        {
            let mut probe = Cursor::new(cur.data, end);
            probe.skip_ws_and_comments();
            if probe.starts_with(b"endstream") {
                cur.pos = probe.pos + 9;
                return Ok(cur.data[start..end].to_vec());
            }
        }
    }

    // Fallback: scan for `endstream` (handles indirect `/Length N 0 R`).
    let rest = &cur.data[start..];
    let rel_end = rest
        .windows(9)
        .position(|w| w == b"endstream")
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "Unterminated PDF stream"))?;
    let mut end = start + rel_end;
    // Trim one optional EOL preceding `endstream`.
    if end > start && cur.data[end - 1] == b'\n' {
        end -= 1;
        if end > start && cur.data[end - 1] == b'\r' {
            end -= 1;
        }
    } else if end > start && cur.data[end - 1] == b'\r' {
        end -= 1;
    }
    cur.pos = start + rel_end + 9;
    Ok(cur.data[start..end].to_vec())
}

pub(crate) fn parse_object(cur: &mut Cursor<'_>, depth: usize) -> OfficeResult<PdfObj> {
    if depth > MAX_PARSE_DEPTH {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "PDF object nesting exceeds maximum depth",
        ));
    }
    cur.skip_ws_and_comments();
    let b = cur.peek().ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Pdf,
            "Unexpected end of PDF input while parsing object",
        )
    })?;
    match b {
        b'(' => Ok(PdfObj::Str(parse_literal_string(cur)?)),
        b'<' => {
            if cur.peek_at(1) == Some(b'<') {
                parse_dict(cur, depth + 1)
            } else {
                Ok(PdfObj::Str(parse_hex_string(cur)?))
            }
        }
        b'[' => parse_array(cur, depth + 1),
        b'/' => Ok(PdfObj::Name(parse_name(cur)?)),
        b't' if cur.starts_with(b"true") && is_token_end(cur.peek_at(4)) => {
            cur.advance(4);
            Ok(PdfObj::Bool(true))
        }
        b'f' if cur.starts_with(b"false") && is_token_end(cur.peek_at(5)) => {
            cur.advance(5);
            Ok(PdfObj::Bool(false))
        }
        b'n' if cur.starts_with(b"null") && is_token_end(cur.peek_at(4)) => {
            cur.advance(4);
            Ok(PdfObj::Null)
        }
        b'+' | b'-' | b'.' | b'0'..=b'9' => parse_number_or_ref(cur),
        _ => Err(OfficeError::malformed(
            FormatKind::Pdf,
            format!("Unexpected byte 0x{b:02x} while parsing PDF object"),
        )),
    }
}

fn is_token_end(b: Option<u8>) -> bool {
    b.is_none_or(|c| is_pdf_ws(c) || is_pdf_delimiter(c))
}

fn parse_dict(cur: &mut Cursor<'_>, depth: usize) -> OfficeResult<PdfObj> {
    cur.advance(2); // "<<"
    let mut dict = BTreeMap::new();
    loop {
        cur.skip_ws_and_comments();
        if cur.starts_with(b">>") {
            cur.advance(2);
            return Ok(PdfObj::Dict(dict));
        }
        if cur.peek() != Some(b'/') {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Expected /Name key inside PDF dictionary",
            ));
        }
        let key = parse_name(cur)?;
        let val = parse_object(cur, depth)?;
        dict.insert(key, val);
    }
}

fn parse_array(cur: &mut Cursor<'_>, depth: usize) -> OfficeResult<PdfObj> {
    cur.advance(1); // "["
    let mut items = Vec::new();
    loop {
        cur.skip_ws_and_comments();
        if cur.peek() == Some(b']') {
            cur.advance(1);
            return Ok(PdfObj::Array(items));
        }
        items.push(parse_object(cur, depth)?);
    }
}

pub(crate) fn parse_name(cur: &mut Cursor<'_>) -> OfficeResult<String> {
    cur.advance(1); // "/"
    let mut raw = Vec::new();
    while let Some(b) = cur.peek() {
        if is_pdf_ws(b) || is_pdf_delimiter(b) {
            break;
        }
        if b == b'#'
            && let (Some(h1), Some(h2)) = (
                cur.peek_at(1).and_then(hex_nibble),
                cur.peek_at(2).and_then(hex_nibble),
            )
        {
            raw.push((h1 << 4) | h2);
            cur.advance(3);
            continue;
        }
        raw.push(b);
        cur.advance(1);
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

pub(crate) fn parse_literal_string(cur: &mut Cursor<'_>) -> OfficeResult<Vec<u8>> {
    cur.advance(1); // "("
    let mut out = Vec::new();
    let mut paren_depth = 1usize;
    while let Some(b) = cur.read_byte() {
        match b {
            b'(' => {
                paren_depth += 1;
                out.push(b'(');
            }
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    return Ok(out);
                }
                out.push(b')');
            }
            b'\\' => {
                let Some(esc) = cur.read_byte() else {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "Unterminated escape in PDF literal string",
                    ));
                };
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'(' => out.push(b'('),
                    b')' => out.push(b')'),
                    b'\\' => out.push(b'\\'),
                    b'\r' => {
                        if cur.peek() == Some(b'\n') {
                            cur.advance(1);
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val = esc - b'0';
                        for _ in 0..2 {
                            if let Some(d) = cur.peek()
                                && (b'0'..=b'7').contains(&d)
                            {
                                val = val.wrapping_mul(8).wrapping_add(d - b'0');
                                cur.advance(1);
                            } else {
                                break;
                            }
                        }
                        out.push(val);
                    }
                    other => out.push(other),
                }
            }
            b'\r' => {
                // ISO 32000-1 §7.3.4.2 normalizes bare CR and CRLF inside literal strings to LF.
                if cur.peek() == Some(b'\n') {
                    cur.advance(1);
                }
                out.push(b'\n');
            }
            other => out.push(other),
        }
    }
    Err(OfficeError::malformed(
        FormatKind::Pdf,
        "Unterminated PDF literal string",
    ))
}

pub(crate) fn parse_hex_string(cur: &mut Cursor<'_>) -> OfficeResult<Vec<u8>> {
    cur.advance(1); // "<"
    let mut out = Vec::new();
    let mut hi: Option<u8> = None;
    while let Some(b) = cur.read_byte() {
        if b == b'>' {
            if let Some(h) = hi {
                out.push(h << 4);
            }
            return Ok(out);
        }
        if is_pdf_ws(b) {
            continue;
        }
        let n = hex_nibble(b).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Pdf, "Invalid hex digit in PDF hex string")
        })?;
        match hi {
            None => hi = Some(n),
            Some(h) => {
                out.push((h << 4) | n);
                hi = None;
            }
        }
    }
    Err(OfficeError::malformed(
        FormatKind::Pdf,
        "Unterminated PDF hex string",
    ))
}

fn parse_number_or_ref(cur: &mut Cursor<'_>) -> OfficeResult<PdfObj> {
    let first_start = cur.pos;
    let first_num = parse_number_token(cur)?;
    if let PdfObj::Int(n) = first_num
        && n >= 0
    {
        let saved = cur.pos;
        cur.skip_ws_and_comments();
        if let Some(gen_num) = cur.read_u32_decimal() {
            cur.skip_ws_and_comments();
            if cur.peek() == Some(b'R') && is_token_end(cur.peek_at(1)) {
                cur.advance(1);
                if let (Ok(obj_u32), Ok(gen_u16)) = (u32::try_from(n), u16::try_from(gen_num)) {
                    return Ok(PdfObj::Ref(obj_u32, gen_u16));
                }
            }
        }
        cur.pos = saved;
    }
    let _ = first_start;
    Ok(first_num)
}

pub(crate) fn parse_number_token(cur: &mut Cursor<'_>) -> OfficeResult<PdfObj> {
    let start = cur.pos;
    let mut has_dot = false;
    if matches!(cur.peek(), Some(b'+' | b'-')) {
        cur.advance(1);
    }
    while let Some(b) = cur.peek() {
        if b.is_ascii_digit() {
            cur.advance(1);
        } else if b == b'.' && !has_dot {
            has_dot = true;
            cur.advance(1);
        } else {
            break;
        }
    }
    let raw = std::str::from_utf8(&cur.data[start..cur.pos])
        .map_err(|_| OfficeError::malformed(FormatKind::Pdf, "Non-ASCII numeric token"))?;
    if has_dot {
        let f: f64 = raw.parse().map_err(|_| {
            OfficeError::malformed(FormatKind::Pdf, format!("Invalid PDF real '{raw}'"))
        })?;
        Ok(PdfObj::Real(f))
    } else {
        let n: i64 = raw.parse().map_err(|_| {
            OfficeError::malformed(FormatKind::Pdf, format!("Invalid PDF integer '{raw}'"))
        })?;
        Ok(PdfObj::Int(n))
    }
}

/// Serialize a `PdfObj` back into valid PDF syntax (used for lossless incremental updates).
pub(crate) fn serialize_pdf_obj(obj: &PdfObj, out: &mut Vec<u8>) {
    match obj {
        PdfObj::Null => out.extend_from_slice(b"null"),
        PdfObj::Bool(true) => out.extend_from_slice(b"true"),
        PdfObj::Bool(false) => out.extend_from_slice(b"false"),
        PdfObj::Int(n) => out.extend_from_slice(n.to_string().as_bytes()),
        PdfObj::Real(f) => {
            if f.fract() == 0.0 && f.abs() < 1e15 {
                out.extend_from_slice(format!("{f:.1}").as_bytes());
            } else {
                out.extend_from_slice(f.to_string().as_bytes());
            }
        }
        PdfObj::Name(name) => {
            out.push(b'/');
            for b in name.as_bytes() {
                if *b < 0x21 || *b > 0x7e || is_pdf_delimiter(*b) || *b == b'#' {
                    out.extend_from_slice(format!("#{b:02X}").as_bytes());
                } else {
                    out.push(*b);
                }
            }
        }
        PdfObj::Str(bytes) => {
            if bytes
                .iter()
                .all(|&b| (0x20..=0x7e).contains(&b) || matches!(b, b'\n' | b'\r' | b'\t'))
            {
                out.push(b'(');
                for &b in bytes {
                    match b {
                        b'(' => out.extend_from_slice(b"\\("),
                        b')' => out.extend_from_slice(b"\\)"),
                        b'\\' => out.extend_from_slice(b"\\\\"),
                        b'\n' => out.extend_from_slice(b"\\n"),
                        b'\r' => out.extend_from_slice(b"\\r"),
                        b'\t' => out.extend_from_slice(b"\\t"),
                        _ => out.push(b),
                    }
                }
                out.push(b')');
            } else {
                out.push(b'<');
                for &b in bytes {
                    out.extend_from_slice(format!("{b:02X}").as_bytes());
                }
                out.push(b'>');
            }
        }
        PdfObj::Array(arr) => {
            out.push(b'[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                serialize_pdf_obj(item, out);
            }
            out.push(b']');
        }
        PdfObj::Dict(dict) | PdfObj::Stream { dict, .. } => {
            out.extend_from_slice(b"<<");
            for (k, v) in dict {
                out.push(b' ');
                serialize_pdf_obj(&PdfObj::Name(k.clone()), out);
                out.push(b' ');
                serialize_pdf_obj(v, out);
            }
            out.extend_from_slice(b" >>");
        }
        PdfObj::Ref(n, g) => {
            out.extend_from_slice(format!("{n} {g} R").as_bytes());
        }
    }
}
