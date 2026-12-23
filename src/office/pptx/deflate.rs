//! Pure-Rust RFC 1951 DEFLATE (inflate + deflate) and IEEE CRC-32.
//!
//! Zero external dependencies and `#![forbid(unsafe_code)]`. Enforces strict
//! output ceilings during inflation so deceptive archive headers cannot trigger
//! unbounded memory allocation.

/// Error produced while inflating a DEFLATE stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeflateError {
    UnexpectedEof,
    CorruptStream(&'static str),
    OutputLimitExceeded { limit: usize },
}

impl std::fmt::Display for DeflateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of compressed stream"),
            Self::CorruptStream(msg) => write!(f, "corrupt DEFLATE stream: {msg}"),
            Self::OutputLimitExceeded { limit } => {
                write!(f, "inflated output exceeded limit of {limit} bytes")
            }
        }
    }
}

/// Compute standard ZIP / IEEE 802.3 CRC-32 checksum.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

// RFC 1951 §3.2.5 length base values and extra bit counts for symbols 257..=285.
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

// RFC 1951 §3.2.5 distance base values and extra bit counts for symbols 0..=29.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

// RFC 1951 §3.2.7 code-length alphabet order.
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    #[inline]
    fn fill(&mut self) {
        while self.bit_count <= 56 && self.pos < self.data.len() {
            self.bit_buf |= u64::from(self.data[self.pos]) << self.bit_count;
            self.pos += 1;
            self.bit_count += 8;
        }
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, DeflateError> {
        if n == 0 {
            return Ok(0);
        }
        if self.bit_count < n {
            self.fill();
            if self.bit_count < n {
                return Err(DeflateError::UnexpectedEof);
            }
        }
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_to_byte(&mut self) {
        let discard = self.bit_count % 8;
        self.bit_buf >>= discard;
        self.bit_count -= discard;
        let buffered_bytes = (self.bit_count / 8) as usize;
        self.pos -= buffered_bytes;
        self.bit_buf = 0;
        self.bit_count = 0;
    }

    fn read_aligned_u16(&mut self) -> Result<u16, DeflateError> {
        if self.pos + 2 > self.data.len() {
            return Err(DeflateError::UnexpectedEof);
        }
        let val = u16::from_le_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Ok(val)
    }

    fn read_aligned_slice(&mut self, len: usize) -> Result<&'a [u8], DeflateError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(DeflateError::UnexpectedEof)?;
        if end > self.data.len() {
            return Err(DeflateError::UnexpectedEof);
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
}

struct HuffmanTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
    max_bits: usize,
}

impl HuffmanTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self, DeflateError> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0usize;
        for &len in lengths {
            let l = usize::from(len);
            if l > 15 {
                return Err(DeflateError::CorruptStream("huffman code length > 15"));
            }
            if l > 0 {
                counts[l] = counts[l]
                    .checked_add(1)
                    .ok_or(DeflateError::CorruptStream("huffman count overflow"))?;
                if l > max_bits {
                    max_bits = l;
                }
            }
        }

        if max_bits == 0 {
            return Ok(Self {
                counts,
                symbols: Vec::new(),
                max_bits: 0,
            });
        }

        // Verify the code is not over-subscribed.
        let mut left: i32 = 1;
        for &c in &counts[1..=max_bits] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(DeflateError::CorruptStream("over-subscribed huffman tree"));
            }
        }

        let mut offsets = [0u16; 16];
        let mut total = 0u16;
        for bits in 1..=max_bits {
            offsets[bits] = total;
            total += counts[bits];
        }

        let mut symbols = vec![0u16; usize::from(total)];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let idx = usize::from(offsets[usize::from(len)]);
                symbols[idx] = sym as u16;
                offsets[usize::from(len)] += 1;
            }
        }

        Ok(Self {
            counts,
            symbols,
            max_bits,
        })
    }

    #[inline]
    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, DeflateError> {
        if self.max_bits == 0 {
            return Err(DeflateError::CorruptStream("empty huffman table"));
        }
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=self.max_bits {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(DeflateError::CorruptStream("invalid huffman code"))
    }
}

fn fixed_tables() -> (HuffmanTable, HuffmanTable) {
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
    (
        HuffmanTable::from_lengths(&lit_lengths).expect("fixed litlen table is valid"),
        HuffmanTable::from_lengths(&dist_lengths).expect("fixed dist table is valid"),
    )
}

fn read_dynamic_tables(
    reader: &mut BitReader<'_>,
) -> Result<(HuffmanTable, HuffmanTable), DeflateError> {
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 32 {
        return Err(DeflateError::CorruptStream("invalid dynamic header counts"));
    }

    let mut cl_lengths = [0u8; 19];
    for &slot in &CL_ORDER[..hclen] {
        cl_lengths[slot] = reader.read_bits(3)? as u8;
    }
    let cl_table = HuffmanTable::from_lengths(&cl_lengths)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_table.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths.last().ok_or(DeflateError::CorruptStream(
                    "repeat without previous length",
                ))?;
                let repeat = reader.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(DeflateError::CorruptStream("code length repeat overflow"));
                }
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(DeflateError::CorruptStream("zero length repeat overflow"));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err(DeflateError::CorruptStream("long zero repeat overflow"));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => return Err(DeflateError::CorruptStream("invalid code-length symbol")),
        }
    }

    if lengths[256] == 0 {
        return Err(DeflateError::CorruptStream("missing end-of-block symbol"));
    }
    let litlen = HuffmanTable::from_lengths(&lengths[..hlit])?;
    let dist = HuffmanTable::from_lengths(&lengths[hlit..])?;
    Ok((litlen, dist))
}

/// Inflate a raw RFC 1951 DEFLATE stream, aborting immediately if output would
/// exceed `max_output` bytes.
pub(crate) fn inflate_bounded(
    input: &[u8],
    max_output: usize,
    size_hint: usize,
) -> Result<Vec<u8>, DeflateError> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::with_capacity(size_hint.min(max_output).min(256 * 1024));

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                // Stored (uncompressed) block.
                reader.align_to_byte();
                let len = reader.read_aligned_u16()?;
                let nlen = reader.read_aligned_u16()?;
                if len != !nlen {
                    return Err(DeflateError::CorruptStream("stored block length mismatch"));
                }
                let count = usize::from(len);
                if out.len().saturating_add(count) > max_output {
                    return Err(DeflateError::OutputLimitExceeded { limit: max_output });
                }
                let slice = reader.read_aligned_slice(count)?;
                out.extend_from_slice(slice);
            }
            1 | 2 => {
                let (litlen, dist) = if btype == 1 {
                    fixed_tables()
                } else {
                    read_dynamic_tables(&mut reader)?
                };
                decode_huffman_block(&mut reader, &litlen, &dist, max_output, &mut out)?;
            }
            _ => return Err(DeflateError::CorruptStream("reserved block type 3")),
        }
        if bfinal != 0 {
            break;
        }
    }

    Ok(out)
}

fn decode_huffman_block(
    reader: &mut BitReader<'_>,
    litlen: &HuffmanTable,
    dist: &HuffmanTable,
    max_output: usize,
    out: &mut Vec<u8>,
) -> Result<(), DeflateError> {
    loop {
        let sym = litlen.decode(reader)?;
        if sym < 256 {
            if out.len() >= max_output {
                return Err(DeflateError::OutputLimitExceeded { limit: max_output });
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let lidx = usize::from(sym - 257);
            let length = usize::from(LEN_BASE[lidx])
                + reader.read_bits(u32::from(LEN_EXTRA[lidx]))? as usize;
            let dsym = dist.decode(reader)?;
            if dsym >= 30 {
                return Err(DeflateError::CorruptStream("invalid distance symbol"));
            }
            let didx = usize::from(dsym);
            let distance = usize::from(DIST_BASE[didx])
                + reader.read_bits(u32::from(DIST_EXTRA[didx]))? as usize;
            if distance == 0 || distance > out.len() {
                return Err(DeflateError::CorruptStream(
                    "distance exceeds output window",
                ));
            }
            if out.len().saturating_add(length) > max_output {
                return Err(DeflateError::OutputLimitExceeded { limit: max_output });
            }
            out.reserve(length);
            for _ in 0..length {
                let byte = out[out.len() - distance];
                out.push(byte);
            }
        } else {
            return Err(DeflateError::CorruptStream("invalid literal/length symbol"));
        }
    }
}

struct BitWriter {
    out: Vec<u8>,
    bit_buf: u64,
    bit_count: u32,
}

impl BitWriter {
    fn new(capacity: usize) -> Self {
        Self {
            out: Vec::with_capacity(capacity),
            bit_buf: 0,
            bit_count: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, bits: u32) {
        self.bit_buf |= u64::from(value) << self.bit_count;
        self.bit_count += bits;
        while self.bit_count >= 8 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    #[inline]
    fn write_huffman(&mut self, code: u16, bits: u32) {
        let rev = (code.reverse_bits()) >> (16 - bits);
        self.write_bits(u32::from(rev), bits);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.out.push((self.bit_buf & 0xFF) as u8);
        }
        self.out
    }
}

#[inline]
fn write_fixed_litlen(writer: &mut BitWriter, sym: u16) {
    match sym {
        0..=143 => writer.write_huffman(0x0030 + sym, 8),
        144..=255 => writer.write_huffman(0x0190 + (sym - 144), 9),
        256..=279 => writer.write_huffman(sym - 256, 7),
        280..=287 => writer.write_huffman(0x00C0 + (sym - 280), 8),
        _ => unreachable!("invalid fixed litlen symbol"),
    }
}

fn encode_length(length: usize) -> (u16, u32, u32) {
    debug_assert!((3..=258).contains(&length));
    if length == 258 {
        return (285, 0, 0);
    }
    for i in (0..28).rev() {
        let base = usize::from(LEN_BASE[i]);
        if length >= base {
            return (
                257 + i as u16,
                (length - base) as u32,
                u32::from(LEN_EXTRA[i]),
            );
        }
    }
    unreachable!("length must be >= 3")
}

fn encode_distance(distance: usize) -> (u16, u32, u32) {
    debug_assert!((1..=32768).contains(&distance));
    for i in (0..30).rev() {
        let base = usize::from(DIST_BASE[i]);
        if distance >= base {
            return (i as u16, (distance - base) as u32, u32::from(DIST_EXTRA[i]));
        }
    }
    unreachable!("distance must be >= 1")
}

#[inline]
fn hash3(data: &[u8], pos: usize) -> usize {
    let v =
        (u32::from(data[pos]) << 16) | (u32::from(data[pos + 1]) << 8) | u32::from(data[pos + 2]);
    ((v.wrapping_mul(0x1E35_A7BD)) >> 19) as usize & 0x1FFF
}

/// Compress `input` into a valid raw RFC 1951 DEFLATE stream using LZ77 + fixed
/// Huffman coding.
pub(crate) fn deflate_compress(input: &[u8]) -> Vec<u8> {
    let mut writer = BitWriter::new(input.len() / 2 + 16);
    // Final block (BFINAL=1), Fixed Huffman (BTYPE=01).
    writer.write_bits(1, 1);
    writer.write_bits(1, 2);

    const HASH_SIZE: usize = 8192;
    const WINDOW_SIZE: usize = 32768;
    const MAX_CHAIN: usize = 16;

    let mut head = [u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; input.len()];

    let mut pos = 0usize;
    while pos < input.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        if pos + 3 <= input.len() {
            let h = hash3(input, pos);
            let mut candidate = head[h];
            prev[pos] = candidate;
            head[h] = pos as u32;

            let max_len = (input.len() - pos).min(258);
            let mut steps = 0usize;
            while candidate != u32::MAX && steps < MAX_CHAIN {
                let cpos = candidate as usize;
                let dist = pos - cpos;
                if dist > WINDOW_SIZE {
                    break;
                }
                if input[cpos] == input[pos]
                    && input[cpos + 1] == input[pos + 1]
                    && input[cpos + 2] == input[pos + 2]
                {
                    let mut mlen = 3;
                    while mlen < max_len && input[cpos + mlen] == input[pos + mlen] {
                        mlen += 1;
                    }
                    if mlen > best_len {
                        best_len = mlen;
                        best_dist = dist;
                        if best_len == max_len {
                            break;
                        }
                    }
                }
                candidate = prev[cpos];
                steps += 1;
            }
        }

        if best_len >= 3 {
            let (lsym, lextra, lbits) = encode_length(best_len);
            write_fixed_litlen(&mut writer, lsym);
            if lbits > 0 {
                writer.write_bits(lextra, lbits);
            }
            let (dsym, dextra, dbits) = encode_distance(best_dist);
            writer.write_huffman(dsym, 5);
            if dbits > 0 {
                writer.write_bits(dextra, dbits);
            }
            // Populate hash table for skipped positions inside the match.
            let end = pos + best_len;
            pos += 1;
            while pos < end {
                if pos + 3 <= input.len() {
                    let h = hash3(input, pos);
                    prev[pos] = head[h];
                    head[h] = pos as u32;
                }
                pos += 1;
            }
        } else {
            write_fixed_litlen(&mut writer, u16::from(input[pos]));
            pos += 1;
        }
    }

    // End-of-block symbol (256).
    write_fixed_litlen(&mut writer, 256);
    writer.finish()
}
