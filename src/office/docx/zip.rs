//! Pure-Rust OOXML ZIP archive reader and byte-preserving writer.
//!
//! Enforces [`PackageLimits`] *during* inflation (entry count, duplicate names,
//! unsafe paths, per-part size, total size, compression ratio, encryption rejection)
//! and preserves untouched ZIP members' exact compressed bytes, CRC-32, method,
//! timestamps, extra fields, and attributes on round-trip writes.

use crate::office::capability::{FormatKind, Limitation, LimitationSeverity, PackageLimits};
use crate::office::docx::deflate::{crc32, deflate_fixed, inflate_bounded};
use crate::office::error::{OfficeError, OfficeResult};
use std::collections::{BTreeMap, BTreeSet};

const SIG_LOCAL_HEADER: u32 = 0x0403_4B50;
const SIG_CENTRAL_HEADER: u32 = 0x0201_4B50;
const SIG_EOCD: u32 = 0x0605_4B50;

pub(super) const METHOD_STORED: u16 = 0;
pub(super) const METHOD_DEFLATE: u16 = 8;

/// One member inside a parsed OOXML ZIP archive.
#[derive(Clone, Debug)]
pub(super) struct ZipMember {
    pub name: String,
    pub version_made_by: u16,
    pub version_needed: u16,
    pub flags: u16,
    pub method: u16,
    pub mod_time: u16,
    pub mod_date: u16,
    pub crc32: u32,
    pub uncompressed_size: u32,
    pub local_extra: Vec<u8>,
    pub cd_extra: Vec<u8>,
    pub comment: Vec<u8>,
    pub internal_attrs: u16,
    pub external_attrs: u32,
    /// Original raw compressed payload preserved verbatim when untouched.
    pub raw_compressed: Vec<u8>,
    /// Verified uncompressed bytes.
    pub uncompressed: Vec<u8>,
}

/// Parsed OOXML ZIP archive maintaining exact member ordering.
#[derive(Clone, Debug)]
pub(super) struct ZipArchive {
    pub members: Vec<ZipMember>,
    pub comment: Vec<u8>,
}

impl ZipArchive {
    /// Parse and validate a ZIP archive under `limits`.
    pub(super) fn parse(bytes: &[u8], limits: &PackageLimits) -> OfficeResult<Self> {
        let eocd_offset = find_eocd(bytes)?;
        let disk_num = read_u16(bytes, eocd_offset + 4)?;
        let cd_disk = read_u16(bytes, eocd_offset + 6)?;
        let entries_on_disk = read_u16(bytes, eocd_offset + 8)?;
        let total_entries = read_u16(bytes, eocd_offset + 10)?;
        let cd_size = read_u32(bytes, eocd_offset + 12)?;
        let cd_offset = read_u32(bytes, eocd_offset + 16)?;
        let comment_len = usize::from(read_u16(bytes, eocd_offset + 20)?);

        if disk_num != 0 || cd_disk != 0 || entries_on_disk != total_entries {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "Multi-disk ZIP archives are not supported",
            ));
        }
        if total_entries == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
            return Err(OfficeError::resource_limit(
                Some(FormatKind::Docx),
                "ZIP64 archives exceed bounded OOXML limits",
            ));
        }

        let entry_count = usize::from(total_entries);
        limits.check_entry_count(FormatKind::Docx, entry_count)?;

        let cd_start = cd_offset as usize;
        let cd_end = cd_start.checked_add(cd_size as usize).ok_or_else(|| {
            OfficeError::malformed(FormatKind::Docx, "ZIP central directory bounds overflow")
        })?;
        if cd_end > eocd_offset || cd_end > bytes.len() {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "ZIP central directory extends past end-of-central-directory record",
            ));
        }
        let comment_start = eocd_offset + 22;
        let comment_end = comment_start + comment_len;
        if comment_end != bytes.len() {
            return Err(OfficeError::malformed(
                FormatKind::Docx,
                "ZIP end-of-central-directory comment length mismatch",
            ));
        }
        let archive_comment = bytes[comment_start..comment_end].to_vec();

        let mut pos = cd_start;
        let mut members = Vec::with_capacity(entry_count.min(256));
        let mut seen_exact = BTreeSet::new();
        let mut seen_lower = BTreeSet::new();
        let mut total_compressed: u64 = 0;
        let mut total_uncompressed: u64 = 0;

        for _ in 0..entry_count {
            if pos + 46 > cd_end {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "Truncated ZIP central directory header",
                ));
            }
            if read_u32(bytes, pos)? != SIG_CENTRAL_HEADER {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "Invalid ZIP central directory signature",
                ));
            }

            let version_made_by = read_u16(bytes, pos + 4)?;
            let version_needed = read_u16(bytes, pos + 6)?;
            let flags = read_u16(bytes, pos + 8)?;
            let method = read_u16(bytes, pos + 10)?;
            let mod_time = read_u16(bytes, pos + 12)?;
            let mod_date = read_u16(bytes, pos + 14)?;
            let expected_crc = read_u32(bytes, pos + 16)?;
            let comp_size = read_u32(bytes, pos + 20)?;
            let uncomp_size = read_u32(bytes, pos + 24)?;
            let name_len = usize::from(read_u16(bytes, pos + 28)?);
            let cd_extra_len = usize::from(read_u16(bytes, pos + 30)?);
            let entry_comment_len = usize::from(read_u16(bytes, pos + 32)?);
            let internal_attrs = read_u16(bytes, pos + 36)?;
            let external_attrs = read_u32(bytes, pos + 38)?;
            let local_offset = read_u32(bytes, pos + 42)? as usize;

            let name_start = pos + 46;
            let name_end = name_start + name_len;
            let cd_extra_end = name_end + cd_extra_len;
            let entry_comment_end = cd_extra_end + entry_comment_len;
            if entry_comment_end > cd_end {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    "ZIP central directory variable fields exceed central directory",
                ));
            }

            let name = std::str::from_utf8(&bytes[name_start..name_end])
                .map_err(|e| {
                    OfficeError::malformed(
                        FormatKind::Docx,
                        format!("ZIP entry name is not valid UTF-8: {e}"),
                    )
                })?
                .to_owned();

            PackageLimits::validate_archive_entry_name(&name)
                .map_err(|e| e.with_format(FormatKind::Docx))?;

            if !seen_exact.insert(name.clone()) || !seen_lower.insert(name.to_ascii_lowercase()) {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Duplicate ZIP entry name '{name}'"),
                ));
            }

            if flags & 0x0001 != 0 {
                return Err(OfficeError::format_limitation(
                    FormatKind::Docx,
                    Limitation::new(
                        "docx_encrypted_unsupported",
                        "Encrypted OOXML package",
                        LimitationSeverity::Blocking,
                        "Password-protected or encrypted DOCX packages are not supported.",
                    )
                    .with_fallback("Decrypt or save an unencrypted copy before reading"),
                ));
            }

            if method != METHOD_STORED && method != METHOD_DEFLATE {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Unsupported ZIP compression method {method} for entry '{name}'"),
                ));
            }

            // Pre-check declared sizes before reading local payload.
            limits.check_part(
                FormatKind::Docx,
                &name,
                u64::from(comp_size),
                u64::from(uncomp_size),
            )?;

            // Validate matching Local File Header.
            if local_offset + 30 > cd_start {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Invalid local header offset for ZIP entry '{name}'"),
                ));
            }
            if read_u32(bytes, local_offset)? != SIG_LOCAL_HEADER {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("Invalid local file header signature for '{name}'"),
                ));
            }
            let local_name_len = usize::from(read_u16(bytes, local_offset + 26)?);
            let local_extra_len = usize::from(read_u16(bytes, local_offset + 28)?);
            let local_name_start = local_offset + 30;
            let local_name_end = local_name_start + local_name_len;
            let local_extra_end = local_name_end + local_extra_len;
            let data_end = local_extra_end
                .checked_add(comp_size as usize)
                .ok_or_else(|| {
                    OfficeError::malformed(FormatKind::Docx, "ZIP entry payload bounds overflow")
                })?;
            if data_end > cd_start {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("ZIP entry '{name}' payload extends past central directory"),
                ));
            }
            if &bytes[local_name_start..local_name_end] != name.as_bytes() {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!("ZIP local header name does not match central directory for '{name}'"),
                ));
            }

            let raw_compressed = bytes[local_extra_end..data_end].to_vec();
            let remaining_budget = limits
                .max_total_uncompressed_bytes
                .saturating_sub(total_uncompressed);
            let decode_cap = limits.max_part_bytes.min(remaining_budget);
            let decode_cap_usize = usize::try_from(decode_cap).unwrap_or(usize::MAX);

            let uncompressed = match method {
                METHOD_STORED => {
                    if comp_size != uncomp_size {
                        return Err(OfficeError::malformed(
                            FormatKind::Docx,
                            format!("Stored ZIP entry '{name}' has mismatched sizes"),
                        ));
                    }
                    if raw_compressed.len() > decode_cap_usize {
                        return Err(OfficeError::resource_limit(
                            Some(FormatKind::Docx),
                            format!("ZIP entry '{name}' exceeds uncompressed size limit"),
                        ));
                    }
                    raw_compressed.clone()
                }
                METHOD_DEFLATE => inflate_bounded(&raw_compressed, decode_cap_usize)?,
                _ => unreachable!("checked above"),
            };

            // Verify actual decoded length and CRC-32 against header declarations.
            if uncompressed.len() as u64 != u64::from(uncomp_size) {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!(
                        "ZIP entry '{name}' decoded to {} bytes, expected {uncomp_size}",
                        uncompressed.len()
                    ),
                ));
            }
            let actual_crc = crc32(&uncompressed);
            if actual_crc != expected_crc {
                return Err(OfficeError::malformed(
                    FormatKind::Docx,
                    format!(
                        "CRC-32 mismatch for ZIP entry '{name}' (expected {expected_crc:#010x}, got {actual_crc:#010x})"
                    ),
                ));
            }

            // Re-validate actual sizes and cumulative totals against PackageLimits.
            limits.check_part(
                FormatKind::Docx,
                &name,
                raw_compressed.len() as u64,
                uncompressed.len() as u64,
            )?;
            total_compressed = total_compressed.saturating_add(raw_compressed.len() as u64);
            total_uncompressed = total_uncompressed.saturating_add(uncompressed.len() as u64);
            limits.check_total(FormatKind::Docx, total_compressed, total_uncompressed)?;

            members.push(ZipMember {
                name,
                version_made_by,
                version_needed,
                flags,
                method,
                mod_time,
                mod_date,
                crc32: expected_crc,
                uncompressed_size: uncomp_size,
                local_extra: bytes[local_name_end..local_extra_end].to_vec(),
                cd_extra: bytes[name_end..cd_extra_end].to_vec(),
                comment: bytes[cd_extra_end..entry_comment_end].to_vec(),
                internal_attrs,
                external_attrs,
                raw_compressed,
                uncompressed,
            });

            pos = entry_comment_end;
        }

        Ok(Self {
            members,
            comment: archive_comment,
        })
    }

    /// Look up a ZIP member by exact entry name.
    pub(super) fn get(&self, name: &str) -> Option<&ZipMember> {
        self.members.iter().find(|m| m.name == name)
    }

    /// Rebuild the ZIP archive replacing only entries present in `replacements`.
    ///
    /// Every untouched entry keeps its exact original compressed payload, CRC-32,
    /// method, timestamps, extra fields, and attributes.
    pub(super) fn write_with_replacements(
        &self,
        replacements: &BTreeMap<String, Vec<u8>>,
    ) -> OfficeResult<Vec<u8>> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for member in &self.members {
            let local_offset = u32::try_from(out.len()).map_err(|_| {
                OfficeError::resource_limit(
                    Some(FormatKind::Docx),
                    "Updated ZIP archive exceeds 4 GiB offset limit",
                )
            })?;

            let (flags, method, entry_crc, comp_bytes, uncomp_len) =
                if let Some(new_uncompressed) = replacements.get(&member.name) {
                    let crc = crc32(new_uncompressed);
                    let uncomp_u32 = u32::try_from(new_uncompressed.len()).map_err(|_| {
                        OfficeError::resource_limit(
                            Some(FormatKind::Docx),
                            "Updated ZIP member exceeds 4 GiB limit",
                        )
                    })?;
                    let (chosen_method, payload) = if member.method == METHOD_STORED {
                        (METHOD_STORED, new_uncompressed.clone())
                    } else {
                        let deflated = deflate_fixed(new_uncompressed);
                        if deflated.len() < new_uncompressed.len() {
                            (METHOD_DEFLATE, deflated)
                        } else {
                            (METHOD_STORED, new_uncompressed.clone())
                        }
                    };
                    // Clear bit 3 (data descriptor) because sizes & CRC are written directly in LFH.
                    let clean_flags =
                        (member.flags & !0x0008) | if member.name.is_ascii() { 0 } else { 0x0800 };
                    (clean_flags, chosen_method, crc, payload, uncomp_u32)
                } else {
                    // Untouched member: preserve exact original compressed payload and CRC.
                    let clean_flags = member.flags & !0x0008;
                    (
                        clean_flags,
                        member.method,
                        member.crc32,
                        member.raw_compressed.clone(),
                        member.uncompressed_size,
                    )
                };

            let comp_len = u32::try_from(comp_bytes.len()).map_err(|_| {
                OfficeError::resource_limit(
                    Some(FormatKind::Docx),
                    "Compressed ZIP member exceeds 4 GiB limit",
                )
            })?;
            let name_bytes = member.name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Docx, "ZIP member name exceeds u16 length")
            })?;
            let local_extra_len = u16::try_from(member.local_extra.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Docx, "ZIP local extra field exceeds u16")
            })?;
            let cd_extra_len = u16::try_from(member.cd_extra.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Docx, "ZIP central extra field exceeds u16")
            })?;
            let comment_len = u16::try_from(member.comment.len()).map_err(|_| {
                OfficeError::malformed(FormatKind::Docx, "ZIP member comment exceeds u16")
            })?;

            // Local File Header
            push_u32(&mut out, SIG_LOCAL_HEADER);
            push_u16(&mut out, member.version_needed.max(20));
            push_u16(&mut out, flags);
            push_u16(&mut out, method);
            push_u16(&mut out, member.mod_time);
            push_u16(&mut out, member.mod_date);
            push_u32(&mut out, entry_crc);
            push_u32(&mut out, comp_len);
            push_u32(&mut out, uncomp_len);
            push_u16(&mut out, name_len);
            push_u16(&mut out, local_extra_len);
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&member.local_extra);
            out.extend_from_slice(&comp_bytes);

            // Central Directory File Header
            push_u32(&mut cd, SIG_CENTRAL_HEADER);
            push_u16(&mut cd, member.version_made_by);
            push_u16(&mut cd, member.version_needed.max(20));
            push_u16(&mut cd, flags);
            push_u16(&mut cd, method);
            push_u16(&mut cd, member.mod_time);
            push_u16(&mut cd, member.mod_date);
            push_u32(&mut cd, entry_crc);
            push_u32(&mut cd, comp_len);
            push_u32(&mut cd, uncomp_len);
            push_u16(&mut cd, name_len);
            push_u16(&mut cd, cd_extra_len);
            push_u16(&mut cd, comment_len);
            push_u16(&mut cd, 0); // disk number start
            push_u16(&mut cd, member.internal_attrs);
            push_u32(&mut cd, member.external_attrs);
            push_u32(&mut cd, local_offset);
            cd.extend_from_slice(name_bytes);
            cd.extend_from_slice(&member.cd_extra);
            cd.extend_from_slice(&member.comment);
        }

        let cd_offset = u32::try_from(out.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Docx),
                "Updated ZIP central directory offset exceeds 4 GiB",
            )
        })?;
        let cd_size = u32::try_from(cd.len()).map_err(|_| {
            OfficeError::resource_limit(
                Some(FormatKind::Docx),
                "Updated ZIP central directory exceeds 4 GiB",
            )
        })?;
        let entry_count = u16::try_from(self.members.len()).map_err(|_| {
            OfficeError::resource_limit(Some(FormatKind::Docx), "Too many ZIP entries")
        })?;
        let comment_len = u16::try_from(self.comment.len()).map_err(|_| {
            OfficeError::malformed(FormatKind::Docx, "ZIP archive comment exceeds u16")
        })?;

        out.extend_from_slice(&cd);

        // End of Central Directory
        push_u32(&mut out, SIG_EOCD);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, entry_count);
        push_u16(&mut out, entry_count);
        push_u32(&mut out, cd_size);
        push_u32(&mut out, cd_offset);
        push_u16(&mut out, comment_len);
        out.extend_from_slice(&self.comment);

        Ok(out)
    }

    /// Build a fresh deterministic ZIP archive from `(name, bytes, compress)` entries.
    #[cfg(test)]
    pub(super) fn build_entries(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut members = Vec::new();
        for &(name, data, compress) in entries {
            let entry_crc = crc32(data);
            let (method, raw_compressed) = if compress {
                let d = deflate_fixed(data);
                if d.len() < data.len() {
                    (METHOD_DEFLATE, d)
                } else {
                    (METHOD_STORED, data.to_vec())
                }
            } else {
                (METHOD_STORED, data.to_vec())
            };
            members.push(ZipMember {
                name: name.to_owned(),
                version_made_by: 20,
                version_needed: 20,
                flags: 0,
                method,
                mod_time: 0,
                mod_date: 0x5921, // deterministic 2024-09-01
                crc32: entry_crc,
                uncompressed_size: data.len() as u32,
                local_extra: Vec::new(),
                cd_extra: Vec::new(),
                comment: Vec::new(),
                internal_attrs: 0,
                external_attrs: 0,
                raw_compressed,
                uncompressed: data.to_vec(),
            });
        }
        let archive = Self {
            members,
            comment: Vec::new(),
        };
        archive
            .write_with_replacements(&BTreeMap::new())
            .expect("synthetic zip archive build")
    }
}

fn find_eocd(bytes: &[u8]) -> OfficeResult<usize> {
    if bytes.len() < 22 {
        return Err(OfficeError::malformed(
            FormatKind::Docx,
            "Input is too short to be a valid ZIP archive",
        ));
    }
    let min_start = bytes.len().saturating_sub(22 + 65_535);
    let mut pos = bytes.len() - 22;
    loop {
        if read_u32(bytes, pos)? == SIG_EOCD {
            let comment_len = usize::from(read_u16(bytes, pos + 20)?);
            if pos + 22 + comment_len == bytes.len() {
                return Ok(pos);
            }
        }
        if pos == min_start {
            break;
        }
        pos -= 1;
    }
    Err(OfficeError::malformed(
        FormatKind::Docx,
        "Missing ZIP end-of-central-directory record",
    ))
}

fn read_u16(bytes: &[u8], offset: usize) -> OfficeResult<u16> {
    let slice = bytes.get(offset..offset + 2).ok_or_else(|| {
        OfficeError::malformed(FormatKind::Docx, "Unexpected EOF reading ZIP u16 field")
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> OfficeResult<u32> {
    let slice = bytes.get(offset..offset + 4).ok_or_else(|| {
        OfficeError::malformed(FormatKind::Docx, "Unexpected EOF reading ZIP u32 field")
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
