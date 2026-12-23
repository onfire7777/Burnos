//! Bounded pure-Rust ZIP archive reader/writer with RFC 1951 Inflate/Deflate
//! and byte-exact preservation of untouched OOXML archive members.

use crate::office::capability::{
    CapabilityOp, FormatKind, Limitation, LimitationSeverity, PackageLimits,
};
use crate::office::error::{OfficeError, OfficeResult};
use std::collections::{BTreeMap, HashSet};

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;

/// Legacy OLE2 Compound File magic (used by `.xls` and password-encrypted OOXML).
pub(super) const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

pub(super) const METHOD_STORE: u16 = 0;
pub(super) const METHOD_DEFLATE: u16 = 8;

/// A single member parsed from a ZIP archive, retaining both its raw compressed
/// payload and header metadata so untouched entries round-trip byte-identically.
#[derive(Clone, Debug)]
pub(super) struct ZipEntry {
    pub(super) name: String,
    pub(super) version_made_by: u16,
    pub(super) version_needed: u16,
    pub(super) flags: u16,
    pub(super) compression_method: u16,
    pub(super) mod_time: u16,
    pub(super) mod_date: u16,
    pub(super) crc32: u32,
    pub(super) compressed_size: u32,
    pub(super) uncompressed_size: u32,
    pub(super) local_extra: Vec<u8>,
    pub(super) central_extra: Vec<u8>,
    pub(super) comment: Vec<u8>,
    pub(super) internal_attr: u16,
    pub(super) external_attr: u32,
    pub(super) compressed_data: Vec<u8>,
}

/// Parsed OOXML ZIP archive preserving original member order.
#[derive(Clone, Debug)]
pub(super) struct ZipArchive {
    entries: Vec<ZipEntry>,
    index_by_name: BTreeMap<String, usize>,
    archive_comment: Vec<u8>,
}

impl ZipArchive {
    /// Parse a ZIP archive from `bytes` while strictly enforcing `limits`.
    pub(super) fn parse(bytes: &[u8], limits: &PackageLimits) -> OfficeResult<Self> {
        if bytes.starts_with(&OLE2_MAGIC) {
            return Err(OfficeError::format_limitation(
                FormatKind::Xlsx,
                Limitation::new(
                    "xlsx_encrypted_unsupported",
                    "Encrypted or legacy binary workbooks",
                    LimitationSeverity::Blocking,
                    "OLE2 container detected (password-encrypted OOXML or legacy .xls binary workbook); only unencrypted OOXML .xlsx packages are supported.",
                )
                .affecting([
                    CapabilityOp::ReadMetadata,
                    CapabilityOp::ReadStructure,
                    CapabilityOp::Search,
                    CapabilityOp::ProposeEdit,
                    CapabilityOp::ApplyEdit,
                ])
                .with_fallback("Remove workbook password protection or save as an unencrypted .xlsx file"),
            ));
        }
        if bytes.len() < 22 {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                "Input is too small to be a valid XLSX ZIP archive",
            ));
        }

        let eocd_offset = find_eocd(bytes)?;
        let disk_num = read_u16_le(bytes, eocd_offset + 4)?;
        let cd_disk = read_u16_le(bytes, eocd_offset + 6)?;
        if disk_num != 0 || cd_disk != 0 {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                "Multi-disk ZIP archives are not supported",
            ));
        }

        let entries_on_disk = read_u16_le(bytes, eocd_offset + 8)? as usize;
        let total_entries = read_u16_le(bytes, eocd_offset + 10)? as usize;
        let cd_size = read_u32_le(bytes, eocd_offset + 12)? as usize;
        let cd_offset = read_u32_le(bytes, eocd_offset + 16)? as usize;
        let comment_len = read_u16_le(bytes, eocd_offset + 20)? as usize;

        if eocd_offset + 22 + comment_len != bytes.len() {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                "Invalid ZIP End of Central Directory comment length",
            ));
        }
        if entries_on_disk == 0xFFFF
            || total_entries == 0xFFFF
            || cd_size == 0xFFFF_FFFF
            || cd_offset == 0xFFFF_FFFF
            || (eocd_offset >= 20
                && read_u32_le(bytes, eocd_offset - 20).ok() == Some(ZIP64_EOCD_LOCATOR_SIG))
        {
            return Err(OfficeError::format_limitation(
                FormatKind::Xlsx,
                Limitation::new(
                    "xlsx_zip64_unsupported",
                    "ZIP64 archives",
                    LimitationSeverity::Blocking,
                    "ZIP64 spreadsheets exceed the bounded standard ZIP container profile.",
                )
                .affecting([
                    CapabilityOp::ReadMetadata,
                    CapabilityOp::ReadStructure,
                    CapabilityOp::Search,
                    CapabilityOp::ProposeEdit,
                    CapabilityOp::ApplyEdit,
                ])
                .with_fallback("Split the workbook into a standard-sized .xlsx file"),
            ));
        }
        if entries_on_disk != total_entries {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                "Inconsistent ZIP central directory entry counts",
            ));
        }

        limits.check_entry_count(FormatKind::Xlsx, total_entries)?;

        let cd_end = cd_offset.checked_add(cd_size).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Xlsx, "ZIP central directory range overflow")
        })?;
        if cd_end > eocd_offset {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                "ZIP central directory extends past End of Central Directory",
            ));
        }

        let mut entries = Vec::with_capacity(total_entries);
        let mut index_by_name = BTreeMap::new();
        let mut seen_lower = HashSet::with_capacity(total_entries);
        let mut total_compressed: u64 = 0;
        let mut total_uncompressed: u64 = 0;
        let mut pos = cd_offset;

        for _ in 0..total_entries {
            if pos + 46 > cd_end {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    "Truncated ZIP central directory header",
                ));
            }
            if read_u32_le(bytes, pos)? != CENTRAL_DIR_HEADER_SIG {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    "Invalid ZIP central directory header signature",
                ));
            }
            let version_made_by = read_u16_le(bytes, pos + 4)?;
            let version_needed = read_u16_le(bytes, pos + 6)?;
            let flags = read_u16_le(bytes, pos + 8)?;
            let compression_method = read_u16_le(bytes, pos + 10)?;
            let mod_time = read_u16_le(bytes, pos + 12)?;
            let mod_date = read_u16_le(bytes, pos + 14)?;
            let crc32 = read_u32_le(bytes, pos + 16)?;
            let compressed_size = read_u32_le(bytes, pos + 20)?;
            let uncompressed_size = read_u32_le(bytes, pos + 24)?;
            let name_len = read_u16_le(bytes, pos + 28)? as usize;
            let extra_len = read_u16_le(bytes, pos + 30)? as usize;
            let entry_comment_len = read_u16_le(bytes, pos + 32)? as usize;
            let internal_attr = read_u16_le(bytes, pos + 36)?;
            let external_attr = read_u32_le(bytes, pos + 38)?;
            let local_header_offset = read_u32_le(bytes, pos + 42)? as usize;

            let name_start = pos + 46;
            let name_end = name_start + name_len;
            let extra_end = name_end + extra_len;
            let entry_end = extra_end + entry_comment_len;
            if entry_end > cd_end {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    "Truncated ZIP central directory metadata",
                ));
            }

            let name = std::str::from_utf8(&bytes[name_start..name_end])
                .map_err(|_| {
                    OfficeError::malformed(FormatKind::Xlsx, "Non-UTF-8 ZIP archive entry name")
                })?
                .to_owned();
            PackageLimits::validate_archive_entry_name(&name)
                .map_err(|e| e.with_format(FormatKind::Xlsx))?;

            let lower = name.to_ascii_lowercase();
            if !seen_lower.insert(lower) {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Duplicate ZIP archive entry '{name}'"),
                ));
            }

            if flags & 0x0001 != 0 {
                return Err(OfficeError::format_limitation(
                    FormatKind::Xlsx,
                    Limitation::new(
                        "xlsx_encrypted_unsupported",
                        "Encrypted ZIP entries",
                        LimitationSeverity::Blocking,
                        format!(
                            "Archive entry '{name}' is encrypted and cannot be read or edited."
                        ),
                    )
                    .affecting([
                        CapabilityOp::ReadMetadata,
                        CapabilityOp::ReadStructure,
                        CapabilityOp::Search,
                        CapabilityOp::ProposeEdit,
                        CapabilityOp::ApplyEdit,
                    ])
                    .with_fallback("Decrypt the workbook before reading or editing"),
                ));
            }

            if compression_method != METHOD_STORE && compression_method != METHOD_DEFLATE {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!(
                        "Unsupported ZIP compression method {compression_method} on entry '{name}'"
                    ),
                ));
            }

            limits.check_part(
                FormatKind::Xlsx,
                &name,
                u64::from(compressed_size),
                u64::from(uncompressed_size),
            )?;
            total_compressed = total_compressed.saturating_add(u64::from(compressed_size));
            total_uncompressed = total_uncompressed.saturating_add(u64::from(uncompressed_size));
            limits.check_total(FormatKind::Xlsx, total_compressed, total_uncompressed)?;

            if local_header_offset + 30 > cd_offset {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Local file header out of bounds for '{name}'"),
                ));
            }
            if read_u32_le(bytes, local_header_offset)? != LOCAL_FILE_HEADER_SIG {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Invalid local file header signature for '{name}'"),
                ));
            }
            let local_name_len = read_u16_le(bytes, local_header_offset + 26)? as usize;
            let local_extra_len = read_u16_le(bytes, local_header_offset + 28)? as usize;
            let local_name_start = local_header_offset + 30;
            let local_name_end = local_name_start + local_name_len;
            let data_start = local_name_end + local_extra_len;
            let data_end = data_start
                .checked_add(compressed_size as usize)
                .ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Xlsx, "ZIP entry payload overflow")
                })?;
            if data_end > cd_offset {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("ZIP payload extends past central directory for '{name}'"),
                ));
            }
            if &bytes[local_name_start..local_name_end] != name.as_bytes() {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Local header name does not match central directory for '{name}'"),
                ));
            }

            let idx = entries.len();
            index_by_name.insert(name.clone(), idx);
            entries.push(ZipEntry {
                name,
                version_made_by,
                version_needed,
                flags,
                compression_method,
                mod_time,
                mod_date,
                crc32,
                compressed_size,
                uncompressed_size,
                local_extra: bytes[local_name_end..data_start].to_vec(),
                central_extra: bytes[name_end..extra_end].to_vec(),
                comment: bytes[extra_end..entry_end].to_vec(),
                internal_attr,
                external_attr,
                compressed_data: bytes[data_start..data_end].to_vec(),
            });
            pos = entry_end;
        }

        if pos != cd_end {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                "ZIP central directory size did not match parsed entries",
            ));
        }

        Ok(Self {
            entries,
            index_by_name,
            archive_comment: bytes[eocd_offset + 22..].to_vec(),
        })
    }

    pub(super) fn entries(&self) -> &[ZipEntry] {
        &self.entries
    }

    pub(super) fn entry(&self, name: &str) -> Option<&ZipEntry> {
        self.index_by_name.get(name).map(|&idx| &self.entries[idx])
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.index_by_name.contains_key(name)
    }

    /// Inflate every archive entry while enforcing `limits` on *actual* decoded
    /// byte counts (not just ZIP header declarations).
    pub(super) fn inflate_all(
        &self,
        limits: &PackageLimits,
    ) -> OfficeResult<BTreeMap<String, Vec<u8>>> {
        let mut out = BTreeMap::new();
        let mut total_compressed: u64 = 0;
        let mut total_uncompressed: u64 = 0;
        for entry in &self.entries {
            if entry.name.ends_with('/') {
                out.insert(entry.name.clone(), Vec::new());
                continue;
            }
            let remaining_total = limits
                .max_total_uncompressed_bytes
                .saturating_sub(total_uncompressed);
            let cap = limits.max_part_bytes.min(remaining_total);
            let data = inflate_entry(entry, cap)?;
            let actual_uncompressed = data.len() as u64;
            let actual_compressed = entry.compressed_data.len() as u64;
            limits.check_part(
                FormatKind::Xlsx,
                &entry.name,
                actual_compressed,
                actual_uncompressed,
            )?;
            total_compressed = total_compressed.saturating_add(actual_compressed);
            total_uncompressed = total_uncompressed.saturating_add(actual_uncompressed);
            limits.check_total(FormatKind::Xlsx, total_compressed, total_uncompressed)?;
            out.insert(entry.name.clone(), data);
        }
        Ok(out)
    }

    /// Inflate a single entry with streaming limit checks.
    pub(super) fn read_entry(&self, name: &str, limits: &PackageLimits) -> OfficeResult<Vec<u8>> {
        let entry = self.entry(name).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Xlsx, format!("Missing XLSX part '{name}'"))
        })?;
        let data = inflate_entry(entry, limits.max_part_bytes)?;
        limits.check_part(
            FormatKind::Xlsx,
            &entry.name,
            entry.compressed_data.len() as u64,
            data.len() as u64,
        )?;
        Ok(data)
    }

    /// Replace the uncompressed bytes of an existing entry, recompressing only
    /// that entry while leaving every other entry's compressed bytes untouched.
    pub(super) fn replace_entry(
        &mut self,
        name: &str,
        new_uncompressed: &[u8],
    ) -> OfficeResult<()> {
        let idx = *self.index_by_name.get(name).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Xlsx, format!("Missing XLSX part '{name}'"))
        })?;
        let entry = &mut self.entries[idx];
        let uncompressed_len = u32::try_from(new_uncompressed.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Xlsx),
                format!("Updated XLSX part '{name}' exceeds 32-bit ZIP size limit"),
            )
        })?;
        let crc = crc32(new_uncompressed);
        let (method, compressed) = if entry.compression_method == METHOD_STORE {
            (METHOD_STORE, new_uncompressed.to_vec())
        } else {
            let deflated = deflate_raw(new_uncompressed);
            if deflated.len() < new_uncompressed.len() {
                (METHOD_DEFLATE, deflated)
            } else {
                (METHOD_STORE, new_uncompressed.to_vec())
            }
        };
        let compressed_len = u32::try_from(compressed.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Xlsx),
                format!("Compressed XLSX part '{name}' exceeds 32-bit ZIP size limit"),
            )
        })?;

        entry.compression_method = method;
        // Clear data-descriptor flag (bit 3) since we write exact CRC & sizes in local header.
        entry.flags &= !0x0008;
        entry.version_needed = if method == METHOD_DEFLATE { 20 } else { 10 };
        entry.crc32 = crc;
        entry.compressed_size = compressed_len;
        entry.uncompressed_size = uncompressed_len;
        entry.compressed_data = compressed;
        Ok(())
    }

    /// Serialize the archive to valid standard ZIP bytes.
    pub(super) fn write_bytes(&self) -> OfficeResult<Vec<u8>> {
        let mut out = Vec::new();
        let mut local_offsets = Vec::with_capacity(self.entries.len());

        for entry in &self.entries {
            let offset = u32::try_from(out.len()).map_err(|_| {
                OfficeError::resource_limit(
                    Some(FormatKind::Xlsx),
                    "XLSX ZIP output exceeds 32-bit offset limit",
                )
            })?;
            local_offsets.push(offset);

            // Clear bit 3 (data descriptor) because exact CRC & sizes are written in the local header.
            let write_flags = entry.flags & !0x0008;
            let name_bytes = entry.name.as_bytes();
            let name_len = u16::try_from(name_bytes.len())
                .map_err(|_| OfficeError::malformed(FormatKind::Xlsx, "ZIP entry name too long"))?;
            let local_extra_len = u16::try_from(entry.local_extra.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Xlsx, "ZIP local extra field too long")
            })?;

            write_u32_le(&mut out, LOCAL_FILE_HEADER_SIG);
            write_u16_le(&mut out, entry.version_needed);
            write_u16_le(&mut out, write_flags);
            write_u16_le(&mut out, entry.compression_method);
            write_u16_le(&mut out, entry.mod_time);
            write_u16_le(&mut out, entry.mod_date);
            write_u32_le(&mut out, entry.crc32);
            write_u32_le(&mut out, entry.compressed_size);
            write_u32_le(&mut out, entry.uncompressed_size);
            write_u16_le(&mut out, name_len);
            write_u16_le(&mut out, local_extra_len);
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&entry.local_extra);
            out.extend_from_slice(&entry.compressed_data);
        }

        let cd_offset = u32::try_from(out.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Xlsx),
                "XLSX ZIP central directory exceeds 32-bit offset limit",
            )
        })?;

        for (entry, &local_offset) in self.entries.iter().zip(&local_offsets) {
            let write_flags = entry.flags & !0x0008;
            let name_bytes = entry.name.as_bytes();
            let name_len = name_bytes.len() as u16;
            let central_extra_len = u16::try_from(entry.central_extra.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Xlsx, "ZIP central extra field too long")
            })?;
            let comment_len = u16::try_from(entry.comment.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Xlsx, "ZIP entry comment too long")
            })?;

            write_u32_le(&mut out, CENTRAL_DIR_HEADER_SIG);
            write_u16_le(&mut out, entry.version_made_by);
            write_u16_le(&mut out, entry.version_needed);
            write_u16_le(&mut out, write_flags);
            write_u16_le(&mut out, entry.compression_method);
            write_u16_le(&mut out, entry.mod_time);
            write_u16_le(&mut out, entry.mod_date);
            write_u32_le(&mut out, entry.crc32);
            write_u32_le(&mut out, entry.compressed_size);
            write_u32_le(&mut out, entry.uncompressed_size);
            write_u16_le(&mut out, name_len);
            write_u16_le(&mut out, central_extra_len);
            write_u16_le(&mut out, comment_len);
            write_u16_le(&mut out, 0); // disk number start
            write_u16_le(&mut out, entry.internal_attr);
            write_u32_le(&mut out, entry.external_attr);
            write_u32_le(&mut out, local_offset);
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&entry.central_extra);
            out.extend_from_slice(&entry.comment);
        }

        let cd_size = u32::try_from(out.len() - cd_offset as usize).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Xlsx),
                "XLSX ZIP central directory exceeds 32-bit size limit",
            )
        })?;
        let total_entries = u16::try_from(self.entries.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Xlsx),
                "XLSX ZIP entry count exceeds 16-bit EOCD limit",
            )
        })?;
        let archive_comment_len = u16::try_from(self.archive_comment.len()).map_err(|_| {
            OfficeError::malformed(FormatKind::Xlsx, "ZIP archive comment too long")
        })?;

        write_u32_le(&mut out, EOCD_SIG);
        write_u16_le(&mut out, 0);
        write_u16_le(&mut out, 0);
        write_u16_le(&mut out, total_entries);
        write_u16_le(&mut out, total_entries);
        write_u32_le(&mut out, cd_size);
        write_u32_le(&mut out, cd_offset);
        write_u16_le(&mut out, archive_comment_len);
        out.extend_from_slice(&self.archive_comment);

        Ok(out)
    }

    /// Build a brand-new deterministic ZIP archive from `(name, bytes, compress)` tuples.
    #[cfg(test)]
    pub(super) fn build_from_parts<'a>(
        parts: impl IntoIterator<Item = (&'a str, &'a [u8], bool)>,
    ) -> OfficeResult<Vec<u8>> {
        let mut entries = Vec::new();
        let mut index_by_name = BTreeMap::new();
        for (name, data, compress) in parts {
            let (method, compressed) = if compress {
                let d = deflate_raw(data);
                if d.len() < data.len() {
                    (METHOD_DEFLATE, d)
                } else {
                    (METHOD_STORE, data.to_vec())
                }
            } else {
                (METHOD_STORE, data.to_vec())
            };
            let idx = entries.len();
            index_by_name.insert(name.to_owned(), idx);
            entries.push(ZipEntry {
                name: name.to_owned(),
                version_made_by: 20,
                version_needed: if method == METHOD_DEFLATE { 20 } else { 10 },
                flags: 0x0800, // UTF-8 filename flag
                compression_method: method,
                mod_time: 0,
                mod_date: 0x5996, // 2024-12-22 deterministic DOS date
                crc32: crc32(data),
                compressed_size: compressed.len() as u32,
                uncompressed_size: data.len() as u32,
                local_extra: Vec::new(),
                central_extra: Vec::new(),
                comment: Vec::new(),
                internal_attr: 0,
                external_attr: 0,
                compressed_data: compressed,
            });
        }
        Self {
            entries,
            index_by_name,
            archive_comment: Vec::new(),
        }
        .write_bytes()
    }
}

fn find_eocd(bytes: &[u8]) -> OfficeResult<usize> {
    let min_offset = bytes.len().saturating_sub(22 + 65_535);
    let mut pos = bytes.len() - 22;
    loop {
        if read_u32_le(bytes, pos)? == EOCD_SIG {
            let comment_len = read_u16_le(bytes, pos + 20)? as usize;
            if pos + 22 + comment_len == bytes.len() {
                return Ok(pos);
            }
        }
        if pos == min_offset {
            break;
        }
        pos -= 1;
    }
    Err(OfficeError::malformed(
        FormatKind::Xlsx,
        "Missing ZIP End of Central Directory record",
    ))
}

fn inflate_entry(entry: &ZipEntry, max_uncompressed: u64) -> OfficeResult<Vec<u8>> {
    let data = match entry.compression_method {
        METHOD_STORE => {
            if (entry.compressed_data.len() as u64) > max_uncompressed {
                return Err(OfficeError::resource_limit(
                    Some(FormatKind::Xlsx),
                    format!(
                        "Archive part '{}' exceeds uncompressed size limit ({max_uncompressed} bytes)",
                        entry.name
                    ),
                ));
            }
            entry.compressed_data.clone()
        }
        METHOD_DEFLATE => inflate_raw(&entry.compressed_data, max_uncompressed, &entry.name)?,
        other => {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!(
                    "Unsupported ZIP compression method {other} for '{}'",
                    entry.name
                ),
            ));
        }
    };

    if data.len() != entry.uncompressed_size as usize {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!(
                "Uncompressed size mismatch for '{}': header {}, actual {}",
                entry.name,
                entry.uncompressed_size,
                data.len()
            ),
        ));
    }
    let actual_crc = crc32(&data);
    if actual_crc != entry.crc32 {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!(
                "CRC-32 mismatch for '{}': expected {:#010x}, got {:#010x}",
                entry.name, entry.crc32, actual_crc
            ),
        ));
    }
    Ok(data)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> OfficeResult<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| OfficeError::malformed(FormatKind::Xlsx, "Unexpected end of ZIP archive"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> OfficeResult<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| OfficeError::malformed(FormatKind::Xlsx, "Unexpected end of ZIP archive"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn write_u16_le(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_u32_le(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

// ---------------------------------------------------------------------------
// IEEE 802.3 CRC-32
// ---------------------------------------------------------------------------

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    !crc
}

// ---------------------------------------------------------------------------
// RFC 1951 Inflate (stored, fixed Huffman, dynamic Huffman) with output cap
// ---------------------------------------------------------------------------

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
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
const CODE_LEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
    bit_count: u32,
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

    fn ensure_bits(&mut self, n: u32) -> bool {
        while self.bit_count < n && self.byte_pos < self.data.len() {
            self.bit_buf |= u64::from(self.data[self.byte_pos]) << self.bit_count;
            self.byte_pos += 1;
            self.bit_count += 8;
        }
        self.bit_count >= n
    }

    fn read_bits(&mut self, n: u32, entry_name: &str) -> OfficeResult<u32> {
        if n == 0 {
            return Ok(0);
        }
        if !self.ensure_bits(n) {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Truncated DEFLATE stream in '{entry_name}'"),
            ));
        }
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bit_count % 8;
        self.bit_buf >>= drop_bits;
        self.bit_count -= drop_bits;
    }

    fn read_aligned_bytes(&mut self, len: usize, entry_name: &str) -> OfficeResult<Vec<u8>> {
        self.align_byte();
        let mut out = Vec::with_capacity(len);
        while out.len() < len && self.bit_count >= 8 {
            out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
        let remaining = len - out.len();
        if self.byte_pos + remaining > self.data.len() {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Truncated stored DEFLATE block in '{entry_name}'"),
            ));
        }
        out.extend_from_slice(&self.data[self.byte_pos..self.byte_pos + remaining]);
        self.byte_pos += remaining;
        Ok(out)
    }
}

struct HuffmanTree {
    counts: [u16; 16],
    symbols: Vec<u16>,
    max_bits: usize,
}

impl HuffmanTree {
    fn from_lengths(
        lengths: &[u8],
        allow_empty_or_single: bool,
        entry_name: &str,
    ) -> OfficeResult<Self> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0usize;
        let mut total = 0usize;
        for &len in lengths {
            let l = len as usize;
            if l > 15 {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Invalid Huffman code length {l} in '{entry_name}'"),
                ));
            }
            if l > 0 {
                counts[l] = counts[l].saturating_add(1);
                max_bits = max_bits.max(l);
                total += 1;
            }
        }
        if total == 0 {
            if allow_empty_or_single {
                return Ok(Self {
                    counts,
                    symbols: Vec::new(),
                    max_bits: 0,
                });
            }
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Empty Huffman table in '{entry_name}'"),
            ));
        }

        // Check oversubscription / completeness per RFC 1951.
        let mut left: i32 = 1;
        for &c in &counts[1..=max_bits] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Oversubscribed Huffman tree in '{entry_name}'"),
                ));
            }
        }
        if left > 0 && !(allow_empty_or_single && total == 1 && max_bits == 1) {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Incomplete Huffman tree in '{entry_name}'"),
            ));
        }

        let mut offsets = [0usize; 16];
        let mut sum = 0usize;
        for bits in 1..=max_bits {
            offsets[bits] = sum;
            sum += counts[bits] as usize;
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

    fn decode(&self, reader: &mut BitReader<'_>, entry_name: &str) -> OfficeResult<u16> {
        if self.max_bits == 0 {
            return Err(OfficeError::malformed(
                FormatKind::Xlsx,
                format!("Attempted decode against empty Huffman tree in '{entry_name}'"),
            ));
        }
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: usize = 0;
        for len in 1..=self.max_bits {
            let bit = reader.read_bits(1, entry_name)? as i32;
            code |= bit;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Invalid Huffman symbol in '{entry_name}'"),
        ))
    }
}

fn fixed_huffman_trees(entry_name: &str) -> OfficeResult<(HuffmanTree, HuffmanTree)> {
    let mut lit_lengths = [0u8; 288];
    lit_lengths[..=143].fill(8);
    lit_lengths[144..=255].fill(9);
    lit_lengths[256..=279].fill(7);
    lit_lengths[280..=287].fill(8);
    let dist_lengths = [5u8; 32];
    Ok((
        HuffmanTree::from_lengths(&lit_lengths, false, entry_name)?,
        HuffmanTree::from_lengths(&dist_lengths, false, entry_name)?,
    ))
}

pub(super) fn inflate_raw(
    input: &[u8],
    max_uncompressed: u64,
    entry_name: &str,
) -> OfficeResult<Vec<u8>> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::new();
    let max_len = usize::try_from(max_uncompressed).unwrap_or(usize::MAX);

    loop {
        let bfinal = reader.read_bits(1, entry_name)?;
        let btype = reader.read_bits(2, entry_name)?;

        match btype {
            0 => {
                let hdr = reader.read_aligned_bytes(4, entry_name)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err(OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("Corrupted stored DEFLATE block length in '{entry_name}'"),
                    ));
                }
                if out.len().saturating_add(len) > max_len {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Xlsx),
                        format!(
                            "Archive part '{entry_name}' exceeds uncompressed size limit ({max_uncompressed} bytes)"
                        ),
                    ));
                }
                let block = reader.read_aligned_bytes(len, entry_name)?;
                out.extend_from_slice(&block);
            }
            1 | 2 => {
                let (lit_tree, dist_tree) = if btype == 1 {
                    fixed_huffman_trees(entry_name)?
                } else {
                    read_dynamic_trees(&mut reader, entry_name)?
                };
                loop {
                    let sym = lit_tree.decode(&mut reader, entry_name)?;
                    if sym < 256 {
                        if out.len() >= max_len {
                            return Err(OfficeError::resource_limit(
                                Some(FormatKind::Xlsx),
                                format!(
                                    "Archive part '{entry_name}' exceeds uncompressed size limit ({max_uncompressed} bytes)"
                                ),
                            ));
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let len_idx = (sym - 257) as usize;
                        let extra_len = reader
                            .read_bits(u32::from(LENGTH_EXTRA[len_idx]), entry_name)?
                            as usize;
                        let match_len = usize::from(LENGTH_BASE[len_idx]) + extra_len;

                        let dist_sym = dist_tree.decode(&mut reader, entry_name)? as usize;
                        if dist_sym >= 30 {
                            return Err(OfficeError::malformed(
                                FormatKind::Xlsx,
                                format!(
                                    "Invalid DEFLATE distance code {dist_sym} in '{entry_name}'"
                                ),
                            ));
                        }
                        let extra_dist =
                            reader.read_bits(u32::from(DIST_EXTRA[dist_sym]), entry_name)? as usize;
                        let dist = usize::from(DIST_BASE[dist_sym]) + extra_dist;

                        if dist == 0 || dist > out.len() {
                            return Err(OfficeError::malformed(
                                FormatKind::Xlsx,
                                format!("DEFLATE back-reference out of bounds in '{entry_name}'"),
                            ));
                        }
                        if out.len().saturating_add(match_len) > max_len {
                            return Err(OfficeError::resource_limit(
                                Some(FormatKind::Xlsx),
                                format!(
                                    "Archive part '{entry_name}' exceeds uncompressed size limit ({max_uncompressed} bytes)"
                                ),
                            ));
                        }
                        for _ in 0..match_len {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    } else {
                        return Err(OfficeError::malformed(
                            FormatKind::Xlsx,
                            format!("Invalid DEFLATE literal/length code {sym} in '{entry_name}'"),
                        ));
                    }
                }
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Reserved DEFLATE block type 3 in '{entry_name}'"),
                ));
            }
        }

        if bfinal != 0 {
            break;
        }
    }

    Ok(out)
}

fn read_dynamic_trees(
    reader: &mut BitReader<'_>,
    entry_name: &str,
) -> OfficeResult<(HuffmanTree, HuffmanTree)> {
    let hlit = reader.read_bits(5, entry_name)? as usize + 257;
    let hdist = reader.read_bits(5, entry_name)? as usize + 1;
    let hclen = reader.read_bits(4, entry_name)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Invalid dynamic Huffman header counts in '{entry_name}'"),
        ));
    }

    let mut code_len_lengths = [0u8; 19];
    for &idx in &CODE_LEN_ORDER[..hclen] {
        code_len_lengths[idx] = reader.read_bits(3, entry_name)? as u8;
    }
    let code_len_tree = HuffmanTree::from_lengths(&code_len_lengths, true, entry_name)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = code_len_tree.decode(reader, entry_name)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let Some(&prev) = lengths.last() else {
                    return Err(OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("DEFLATE repeat code 16 with no previous length in '{entry_name}'"),
                    ));
                };
                let rep = reader.read_bits(2, entry_name)? as usize + 3;
                if lengths.len() + rep > total {
                    return Err(OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("DEFLATE code length repeat overflow in '{entry_name}'"),
                    ));
                }
                lengths.resize(lengths.len() + rep, prev);
            }
            17 => {
                let rep = reader.read_bits(3, entry_name)? as usize + 3;
                if lengths.len() + rep > total {
                    return Err(OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("DEFLATE zero-length repeat overflow in '{entry_name}'"),
                    ));
                }
                lengths.resize(lengths.len() + rep, 0);
            }
            18 => {
                let rep = reader.read_bits(7, entry_name)? as usize + 11;
                if lengths.len() + rep > total {
                    return Err(OfficeError::malformed(
                        FormatKind::Xlsx,
                        format!("DEFLATE long zero-length repeat overflow in '{entry_name}'"),
                    ));
                }
                lengths.resize(lengths.len() + rep, 0);
            }
            _ => {
                return Err(OfficeError::malformed(
                    FormatKind::Xlsx,
                    format!("Invalid DEFLATE code-length symbol {sym} in '{entry_name}'"),
                ));
            }
        }
    }

    if lengths[256] == 0 {
        return Err(OfficeError::malformed(
            FormatKind::Xlsx,
            format!("Dynamic Huffman table missing end-of-block symbol in '{entry_name}'"),
        ));
    }

    let lit_tree = HuffmanTree::from_lengths(&lengths[..hlit], false, entry_name)?;
    let dist_tree = HuffmanTree::from_lengths(&lengths[hlit..], true, entry_name)?;
    Ok((lit_tree, dist_tree))
}

// ---------------------------------------------------------------------------
// RFC 1951 Deflate (LZ77 + Fixed Huffman encoder)
// ---------------------------------------------------------------------------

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

    fn write_bits_lsb(&mut self, value: u32, count: u32) {
        self.bit_buf |= u64::from(value) << self.bit_count;
        self.bit_count += count;
        while self.bit_count >= 8 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    fn write_bits_msb(&mut self, value: u32, count: u32) {
        let mut rev = 0u32;
        for i in 0..count {
            if (value >> (count - 1 - i)) & 1 != 0 {
                rev |= 1 << i;
            }
        }
        self.write_bits_lsb(rev, count);
    }

    fn write_fixed_lit_len(&mut self, sym: u16) {
        match sym {
            0..=143 => self.write_bits_msb(u32::from(sym) + 0x30, 8),
            144..=255 => self.write_bits_msb(u32::from(sym - 144) + 0x190, 9),
            256..=279 => self.write_bits_msb(u32::from(sym - 256), 7),
            280..=287 => self.write_bits_msb(u32::from(sym - 280) + 0xC0, 8),
            _ => unreachable!("invalid fixed Huffman literal/length symbol"),
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.out.push((self.bit_buf & 0xFF) as u8);
        }
        self.out
    }
}

pub(super) fn deflate_raw(input: &[u8]) -> Vec<u8> {
    let mut writer = BitWriter::new(input.len() / 2 + 16);
    // Final block (1) + Fixed Huffman (01 -> LSB-first value 1 in 2 bits).
    writer.write_bits_lsb(1, 1);
    writer.write_bits_lsb(1, 2);

    const HASH_BITS: usize = 12;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    let mut head = [u32::MAX; HASH_SIZE];
    let mut i = 0usize;

    while i < input.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        if i + 3 <= input.len() {
            let h = hash3(input[i], input[i + 1], input[i + 2]);
            let prev = head[h];
            head[h] = i as u32;
            if prev != u32::MAX {
                let prev_idx = prev as usize;
                let dist = i - prev_idx;
                if (1..=32_768).contains(&dist) {
                    let max_len = (input.len() - i).min(258);
                    let mut mlen = 0usize;
                    while mlen < max_len && input[prev_idx + mlen] == input[i + mlen] {
                        mlen += 1;
                    }
                    if mlen >= 3 {
                        best_len = mlen;
                        best_dist = dist;
                    }
                }
            }
        }

        if best_len >= 3 {
            let (len_sym, len_extra_val, len_extra_bits) = encode_length(best_len);
            writer.write_fixed_lit_len(len_sym);
            if len_extra_bits > 0 {
                writer.write_bits_lsb(len_extra_val, len_extra_bits);
            }
            let (dist_sym, dist_extra_val, dist_extra_bits) = encode_distance(best_dist);
            writer.write_bits_msb(u32::from(dist_sym), 5);
            if dist_extra_bits > 0 {
                writer.write_bits_lsb(dist_extra_val, dist_extra_bits);
            }
            // Populate hash entries for skipped positions (bounded to short matches for speed).
            let end = (i + best_len).min(input.len().saturating_sub(2));
            for pos in (i + 1)..end.min(i + 16) {
                let h = hash3(input[pos], input[pos + 1], input[pos + 2]);
                head[h] = pos as u32;
            }
            i += best_len;
        } else {
            writer.write_fixed_lit_len(u16::from(input[i]));
            i += 1;
        }
    }

    writer.write_fixed_lit_len(256); // End of block
    writer.finish()
}

fn hash3(a: u8, b: u8, c: u8) -> usize {
    let v = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
    ((v.wrapping_mul(2_654_435_761)) >> 20) as usize & 0xFFF
}

fn encode_length(len: usize) -> (u16, u32, u32) {
    for idx in (0..LENGTH_BASE.len()).rev() {
        let base = usize::from(LENGTH_BASE[idx]);
        if len >= base {
            return (
                257 + idx as u16,
                (len - base) as u32,
                u32::from(LENGTH_EXTRA[idx]),
            );
        }
    }
    unreachable!("length must be in 3..=258")
}

fn encode_distance(dist: usize) -> (u16, u32, u32) {
    for idx in (0..DIST_BASE.len()).rev() {
        let base = usize::from(DIST_BASE[idx]);
        if dist >= base {
            return (idx as u16, (dist - base) as u32, u32::from(DIST_EXTRA[idx]));
        }
    }
    unreachable!("distance must be in 1..=32768")
}
