//! Pure-Rust IEEE 802.3 CRC-32 and RFC 1951 DEFLATE (inflate + deflate).
//!
//! `inflate_bounded` enforces a hard uncompressed output ceiling *during* decoding
//! so decompression bombs fail immediately before unbounded memory allocation.

use crate::office::capability::FormatKind;
use crate::office::error::{OfficeError, OfficeResult};

/// Compute standard IEEE 802.3 CRC-32 used by PKZIP archives.
pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

const MAX_BITS: usize = 15;
const CODE_LEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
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
                    FormatKind::Docx,
                    "Unexpected end of DEFLATE stream",
                ));
            };
            self.byte_pos += 1;
            self.bit_buf |= u64::from(b) << self.bit_count;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> OfficeResult<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure_bits(n)?;
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_to_byte(&mut self) {
        let discard = self.bit_count % 8;
        if discard > 0 {
            self.bit_buf >>= discard;
            self.bit_count -= discard;
        }
    }

    fn read_u16_aligned(&mut self) -> OfficeResult<u16> {
        self.align_to_byte();
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn read_bytes_aligned(&mut self, len: usize, out: &mut Vec<u8>) -> OfficeResult<()> {
        self.align_to_byte();
        // Drain any whole bytes already buffered in `bit_buf`.
        let mut remaining = len;
        while remaining > 0 && self.bit_count >= 8 {
            out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
            remaining -= 1;
        }
        if remaining > 0 {
            let end = self.byte_pos.checked_add(remaining).ok_or_else(|| {
                OfficeError::malformed(FormatKind::Docx, "DEFLATE stored block overflow")
            })?;
            let slice = self.data.get(self.byte_pos..end).ok_or_else(|| {
                OfficeError::malformed(FormatKind::Docx, "Truncated DEFLATE stored block")
            })?;
            out.extend_from_slice(slice);
            self.byte_pos = end;
        }
        Ok(())
    }
}

struct HuffmanDecoder {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
}

impl HuffmanDecoder {
    fn from_lengths(lengths: &[u8]) -> OfficeResult<Self> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &len in lengths {
            let l = usize::from(len);
            if l > MAX_BITS {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "DEFLATE Huffman code length exceeds 15 bits",
                ));
            }
            if l > 0 {
                counts[l] = counts[l].saturating_add(1);
            }
        }

        // Check for over-subscribed code length tree (RFC 1951).
        let mut left: i32 = 1;
        for &count in counts.iter().skip(1) {
            left <<= 1;
            left -= i32::from(count);
            if left < 0 {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "Over-subscribed DEFLATE Huffman tree",
                ));
            }
        }

        let mut offsets = [0usize; MAX_BITS + 1];
        let mut total = 0usize;
        for bits in 1..=MAX_BITS {
            offsets[bits] = total;
            total += usize::from(counts[bits]);
        }

        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            let l = usize::from(len);
            if l > 0 {
                symbols[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }

        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> OfficeResult<u16> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: usize = 0;
        for &count_u16 in self.counts.iter().skip(1) {
            let bit = reader.read_bits(1)? as i32;
            code |= bit;
            let count = i32::from(count_u16);
            if code - count < first {
                let sym_idx = index + (code - first) as usize;
                return self.symbols.get(sym_idx).copied().ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Docx, "Invalid DEFLATE Huffman symbol")
                });
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(OfficeError::malformed(
            FormatKind::Docx,
            "Invalid DEFLATE Huffman code",
        ))
    }
}

fn fixed_huffman_decoders() -> OfficeResult<(HuffmanDecoder, HuffmanDecoder)> {
    let mut lit_lengths = [0u8; 288];
    for l in &mut lit_lengths[0..=143] {
        *l = 8;
    }
    for l in &mut lit_lengths[144..=255] {
        *l = 9;
    }
    for l in &mut lit_lengths[256..=279] {
        *l = 7;
    }
    for l in &mut lit_lengths[280..=287] {
        *l = 8;
    }
    let dist_lengths = [5u8; 32];
    Ok((
        HuffmanDecoder::from_lengths(&lit_lengths)?,
        HuffmanDecoder::from_lengths(&dist_lengths)?,
    ))
}

fn dynamic_huffman_decoders(
    reader: &mut BitReader<'_>,
) -> OfficeResult<(HuffmanDecoder, HuffmanDecoder)> {
    let hlit = (reader.read_bits(5)? as usize) + 257;
    let hdist = (reader.read_bits(5)? as usize) + 1;
    let hclen = (reader.read_bits(4)? as usize) + 4;
    if hlit > 286 || hdist > 32 {
        return Err(OfficeError::malformed(
            FormatKind::Docx,
            "Invalid DEFLATE dynamic Huffman header counts",
        ));
    }

    let mut cl_lengths = [0u8; 19];
    for &slot in CODE_LEN_ORDER.iter().take(hclen) {
        cl_lengths[slot] = reader.read_bits(3)? as u8;
    }
    let cl_decoder = HuffmanDecoder::from_lengths(&cl_lengths)?;

    let total_codes = hlit + hdist;
    let mut lengths = Vec::with_capacity(total_codes);
    while lengths.len() < total_codes {
        let sym = cl_decoder.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let Some(&prev) = lengths.last() else {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        "DEFLATE repeat code 16 with no previous length",
                    ));
                };
                let repeat = (reader.read_bits(2)? as usize) + 3;
                if lengths.len() + repeat > total_codes {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        "DEFLATE code length repeat overflows header count",
                    ));
                }
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = (reader.read_bits(3)? as usize) + 3;
                if lengths.len() + repeat > total_codes {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        "DEFLATE zero repeat 17 overflows header count",
                    ));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = (reader.read_bits(7)? as usize) + 11;
                if lengths.len() + repeat > total_codes {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        "DEFLATE zero repeat 18 overflows header count",
                    ));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "Unexpected DEFLATE code-length symbol",
                ));
            }
        }
    }

    let lit_decoder = HuffmanDecoder::from_lengths(&lengths[..hlit])?;
    let dist_decoder = HuffmanDecoder::from_lengths(&lengths[hlit..])?;
    Ok((lit_decoder, dist_decoder))
}

/// Inflate a raw RFC 1951 DEFLATE stream, aborting immediately if output exceeds `max_bytes`.
pub(super) fn inflate_bounded(input: &[u8], max_bytes: usize) -> OfficeResult<Vec<u8>> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::with_capacity(input.len().min(max_bytes).min(64 * 1024));

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;

        match btype {
            0 => {
                let len = reader.read_u16_aligned()?;
                let nlen = reader.read_u16_aligned()?;
                if len != !nlen {
                    return Err(OfficeError::malformed(
                        FormatKind::Docx,
                        "Corrupt DEFLATE stored block length complement",
                    ));
                }
                let len_usize = usize::from(len);
                if out.len().saturating_add(len_usize) > max_bytes {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Docx),
                        format!(
                            "Archive entry exceeded {max_bytes}-byte uncompressed limit during inflation"
                        ),
                    ));
                }
                reader.read_bytes_aligned(len_usize, &mut out)?;
            }
            1 | 2 => {
                let (lit_dec, dist_dec) = if btype == 1 {
                    fixed_huffman_decoders()?
                } else {
                    dynamic_huffman_decoders(&mut reader)?
                };
                loop {
                    let sym = lit_dec.decode(&mut reader)?;
                    match sym {
                        0..=255 => {
                            if out.len() >= max_bytes {
                                return Err(OfficeError::resource_limit(
                                    Some(FormatKind::Docx),
                                    format!(
                                        "Archive entry exceeded {max_bytes}-byte uncompressed limit during inflation"
                                    ),
                                ));
                            }
                            out.push(sym as u8);
                        }
                        256 => break,
                        257..=285 => {
                            let idx = (sym - 257) as usize;
                            let extra = LEN_EXTRA[idx];
                            let length =
                                usize::from(LEN_BASE[idx]) + (reader.read_bits(extra)? as usize);

                            let dist_sym = dist_dec.decode(&mut reader)? as usize;
                            if dist_sym >= DIST_BASE.len() {
                                return Err(OfficeError::malformed(
                                    FormatKind::Docx,
                                    "Invalid DEFLATE distance code",
                                ));
                            }
                            let dist_extra = DIST_EXTRA[dist_sym];
                            let distance = usize::from(DIST_BASE[dist_sym])
                                + (reader.read_bits(dist_extra)? as usize);
                            if distance == 0 || distance > out.len() {
                                return Err(OfficeError::malformed(
                                    FormatKind::Docx,
                                    "DEFLATE back-reference points before start of output",
                                ));
                            }
                            if out.len().saturating_add(length) > max_bytes {
                                return Err(OfficeError::resource_limit(
                                    Some(FormatKind::Docx),
                                    format!(
                                        "Archive entry exceeded {max_bytes}-byte uncompressed limit during inflation"
                                    ),
                                ));
                            }
                            let start = out.len() - distance;
                            for offset in 0..length {
                                let b = out[start + offset];
                                out.push(b);
                            }
                        }
                        _ => {
                            return Err(OfficeError::malformed(
                                FormatKind::Docx,
                                "Invalid DEFLATE literal/length symbol",
                            ));
                        }
                    }
                }
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "Reserved DEFLATE block type 3 encountered",
                ));
            }
        }

        if bfinal != 0 {
            break;
        }
    }

    Ok(out)
}

struct BitWriter {
    out: Vec<u8>,
    bit_buf: u64,
    bit_count: u8,
}

impl BitWriter {
    fn new(capacity: usize) -> Self {
        Self {
            out: Vec::with_capacity(capacity),
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn write_bits_lsb(&mut self, value: u32, count: u8) {
        if count == 0 {
            return;
        }
        self.bit_buf |= u64::from(value) << self.bit_count;
        self.bit_count += count;
        while self.bit_count >= 8 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    fn write_huffman_msb(&mut self, code: u16, bits: u8) {
        let mut reversed = 0u32;
        for i in 0..bits {
            if (code >> (bits - 1 - i)) & 1 != 0 {
                reversed |= 1 << i;
            }
        }
        self.write_bits_lsb(reversed, bits);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.out.push((self.bit_buf & 0xFF) as u8);
        }
        self.out
    }
}

fn fixed_lit_code(sym: u16) -> (u16, u8) {
    match sym {
        0..=143 => (0b0011_0000 + sym, 8),
        144..=255 => (0b1_1001_0000 + (sym - 144), 9),
        256..=279 => (sym - 256, 7),
        280..=287 => (0b1100_0000 + (sym - 280), 8),
        _ => unreachable!("invalid fixed literal/length symbol"),
    }
}

fn encode_length(length: usize) -> (u16, u32, u8) {
    for (idx, &base) in LEN_BASE.iter().enumerate().rev() {
        let b = usize::from(base);
        if length >= b {
            let extra_bits = LEN_EXTRA[idx];
            return (257 + idx as u16, (length - b) as u32, extra_bits);
        }
    }
    unreachable!("length must be in 3..=258")
}

fn encode_distance(distance: usize) -> (u16, u32, u8) {
    for (idx, &base) in DIST_BASE.iter().enumerate().rev() {
        let b = usize::from(base);
        if distance >= b {
            let extra_bits = DIST_EXTRA[idx];
            return (idx as u16, (distance - b) as u32, extra_bits);
        }
    }
    unreachable!("distance must be in 1..=32768")
}

/// Compress `input` into a standard raw RFC 1951 DEFLATE stream using fixed Huffman + LZ77.
pub(super) fn deflate_fixed(input: &[u8]) -> Vec<u8> {
    let mut writer = BitWriter::new(input.len() / 2 + 16);
    // BFINAL = 1, BTYPE = 01 (fixed Huffman)
    writer.write_bits_lsb(1, 1);
    writer.write_bits_lsb(1, 2);

    const HASH_SIZE: usize = 4096;
    const MAX_WINDOW: usize = 32_768;
    const MAX_CHAIN: usize = 16;

    let mut head = vec![usize::MAX; HASH_SIZE];
    let mut prev = vec![usize::MAX; input.len()];

    let hash3 = |data: &[u8], i: usize| -> usize {
        let v = (usize::from(data[i]) << 10)
            ^ (usize::from(data[i + 1]) << 5)
            ^ usize::from(data[i + 2]);
        v & (HASH_SIZE - 1)
    };

    let mut pos = 0usize;
    while pos < input.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        if pos + 3 <= input.len() {
            let h = hash3(input, pos);
            let mut candidate = head[h];
            prev[pos] = candidate;
            head[h] = pos;

            let max_len = (input.len() - pos).min(258);
            let mut steps = 0usize;
            while candidate != usize::MAX && steps < MAX_CHAIN {
                let dist = pos - candidate;
                if dist > MAX_WINDOW {
                    break;
                }
                if input[candidate] == input[pos]
                    && input[candidate + 1] == input[pos + 1]
                    && input[candidate + 2] == input[pos + 2]
                {
                    let mut len = 3usize;
                    while len < max_len && input[candidate + len] == input[pos + len] {
                        len += 1;
                    }
                    if len > best_len {
                        best_len = len;
                        best_dist = dist;
                        if best_len == max_len {
                            break;
                        }
                    }
                }
                candidate = prev[candidate];
                steps += 1;
            }
        }

        if best_len >= 3 {
            let (len_sym, len_extra_val, len_extra_bits) = encode_length(best_len);
            let (code, bits) = fixed_lit_code(len_sym);
            writer.write_huffman_msb(code, bits);
            writer.write_bits_lsb(len_extra_val, len_extra_bits);

            let (dist_sym, dist_extra_val, dist_extra_bits) = encode_distance(best_dist);
            writer.write_huffman_msb(dist_sym, 5);
            writer.write_bits_lsb(dist_extra_val, dist_extra_bits);

            // Populate hash chain for skipped interior positions.
            let end_pos = pos + best_len;
            let mut p = pos + 1;
            while p < end_pos && p + 3 <= input.len() {
                let h = hash3(input, p);
                prev[p] = head[h];
                head[h] = p;
                p += 1;
            }
            pos = end_pos;
        } else {
            let (code, bits) = fixed_lit_code(u16::from(input[pos]));
            writer.write_huffman_msb(code, bits);
            pos += 1;
        }
    }

    // End-of-block symbol 256
    let (eob_code, eob_bits) = fixed_lit_code(256);
    writer.write_huffman_msb(eob_code, eob_bits);
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_check_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn deflate_and_inflate_roundtrip_and_bound_check() {
        let payload = b"<w:document><w:body><w:p><w:r><w:t>Hello BurnOS Hello BurnOS Hello BurnOS</w:t></w:r></w:p></w:body></w:document>".repeat(8);
        let compressed = deflate_fixed(&payload);
        assert!(compressed.len() < payload.len());
        let restored = inflate_bounded(&compressed, payload.len()).unwrap();
        assert_eq!(restored, payload);

        let err = inflate_bounded(&compressed, 16).unwrap_err();
        assert_eq!(err.code, crate::office::ErrorCode::ResourceLimit);
    }
}
