//! Bounded, untouched-entry-preserving OOXML ZIP container reader and writer.
//!
//! - Validates `PackageLimits` before and *during* decompression.
//! - Rejects duplicate member names (exact and ASCII case-insensitive), unsafe
//!   archive paths, encrypted OLE2/CFB or encrypted ZIP packages, and CRC-32 mismatches.
//! - Rewrites modified members with DEFLATE (or STORED if smaller) while copying
//!   untouched members' exact compressed payloads and metadata verbatim.

use crate::office::capability::{
    CapabilityOp, FormatKind, Limitation, LimitationSeverity, PackageLimits,
};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::pptx::deflate::{DeflateError, crc32, deflate_compress, inflate_bounded};
use std::collections::{BTreeMap, HashSet};

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4B50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4B50;
const EOCD_SIG: u32 = 0x0605_4B50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4B50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

/// Limitation reported when an encrypted PPTX package is encountered.
pub(crate) fn encrypted_pptx_limitation() -> Limitation {
    Limitation::new(
        "pptx_encrypted_unsupported",
        "Encrypted PPTX packages",
        LimitationSeverity::Blocking,
        "Encrypted or password-protected PPTX packages cannot be read or edited.",
    )
    .affecting([
        CapabilityOp::ReadMetadata,
        CapabilityOp::ReadStructure,
        CapabilityOp::Search,
        CapabilityOp::ProposeEdit,
        CapabilityOp::ApplyEdit,
    ])
    .with_fallback("Decrypt or remove password protection in PowerPoint/LibreOffice first")
}

/// Raw parsed ZIP entry preserving original metadata and compressed bytes so
/// untouched members round-trip verbatim.
#[derive(Clone, Debug)]
pub(crate) struct ZipEntry {
    pub name: String,
    pub version_made_by: u16,
    pub version_needed: u16,
    pub flags: u16,
    pub compression_method: u16,
    pub mod_time: u16,
    pub mod_date: u16,
    pub crc32: u32,
    pub uncompressed_size: u64,
    pub internal_attrs: u16,
    pub external_attrs: u32,
    pub local_extra: Vec<u8>,
    pub central_extra: Vec<u8>,
    pub comment: Vec<u8>,
    pub compressed_data: Vec<u8>,
}

/// Parsed OOXML ZIP package preserving member ordering and uncompressed contents.
#[derive(Clone, Debug)]
pub(crate) struct ZipPackage {
    pub entries: Vec<ZipEntry>,
    pub inflated: BTreeMap<String, Vec<u8>>,
    pub comment: Vec<u8>,
}

impl ZipPackage {
    /// Parse and validate a PPTX ZIP archive under `limits`, inflating every
    /// member with streaming byte and compression-ratio bounds.
    pub fn parse(bytes: &[u8], limits: &PackageLimits) -> OfficeResult<Self> {
        if bytes.starts_with(&OLE2_MAGIC) {
            return Err(OfficeError::format_limitation(
                FormatKind::Pptx,
                encrypted_pptx_limitation(),
            ));
        }
        if (bytes.len() as u64) > limits.max_file_bytes {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Pptx),
                format!(
                    "PPTX archive is {} bytes, exceeding limit {}",
                    bytes.len(),
                    limits.max_file_bytes
                ),
            ));
        }
        if bytes.len() < 22 {
            return Err(OfficeError::malformed(
                FormatKind::Pptx,
                "Archive is too small to be a valid PPTX ZIP package",
            ));
        }

        let (eocd_pos, comment_len) = find_eocd(bytes)?;
        let disk_num = read_u16(bytes, eocd_pos + 4)?;
        let cd_disk = read_u16(bytes, eocd_pos + 6)?;
        if disk_num != 0 || cd_disk != 0 {
            return Err(OfficeError::malformed(
                FormatKind::Pptx,
                "Multi-disk ZIP archives are not supported for PPTX",
            ));
        }
        let mut entry_count = u64::from(read_u16(bytes, eocd_pos + 10)?);
        let mut cd_size = u64::from(read_u32(bytes, eocd_pos + 12)?);
        let mut cd_offset = u64::from(read_u32(bytes, eocd_pos + 16)?);
        let comment = bytes[eocd_pos + 22..eocd_pos + 22 + comment_len].to_vec();

        if entry_count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
            let (z64_count, z64_size, z64_offset) = parse_zip64_eocd(bytes, eocd_pos)?;
            entry_count = z64_count;
            cd_size = z64_size;
            cd_offset = z64_offset;
        }

        let entry_count_usize = usize::try_from(entry_count).map_err(|_| {
            OfficeError::resource_limit(Some(FormatKind::Pptx), "ZIP entry count overflows usize")
        })?;
        limits.check_entry_count(FormatKind::Pptx, entry_count_usize)?;

        let cd_start = usize::try_from(cd_offset).map_err(|_| {
            OfficeError::malformed(FormatKind::Pptx, "Central directory offset out of bounds")
        })?;
        let cd_len = usize::try_from(cd_size).map_err(|_| {
            OfficeError::malformed(FormatKind::Pptx, "Central directory size out of bounds")
        })?;
        let cd_end = cd_start
            .checked_add(cd_len)
            .filter(|&end| end <= eocd_pos)
            .ok_or_else(|| {
                OfficeError::malformed(FormatKind::Pptx, "Central directory exceeds archive bounds")
            })?;

        let mut entries = Vec::with_capacity(entry_count_usize);
        let mut inflated = BTreeMap::new();
        let mut seen_lower = HashSet::with_capacity(entry_count_usize);
        let mut total_compressed: u64 = 0;
        let mut total_uncompressed: u64 = 0;

        let mut cursor = cd_start;
        for _ in 0..entry_count_usize {
            if cursor + 46 > cd_end {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    "Truncated ZIP central directory header",
                ));
            }
            if read_u32(bytes, cursor)? != CENTRAL_DIR_HEADER_SIG {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    "Invalid ZIP central directory header signature",
                ));
            }

            let version_made_by = read_u16(bytes, cursor + 4)?;
            let version_needed = read_u16(bytes, cursor + 6)?;
            let flags = read_u16(bytes, cursor + 8)?;
            if flags & 0x0001 != 0 {
                return Err(OfficeError::format_limitation(
                    FormatKind::Pptx,
                    encrypted_pptx_limitation(),
                ));
            }
            let compression_method = read_u16(bytes, cursor + 10)?;
            let mod_time = read_u16(bytes, cursor + 12)?;
            let mod_date = read_u16(bytes, cursor + 14)?;
            let expected_crc = read_u32(bytes, cursor + 16)?;
            let mut compressed_size = u64::from(read_u32(bytes, cursor + 20)?);
            let mut uncompressed_size = u64::from(read_u32(bytes, cursor + 24)?);
            let name_len = usize::from(read_u16(bytes, cursor + 28)?);
            let extra_len = usize::from(read_u16(bytes, cursor + 30)?);
            let entry_comment_len = usize::from(read_u16(bytes, cursor + 32)?);
            let internal_attrs = read_u16(bytes, cursor + 36)?;
            let external_attrs = read_u32(bytes, cursor + 38)?;
            let mut local_header_offset = u64::from(read_u32(bytes, cursor + 42)?);

            let name_start = cursor + 46;
            let extra_start = name_start + name_len;
            let comment_start = extra_start + extra_len;
            let next_cursor = comment_start + entry_comment_len;
            if next_cursor > cd_end {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    "ZIP central directory entry extends past directory end",
                ));
            }

            let name = std::str::from_utf8(&bytes[name_start..extra_start])
                .map_err(|_| {
                    OfficeError::malformed(FormatKind::Pptx, "ZIP member name is not valid UTF-8")
                })?
                .to_owned();
            let central_extra = bytes[extra_start..comment_start].to_vec();
            let entry_comment = bytes[comment_start..next_cursor].to_vec();

            apply_zip64_extra(
                &central_extra,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            )?;

            // Validate member path safety and reject duplicate names (OPC is case-insensitive).
            PackageLimits::validate_archive_entry_name(&name)
                .map_err(|e| e.with_format(FormatKind::Pptx))?;
            let lower = name.to_ascii_lowercase();
            if !seen_lower.insert(lower) {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Duplicate ZIP member name '{name}'"),
                ));
            }

            // Pre-check declared header sizes before decoding.
            limits.check_part(FormatKind::Pptx, &name, compressed_size, uncompressed_size)?;

            // Locate local file header and slice compressed payload.
            let lh_off = usize::try_from(local_header_offset).map_err(|_| {
                OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Local header offset out of range for '{name}'"),
                )
            })?;
            if lh_off + 30 > cd_start {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Truncated local file header for '{name}'"),
                ));
            }
            if read_u32(bytes, lh_off)? != LOCAL_FILE_HEADER_SIG {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Invalid local file header signature for '{name}'"),
                ));
            }
            let lh_name_len = usize::from(read_u16(bytes, lh_off + 26)?);
            let lh_extra_len = usize::from(read_u16(bytes, lh_off + 28)?);
            let lh_name_end = lh_off + 30 + lh_name_len;
            let data_start = lh_name_end + lh_extra_len;
            let comp_usize = usize::try_from(compressed_size).map_err(|_| {
                OfficeError::resource_limit(
                    Some(FormatKind::Pptx),
                    format!("Compressed size overflows usize for '{name}'"),
                )
            })?;
            let data_end = data_start
                .checked_add(comp_usize)
                .filter(|&end| end <= cd_start)
                .ok_or_else(|| {
                    OfficeError::malformed(
                        FormatKind::Pptx,
                        format!("Compressed payload out of bounds for '{name}'"),
                    )
                })?;

            if &bytes[lh_off + 30..lh_name_end] != name.as_bytes() {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Local header name does not match central directory for '{name}'"),
                ));
            }

            let local_extra = bytes[lh_name_end..data_start].to_vec();
            let compressed_data = bytes[data_start..data_end].to_vec();

            // Compute hard streaming cap from remaining archive limits & compression ratio.
            let remaining_total = limits
                .max_total_uncompressed_bytes
                .saturating_sub(total_uncompressed);
            let ratio_cap = limits.ratio_floor_bytes.max(
                compressed_size
                    .max(1)
                    .saturating_mul(u64::from(limits.max_compression_ratio)),
            );
            let hard_cap_u64 = limits.max_part_bytes.min(remaining_total).min(ratio_cap);
            let hard_cap = usize::try_from(hard_cap_u64).unwrap_or(usize::MAX);

            let plain = match compression_method {
                METHOD_STORED => {
                    if compressed_data.len() as u64 != uncompressed_size {
                        return Err(OfficeError::malformed(
                            FormatKind::Pptx,
                            format!("Stored entry '{name}' compressed/uncompressed size mismatch"),
                        ));
                    }
                    if compressed_data.len() > hard_cap {
                        limits.check_part(
                            FormatKind::Pptx,
                            &name,
                            compressed_size,
                            compressed_data.len() as u64,
                        )?;
                        limits.check_total(
                            FormatKind::Pptx,
                            total_compressed.saturating_add(compressed_size),
                            total_uncompressed.saturating_add(compressed_data.len() as u64),
                        )?;
                    }
                    compressed_data.clone()
                }
                METHOD_DEFLATE => {
                    let hint = usize::try_from(uncompressed_size).unwrap_or(0);
                    inflate_bounded(&compressed_data, hard_cap, hint).map_err(|err| match err {
                        DeflateError::OutputLimitExceeded { limit } => OfficeError::resource_limit(
                            Some(FormatKind::Pptx),
                            format!(
                                "Archive part '{name}' exceeded streaming inflation limit ({limit} bytes)"
                            ),
                        ),
                        other => OfficeError::malformed(
                            FormatKind::Pptx,
                            format!("Failed to inflate '{name}': {other}"),
                        ),
                    })?
                }
                other => {
                    return Err(OfficeError::malformed(
                        FormatKind::Pptx,
                        format!("Unsupported ZIP compression method {other} on member '{name}'"),
                    ));
                }
            };

            let actual_uncompressed = plain.len() as u64;
            limits.check_part(
                FormatKind::Pptx,
                &name,
                compressed_size,
                actual_uncompressed,
            )?;
            total_compressed = total_compressed.saturating_add(compressed_size);
            total_uncompressed = total_uncompressed.saturating_add(actual_uncompressed);
            limits.check_total(FormatKind::Pptx, total_compressed, total_uncompressed)?;

            if actual_uncompressed != uncompressed_size {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!(
                        "ZIP member '{name}' inflated to {actual_uncompressed} bytes, expected {uncompressed_size}"
                    ),
                ));
            }
            let actual_crc = crc32(&plain);
            if actual_crc != expected_crc {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!(
                        "CRC-32 mismatch for ZIP member '{name}' (expected {expected_crc:#010x}, got {actual_crc:#010x})"
                    ),
                ));
            }

            inflated.insert(name.clone(), plain);
            entries.push(ZipEntry {
                name,
                version_made_by,
                version_needed,
                flags,
                compression_method,
                mod_time,
                mod_date,
                crc32: expected_crc,
                uncompressed_size,
                internal_attrs,
                external_attrs,
                local_extra,
                central_extra,
                comment: entry_comment,
                compressed_data,
            });
            cursor = next_cursor;
        }

        if cursor != cd_end {
            return Err(OfficeError::malformed(
                FormatKind::Pptx,
                "Trailing unparsed bytes inside ZIP central directory",
            ));
        }

        Ok(Self {
            entries,
            inflated,
            comment,
        })
    }

    /// Retrieve uncompressed bytes of an archive member.
    pub fn part(&self, path: &str) -> Option<&[u8]> {
        self.inflated.get(path).map(Vec::as_slice)
    }

    /// Retrieve a UTF-8 XML part by archive path.
    pub fn part_utf8(&self, path: &str) -> OfficeResult<Option<&str>> {
        match self.part(path) {
            Some(raw) => {
                let text = std::str::from_utf8(raw).map_err(|e| {
                    OfficeError::malformed(
                        FormatKind::Pptx,
                        format!("Archive part '{path}' is not valid UTF-8: {e}"),
                    )
                })?;
                Ok(Some(text.strip_prefix('\u{FEFF}').unwrap_or(text)))
            }
            None => Ok(None),
        }
    }

    /// Ordered list of all member names in this archive.
    pub fn part_names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.name.as_str()).collect()
    }

    /// Repack this archive, replacing only the members present in `overrides`.
    /// Untouched members keep their exact original compressed stream and metadata.
    pub fn write_with_overrides(
        &self,
        overrides: &BTreeMap<String, Vec<u8>>,
    ) -> OfficeResult<Vec<u8>> {
        let mut out = Vec::new();
        let mut cd_records = Vec::new();

        for entry in &self.entries {
            let local_offset = u32::try_from(out.len()).map_err(|_| {
                OfficeError::resource_limit(
                    Some(FormatKind::Pptx),
                    "Output PPTX exceeds 4 GiB ZIP32 offset limit",
                )
            })?;

            let (method, flags, crc, comp_bytes, uncomp_len, local_extra, central_extra) =
                if let Some(new_plain) = overrides.get(&entry.name) {
                    let crc = crc32(new_plain);
                    let deflated = deflate_compress(new_plain);
                    let (method, payload) = if deflated.len() < new_plain.len() {
                        (METHOD_DEFLATE, deflated)
                    } else {
                        (METHOD_STORED, new_plain.clone())
                    };
                    // Clear data-descriptor bit (bit 3) and preserve UTF-8 bit (bit 11).
                    let flags = (entry.flags & !0x0008) | 0x0800;
                    (
                        method,
                        flags,
                        crc,
                        payload,
                        new_plain.len() as u64,
                        Vec::new(),
                        Vec::new(),
                    )
                } else {
                    // Preserve original compressed payload and non-ZIP64 extra fields verbatim.
                    let flags = entry.flags & !0x0008;
                    (
                        entry.compression_method,
                        flags,
                        entry.crc32,
                        entry.compressed_data.clone(),
                        entry.uncompressed_size,
                        strip_zip64_extra(&entry.local_extra),
                        strip_zip64_extra(&entry.central_extra),
                    )
                };

            let comp_u32 = u32::try_from(comp_bytes.len()).map_err(|_| {
                OfficeError::resource_limit(Some(FormatKind::Pptx), "ZIP member exceeds 4 GiB")
            })?;
            let uncomp_u32 = u32::try_from(uncomp_len).map_err(|_| {
                OfficeError::resource_limit(Some(FormatKind::Pptx), "ZIP member exceeds 4 GiB")
            })?;
            let name_bytes = entry.name.as_bytes();
            let version_needed = entry.version_needed.max(20);

            // Local file header.
            out.extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
            out.extend_from_slice(&version_needed.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&entry.mod_time.to_le_bytes());
            out.extend_from_slice(&entry.mod_date.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&comp_u32.to_le_bytes());
            out.extend_from_slice(&uncomp_u32.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&(local_extra.len() as u16).to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&local_extra);
            out.extend_from_slice(&comp_bytes);

            // Central directory header.
            cd_records.extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
            cd_records.extend_from_slice(&entry.version_made_by.max(20).to_le_bytes());
            cd_records.extend_from_slice(&version_needed.to_le_bytes());
            cd_records.extend_from_slice(&flags.to_le_bytes());
            cd_records.extend_from_slice(&method.to_le_bytes());
            cd_records.extend_from_slice(&entry.mod_time.to_le_bytes());
            cd_records.extend_from_slice(&entry.mod_date.to_le_bytes());
            cd_records.extend_from_slice(&crc.to_le_bytes());
            cd_records.extend_from_slice(&comp_u32.to_le_bytes());
            cd_records.extend_from_slice(&uncomp_u32.to_le_bytes());
            cd_records.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd_records.extend_from_slice(&(central_extra.len() as u16).to_le_bytes());
            cd_records.extend_from_slice(&(entry.comment.len() as u16).to_le_bytes());
            cd_records.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            cd_records.extend_from_slice(&entry.internal_attrs.to_le_bytes());
            cd_records.extend_from_slice(&entry.external_attrs.to_le_bytes());
            cd_records.extend_from_slice(&local_offset.to_le_bytes());
            cd_records.extend_from_slice(name_bytes);
            cd_records.extend_from_slice(&central_extra);
            cd_records.extend_from_slice(&entry.comment);
        }

        let cd_offset = u32::try_from(out.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Pptx),
                "Output PPTX central directory exceeds 4 GiB",
            )
        })?;
        let cd_size = u32::try_from(cd_records.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Pptx),
                "Output PPTX central directory size exceeds 4 GiB",
            )
        })?;
        let count = u16::try_from(self.entries.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Pptx),
                "Output PPTX entry count exceeds ZIP32 limit",
            )
        })?;

        out.extend_from_slice(&cd_records);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(self.comment.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.comment);
        Ok(out)
    }
}

/// Build a deterministic ZIP archive from `(path, uncompressed_bytes, compress)` tuples.
/// Used by unit/integration tests and deterministic PPTX fixture generators.
#[cfg(test)]
pub(crate) fn build_deterministic_zip(parts: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut entries = Vec::with_capacity(parts.len());
    let mut inflated = BTreeMap::new();
    for &(name, data, compress) in parts {
        let crc = crc32(data);
        let (method, compressed_data) = if compress {
            (METHOD_DEFLATE, deflate_compress(data))
        } else {
            (METHOD_STORED, data.to_vec())
        };
        entries.push(ZipEntry {
            name: name.to_owned(),
            version_made_by: 20,
            version_needed: 20,
            flags: 0x0800,
            compression_method: method,
            mod_time: 0,
            mod_date: 0x5A21, // Deterministic DOS date (2025-01-01)
            crc32: crc,
            uncompressed_size: data.len() as u64,
            internal_attrs: 0,
            external_attrs: 0,
            local_extra: Vec::new(),
            central_extra: Vec::new(),
            comment: Vec::new(),
            compressed_data,
        });
        inflated.insert(name.to_owned(), data.to_vec());
    }
    let pkg = ZipPackage {
        entries,
        inflated,
        comment: Vec::new(),
    };
    pkg.write_with_overrides(&BTreeMap::new())
        .expect("deterministic zip write succeeds")
}

fn find_eocd(bytes: &[u8]) -> OfficeResult<(usize, usize)> {
    let min_pos = bytes.len().saturating_sub(22 + 65_535);
    let max_pos = bytes.len() - 22;
    for pos in (min_pos..=max_pos).rev() {
        if read_u32(bytes, pos)? == EOCD_SIG {
            let comment_len = usize::from(read_u16(bytes, pos + 20)?);
            if pos + 22 + comment_len == bytes.len() {
                return Ok((pos, comment_len));
            }
        }
    }
    Err(OfficeError::malformed(
        FormatKind::Pptx,
        "Missing ZIP End of Central Directory record",
    ))
}

fn parse_zip64_eocd(bytes: &[u8], eocd_pos: usize) -> OfficeResult<(u64, u64, u64)> {
    if eocd_pos < 20 {
        return Err(OfficeError::malformed(
            FormatKind::Pptx,
            "Missing ZIP64 End of Central Directory locator",
        ));
    }
    let loc = eocd_pos - 20;
    if read_u32(bytes, loc)? != ZIP64_EOCD_LOCATOR_SIG {
        return Err(OfficeError::malformed(
            FormatKind::Pptx,
            "Invalid ZIP64 EOCD locator signature",
        ));
    }
    let z64_off = usize::try_from(read_u64(bytes, loc + 8)?)
        .map_err(|_| OfficeError::malformed(FormatKind::Pptx, "ZIP64 EOCD offset out of bounds"))?;
    if z64_off + 56 > loc || read_u32(bytes, z64_off)? != ZIP64_EOCD_SIG {
        return Err(OfficeError::malformed(
            FormatKind::Pptx,
            "Invalid ZIP64 EOCD record",
        ));
    }
    let count = read_u64(bytes, z64_off + 32)?;
    let cd_size = read_u64(bytes, z64_off + 40)?;
    let cd_offset = read_u64(bytes, z64_off + 48)?;
    Ok((count, cd_size, cd_offset))
}

fn apply_zip64_extra(
    extra: &[u8],
    uncompressed: &mut u64,
    compressed: &mut u64,
    local_offset: &mut u64,
) -> OfficeResult<()> {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]));
        pos += 4;
        if pos + len > extra.len() {
            break;
        }
        if tag == 0x0001 {
            let mut cur = pos;
            if *uncompressed == 0xFFFF_FFFF && cur + 8 <= pos + len {
                *uncompressed = read_u64(extra, cur)?;
                cur += 8;
            }
            if *compressed == 0xFFFF_FFFF && cur + 8 <= pos + len {
                *compressed = read_u64(extra, cur)?;
                cur += 8;
            }
            if *local_offset == 0xFFFF_FFFF && cur + 8 <= pos + len {
                *local_offset = read_u64(extra, cur)?;
            }
            break;
        }
        pos += len;
    }
    Ok(())
}

fn strip_zip64_extra(extra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(extra.len());
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]));
        if pos + 4 + len > extra.len() {
            break;
        }
        if tag != 0x0001 {
            out.extend_from_slice(&extra[pos..pos + 4 + len]);
        }
        pos += 4 + len;
    }
    out
}

fn read_u16(bytes: &[u8], offset: usize) -> OfficeResult<u16> {
    let end = offset
        .checked_add(2)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pptx, "Truncated u16 in ZIP"))?;
    Ok(u16::from_le_bytes([bytes[offset], bytes[end - 1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> OfficeResult<u32> {
    let end = offset
        .checked_add(4)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pptx, "Truncated u32 in ZIP"))?;
    Ok(u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[end - 1],
    ]))
}

fn read_u64(bytes: &[u8], offset: usize) -> OfficeResult<u64> {
    let end = offset
        .checked_add(8)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| OfficeError::malformed(FormatKind::Pptx, "Truncated u64 in ZIP"))?;
    Ok(u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[end - 1],
    ]))
}
