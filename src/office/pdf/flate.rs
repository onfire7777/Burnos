//! Pure-Rust, zero-dependency stream decoders for PDF (`FlateDecode`,
//! `ASCIIHexDecode`, `ASCII85Decode`) plus PNG/TIFF predictors.
//!
//! Enforces [`PackageLimits`] *during* decompression so crafted decompression
//! bombs fail cleanly with [`ErrorCode::ResourceLimit`] before allocating
//! unbounded output buffers.

use crate::office::capability::{FormatKind, PackageLimits};
use crate::office::error::{OfficeError, OfficeResult};

/// Parameters controlling bounded PDF stream decompression.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamDecodeLimits {
    pub max_output_bytes: usize,
    pub max_compression_ratio: u32,
    pub ratio_floor_bytes: usize,
}

impl StreamDecodeLimits {
    pub(crate) fn from_package_limits(limits: &PackageLimits) -> Self {
        Self {
            max_output_bytes: limits.max_part_bytes.min(usize::MAX as u64) as usize,
            max_compression_ratio: limits.max_compression_ratio,
            ratio_floor_bytes: limits.ratio_floor_bytes.min(usize::MAX as u64) as usize,
        }
    }

    pub(crate) fn check_growth(
        &self,
        compressed_len: usize,
        output_len: usize,
    ) -> OfficeResult<()> {
        if output_len > self.max_output_bytes {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Pdf),
                format!(
                    "PDF stream expands to {output_len} bytes, exceeding limit {}",
                    self.max_output_bytes
                ),
            ));
        }
        if output_len > self.ratio_floor_bytes {
            let denom = compressed_len.max(1);
            let ratio = output_len.div_ceil(denom);
            if ratio > self.max_compression_ratio as usize {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Pdf),
                    format!(
                        "PDF stream inflates {compressed_len} -> {output_len} bytes ({ratio}:1), exceeding {}:1 limit",
                        self.max_compression_ratio
                    ),
                )
                .with_suggestion("Possible PDF decompression bomb; inspect the file before retrying"));
            }
        }
        Ok(())
    }
}

/// Optional `/DecodeParms` settings for `/FlateDecode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlatePredictorParams {
    pub predictor: u32,
    pub colors: usize,
    pub bits_per_component: usize,
    pub columns: usize,
}

impl Default for FlatePredictorParams {
    fn default() -> Self {
        Self {
            predictor: 1,
            colors: 1,
            bits_per_component: 8,
            columns: 1,
        }
    }
}

/// Decode a PDF `/FlateDecode` (RFC 1950 zlib or raw RFC 1951 fallback) stream.
pub(crate) fn decode_flate(
    input: &[u8],
    params: Option<FlatePredictorParams>,
    limits: StreamDecodeLimits,
) -> OfficeResult<Vec<u8>> {
    let raw = inflate_zlib(input, limits)?;
    if let Some(p) = params
        && p.predictor > 1
    {
        apply_predictor(&raw, p, limits)
    } else {
        Ok(raw)
    }
}

/// Decode an RFC 1950 zlib stream with strict incremental output bounds.
pub(crate) fn inflate_zlib(input: &[u8], limits: StreamDecodeLimits) -> OfficeResult<Vec<u8>> {
    if input.len() < 2 {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Truncated FlateDecode zlib header",
        ));
    }
    let cmf = input[0];
    let flg = input[1];
    let cm = cmf & 0x0f;
    let cinfo = cmf >> 4;
    if cm != 8 || cinfo > 7 || !((u16::from(cmf) << 8) | u16::from(flg)).is_multiple_of(31) {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Invalid FlateDecode zlib header",
        ));
    }
    if (flg & 0x20) != 0 {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Unsupported FlateDecode preset dictionary (FDICT)",
        ));
    }
    let (out, consumed) = inflate_raw_deflate(&input[2..], input.len(), limits)?;
    let trailer = &input[2 + consumed..];
    if trailer.len() >= 4 {
        let expected = u32::from_be_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        let actual = adler32(&out);
        if expected != actual {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                format!(
                    "FlateDecode Adler-32 checksum mismatch (expected {expected:#010x}, got {actual:#010x})"
                ),
            ));
        }
    }
    Ok(out)
}

/// Decode raw RFC 1951 DEFLATE bytes. Returns `(decompressed_bytes, bytes_consumed)`.
pub(crate) fn inflate_raw_deflate(
    input: &[u8],
    compressed_len_for_ratio: usize,
    limits: StreamDecodeLimits,
) -> OfficeResult<(Vec<u8>, usize)> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::new();

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                // Stored (uncompressed) block.
                reader.align_to_byte();
                let len = reader.read_u16_le()? as usize;
                let nlen = reader.read_u16_le()? as usize;
                if (len ^ 0xffff) != nlen {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "Corrupt DEFLATE stored block length check",
                    ));
                }
                let next_len = out.len().saturating_add(len);
                limits.check_growth(compressed_len_for_ratio, next_len)?;
                let slice = reader.read_bytes(len)?;
                out.extend_from_slice(slice);
            }
            1 => {
                let (lit_tree, dist_tree) = fixed_trees()?;
                decode_huffman_block(
                    &mut reader,
                    &lit_tree,
                    &dist_tree,
                    &mut out,
                    compressed_len_for_ratio,
                    limits,
                )?;
            }
            2 => {
                let (lit_tree, dist_tree) = read_dynamic_trees(&mut reader)?;
                decode_huffman_block(
                    &mut reader,
                    &lit_tree,
                    &dist_tree,
                    &mut out,
                    compressed_len_for_ratio,
                    limits,
                )?;
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Invalid DEFLATE block type 3",
                ));
            }
        }
        if bfinal != 0 {
            break;
        }
    }

    reader.align_to_byte();
    Ok((out, reader.byte_offset()))
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u32,
    bit_count: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn ensure_bits(&mut self, n: u8) -> OfficeResult<()> {
        while self.bit_count < n {
            let Some(&b) = self.data.get(self.byte_pos) else {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Unexpected end of DEFLATE stream",
                ));
            };
            self.byte_pos += 1;
            self.bit_buf |= u32::from(b) << self.bit_count;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> OfficeResult<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure_bits(n)?;
        let mask = (1u32 << n) - 1;
        let val = self.bit_buf & mask;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn read_bit(&mut self) -> OfficeResult<u32> {
        self.ensure_bits(1)?;
        let val = self.bit_buf & 1;
        self.bit_buf >>= 1;
        self.bit_count -= 1;
        Ok(val)
    }

    fn align_to_byte(&mut self) {
        let drop = self.bit_count % 8;
        self.bit_buf >>= drop;
        self.bit_count -= drop;
        // Rewind whole unread buffered bytes back into byte_pos.
        let whole_bytes = (self.bit_count / 8) as usize;
        self.byte_pos = self.byte_pos.saturating_sub(whole_bytes);
        self.bit_buf = 0;
        self.bit_count = 0;
    }

    fn read_u16_le(&mut self) -> OfficeResult<u16> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_bytes(&mut self, len: usize) -> OfficeResult<&'a [u8]> {
        let end = self
            .byte_pos
            .checked_add(len)
            .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "DEFLATE offset overflow"))?;
        let slice = self.data.get(self.byte_pos..end).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Pdf, "Truncated DEFLATE stored block")
        })?;
        self.byte_pos = end;
        Ok(slice)
    }

    fn byte_offset(&self) -> usize {
        self.byte_pos
    }
}

const MAX_HUFF_BITS: usize = 15;

struct HuffmanTree {
    counts: [u16; MAX_HUFF_BITS + 1],
    symbols: Vec<u16>,
    max_bits: usize,
}

impl HuffmanTree {
    fn from_lengths(lengths: &[u8]) -> OfficeResult<Self> {
        let mut counts = [0u16; MAX_HUFF_BITS + 1];
        let mut max_bits = 0usize;
        for &len in lengths {
            let l = len as usize;
            if l > MAX_HUFF_BITS {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "DEFLATE Huffman code length exceeds 15 bits",
                ));
            }
            if l > 0 {
                counts[l] = counts[l].saturating_add(1);
                max_bits = max_bits.max(l);
            }
        }
        if max_bits == 0 {
            return Ok(Self {
                counts,
                symbols: Vec::new(),
                max_bits: 0,
            });
        }
        // Check Kraft inequality (reject oversubscribed trees).
        let mut left: i32 = 1;
        for &count in &counts[1..=MAX_HUFF_BITS] {
            left <<= 1;
            left -= i32::from(count);
            if left < 0 {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Oversubscribed DEFLATE Huffman tree",
                ));
            }
        }

        let mut offsets = [0usize; MAX_HUFF_BITS + 1];
        let mut total = 0usize;
        for bits in 1..=MAX_HUFF_BITS {
            offsets[bits] = total;
            total += counts[bits] as usize;
        }
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            let l = len as usize;
            if l > 0 {
                symbols[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }
        Ok(Self {
            counts,
            symbols,
            max_bits,
        })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> OfficeResult<u16> {
        if self.max_bits == 0 {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Empty DEFLATE Huffman tree",
            ));
        }
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: usize = 0;
        for bits in 1..=self.max_bits {
            code = (code << 1) | (reader.read_bit()? as i32);
            let count = i32::from(self.counts[bits]);
            if code - count < first {
                let sym_idx = index + (code - first) as usize;
                return self.symbols.get(sym_idx).copied().ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Pdf, "Invalid DEFLATE Huffman symbol")
                });
            }
            index += count as usize;
            first = (first + count) << 1;
        }
        Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Invalid DEFLATE Huffman code",
        ))
    }
}

fn fixed_trees() -> OfficeResult<(HuffmanTree, HuffmanTree)> {
    let mut lit_lengths = [0u8; 288];
    lit_lengths[..144].fill(8);
    lit_lengths[144..256].fill(9);
    lit_lengths[256..280].fill(7);
    lit_lengths[280..288].fill(8);
    let dist_lengths = [5u8; 32];
    Ok((
        HuffmanTree::from_lengths(&lit_lengths)?,
        HuffmanTree::from_lengths(&dist_lengths)?,
    ))
}

fn read_dynamic_trees(reader: &mut BitReader<'_>) -> OfficeResult<(HuffmanTree, HuffmanTree)> {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Invalid DEFLATE dynamic Huffman table counts",
        ));
    }
    let mut cl_lengths = [0u8; 19];
    for &slot in ORDER.iter().take(hclen) {
        cl_lengths[slot] = reader.read_bits(3)? as u8;
    }
    let cl_tree = HuffmanTree::from_lengths(&cl_lengths)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_tree.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths.last().ok_or_else(|| {
                    OfficeError::malformed(
                        FormatKind::Pdf,
                        "DEFLATE repeat code 16 without previous length",
                    )
                })?;
                let repeat = reader.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "DEFLATE code length repeat overflow",
                    ));
                }
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "DEFLATE zero repeat overflow",
                    ));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "DEFLATE long zero repeat overflow",
                    ));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Unexpected DEFLATE code-length symbol",
                ));
            }
        }
    }

    let lit_tree = HuffmanTree::from_lengths(&lengths[..hlit])?;
    let dist_tree = HuffmanTree::from_lengths(&lengths[hlit..])?;
    Ok((lit_tree, dist_tree))
}

fn decode_huffman_block(
    reader: &mut BitReader<'_>,
    lit_tree: &HuffmanTree,
    dist_tree: &HuffmanTree,
    out: &mut Vec<u8>,
    compressed_len: usize,
    limits: StreamDecodeLimits,
) -> OfficeResult<()> {
    const LEN_BASE: [usize; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [usize; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    loop {
        let sym = lit_tree.decode(reader)?;
        match sym {
            0..=255 => {
                limits.check_growth(compressed_len, out.len().saturating_add(1))?;
                out.push(sym as u8);
            }
            256 => return Ok(()),
            257..=285 => {
                let len_idx = (sym - 257) as usize;
                let length = LEN_BASE[len_idx] + reader.read_bits(LEN_EXTRA[len_idx])? as usize;
                let dist_sym = dist_tree.decode(reader)? as usize;
                if dist_sym >= DIST_BASE.len() {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "Invalid DEFLATE distance code",
                    ));
                }
                let distance =
                    DIST_BASE[dist_sym] + reader.read_bits(DIST_EXTRA[dist_sym])? as usize;
                if distance == 0 || distance > out.len() {
                    return Err(OfficeError::malformed(
                        FormatKind::Pdf,
                        "DEFLATE back-reference points before start of output",
                    ));
                }
                let next_len = out.len().saturating_add(length);
                limits.check_growth(compressed_len, next_len)?;
                out.reserve(length);
                for _ in 0..length {
                    let b = out[out.len() - distance];
                    out.push(b);
                }
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Invalid DEFLATE literal/length code",
                ));
            }
        }
    }
}

/// Apply PNG (10..=15) or TIFF (2) predictor unfiltering to inflated bytes.
pub(crate) fn apply_predictor(
    data: &[u8],
    params: FlatePredictorParams,
    limits: StreamDecodeLimits,
) -> OfficeResult<Vec<u8>> {
    if params.predictor <= 1 {
        return Ok(data.to_vec());
    }
    if params.colors == 0 || params.columns == 0 || params.bits_per_component == 0 {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Invalid FlateDecode predictor parameters",
        ));
    }
    let bytes_per_pixel = params
        .colors
        .checked_mul(params.bits_per_component)
        .map(|bits| bits.div_ceil(8))
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "Predictor overflow"))?
        .max(1);
    let row_bytes = params
        .columns
        .checked_mul(params.colors)
        .and_then(|v| v.checked_mul(params.bits_per_component))
        .map(|bits| bits.div_ceil(8))
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "Predictor row size overflow"))?;
    if row_bytes == 0 {
        return Ok(Vec::new());
    }

    match params.predictor {
        2 => {
            if params.bits_per_component != 8 {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Unsupported TIFF predictor bit depth",
                ));
            }
            if data.len() > limits.max_output_bytes {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Pdf),
                    "Predicted stream exceeds size limit",
                ));
            }
            let mut out = data.to_vec();
            for row in out.chunks_mut(row_bytes) {
                for i in bytes_per_pixel..row.len() {
                    row[i] = row[i].wrapping_add(row[i - bytes_per_pixel]);
                }
            }
            Ok(out)
        }
        10..=15 => {
            let stride = row_bytes
                .checked_add(1)
                .ok_or_else(|| OfficeError::malformed(FormatKind::Pdf, "PNG stride overflow"))?;
            let mut out = Vec::with_capacity(data.len());
            let mut prev_row = vec![0u8; row_bytes];
            let mut pos = 0usize;
            while pos < data.len() {
                let filter = data[pos];
                pos += 1;
                let avail = (data.len() - pos).min(row_bytes);
                let src = &data[pos..pos + avail];
                pos += avail;

                if out.len().saturating_add(avail) > limits.max_output_bytes {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Pdf),
                        "Unfiltered PDF stream exceeds size limit",
                    ));
                }

                let mut cur = vec![0u8; avail];
                for i in 0..avail {
                    let left = if i >= bytes_per_pixel {
                        cur[i - bytes_per_pixel]
                    } else {
                        0
                    };
                    let up = prev_row[i];
                    let up_left = if i >= bytes_per_pixel {
                        prev_row[i - bytes_per_pixel]
                    } else {
                        0
                    };
                    cur[i] = match filter {
                        0 => src[i],
                        1 => src[i].wrapping_add(left),
                        2 => src[i].wrapping_add(up),
                        3 => src[i].wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                        4 => src[i].wrapping_add(paeth(left, up, up_left)),
                        _ => {
                            return Err(OfficeError::malformed(
                                FormatKind::Pdf,
                                format!("Unknown PNG predictor filter byte {filter}"),
                            ));
                        }
                    };
                }
                out.extend_from_slice(&cur);
                prev_row[..avail].copy_from_slice(&cur);
                if avail < row_bytes && stride > 0 {
                    break;
                }
            }
            Ok(out)
        }
        other => Err(OfficeError::malformed(
            FormatKind::Pdf,
            format!("Unsupported FlateDecode predictor {other}"),
        )),
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// Decode a PDF `/ASCIIHexDecode` stream.
pub(crate) fn decode_ascii_hex(input: &[u8], limits: StreamDecodeLimits) -> OfficeResult<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut high: Option<u8> = None;
    for &b in input {
        if b == b'>' {
            break;
        }
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x00) {
            continue;
        }
        let nibble = hex_nibble(b).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Pdf, "Invalid hex digit in ASCIIHexDecode")
        })?;
        match high {
            None => high = Some(nibble),
            Some(hi) => {
                limits.check_growth(input.len(), out.len().saturating_add(1))?;
                out.push((hi << 4) | nibble);
                high = None;
            }
        }
    }
    if let Some(hi) = high {
        limits.check_growth(input.len(), out.len().saturating_add(1))?;
        out.push(hi << 4);
    }
    Ok(out)
}

/// Decode a PDF `/ASCII85Decode` stream.
pub(crate) fn decode_ascii85(input: &[u8], limits: StreamDecodeLimits) -> OfficeResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0usize;

    while i < input.len() {
        let b = input[i];
        i += 1;
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x00) {
            continue;
        }
        if b == b'~' {
            if input.get(i) == Some(&b'>') {
                break;
            }
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Invalid '~' in ASCII85Decode stream",
            ));
        }
        if b == b'z' {
            if count != 0 {
                return Err(OfficeError::malformed(
                    FormatKind::Pdf,
                    "Unexpected 'z' inside ASCII85Decode 5-tuple",
                ));
            }
            limits.check_growth(input.len(), out.len().saturating_add(4))?;
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return Err(OfficeError::malformed(
                FormatKind::Pdf,
                "Out-of-range byte in ASCII85Decode stream",
            ));
        }
        group[count] = u32::from(b - b'!');
        count += 1;
        if count == 5 {
            let val = ascii85_tuple(&group)?;
            limits.check_growth(input.len(), out.len().saturating_add(4))?;
            out.extend_from_slice(&val.to_be_bytes());
            count = 0;
        }
    }

    if count == 1 {
        return Err(OfficeError::malformed(
            FormatKind::Pdf,
            "Invalid 1-byte tail in ASCII85Decode stream",
        ));
    }
    if count > 1 {
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let val = ascii85_tuple(&group)?;
        let bytes = val.to_be_bytes();
        let emit = count - 1;
        limits.check_growth(input.len(), out.len().saturating_add(emit))?;
        out.extend_from_slice(&bytes[..emit]);
    }

    Ok(out)
}

fn ascii85_tuple(group: &[u32; 5]) -> OfficeResult<u32> {
    let mut val: u64 = 0;
    for &digit in group {
        val = val * 85 + u64::from(digit);
    }
    u32::try_from(val)
        .map_err(|_| OfficeError::malformed(FormatKind::Pdf, "ASCII85Decode 32-bit tuple overflow"))
}

pub(crate) fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

/// Pure-Rust zlib + fixed-Huffman DEFLATE encoder with RLE back-references.
/// Used by deterministic synthetic tests/fixtures (no external crate required).
#[cfg(test)]
pub(crate) fn encode_zlib_fixed(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78u8, 0x9cu8];
    let mut bw = BitWriter::new();
    // BFINAL=1, BTYPE=01 (fixed Huffman).
    bw.write_bits(1, 1);
    bw.write_bits(1, 2);

    let mut i = 0usize;
    while i < data.len() {
        // Simple RLE match when at least 3 identical bytes repeat from previous byte.
        if i > 0 && data[i] == data[i - 1] {
            let mut run = 1usize;
            while run < 258 && i + run < data.len() && data[i + run] == data[i - 1] {
                run += 1;
            }
            if run >= 3 {
                write_fixed_length(&mut bw, run);
                // Distance 1 -> code 0 (5 bits of 0).
                bw.write_huff(0, 5);
                i += run;
                continue;
            }
        }
        write_fixed_lit(&mut bw, u16::from(data[i]));
        i += 1;
    }
    // End-of-block symbol 256.
    write_fixed_lit(&mut bw, 256);
    out.extend_from_slice(&bw.finish());
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(test)]
struct BitWriter {
    out: Vec<u8>,
    bit_buf: u32,
    bit_count: u8,
}

#[cfg(test)]
impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn write_bits(&mut self, val: u32, n: u8) {
        self.bit_buf |= val << self.bit_count;
        self.bit_count += n;
        while self.bit_count >= 8 {
            self.out.push((self.bit_buf & 0xff) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    fn write_huff(&mut self, code: u32, len: u8) {
        let mut rev = 0u32;
        for i in 0..len {
            if (code & (1 << (len - 1 - i))) != 0 {
                rev |= 1 << i;
            }
        }
        self.write_bits(rev, len);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.out.push((self.bit_buf & 0xff) as u8);
        }
        self.out
    }
}

#[cfg(test)]
fn write_fixed_lit(bw: &mut BitWriter, sym: u16) {
    match sym {
        0..=143 => bw.write_huff(u32::from(sym) + 0x30, 8),
        144..=255 => bw.write_huff(u32::from(sym - 144) + 0x190, 9),
        256..=279 => bw.write_huff(u32::from(sym - 256), 7),
        280..=287 => bw.write_huff(u32::from(sym - 280) + 0xc0, 8),
        _ => unreachable!(),
    }
}

#[cfg(test)]
fn write_fixed_length(bw: &mut BitWriter, len: usize) {
    const LEN_BASE: [usize; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    let mut idx = 0usize;
    for (i, &base) in LEN_BASE.iter().enumerate() {
        if len >= base {
            idx = i;
        }
    }
    write_fixed_lit(bw, 257 + idx as u16);
    if LEN_EXTRA[idx] > 0 {
        bw.write_bits((len - LEN_BASE[idx]) as u32, LEN_EXTRA[idx]);
    }
}
