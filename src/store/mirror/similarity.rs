//! Reformed Agent, hermes-tools/src/backends/file/similarity.rs
//! 55c54496cd0cc8c1352593de6758a9d0cb9f23b0. MIT, see packaging/source-licenses/Reformed-Agent.txt.
//! The sequence and threshold functions are unchanged. File-patch routines omitted.

/// Compute the sequence similarity ratio `2 * LCS(a, b) / (|a| + |b|)` over
/// Unicode scalar values, returning a value in `0.0..=1.0`.
#[must_use]
pub(super) fn sequence_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }

    let (common_chars, a_mid, b_mid) = trim_common_edges(a, b);
    if a_mid.is_empty() || b_mid.is_empty() {
        let total_len = 2 * common_chars + a_mid.chars().count() + b_mid.chars().count();
        return similarity_ratio(common_chars, total_len);
    }

    let a_chars: Vec<char> = a_mid.chars().collect();
    let b_chars: Vec<char> = b_mid.chars().collect();
    let total_len = 2 * common_chars + a_chars.len() + b_chars.len();
    let lcs_len = common_chars + lcs_length(&a_chars, &b_chars);
    similarity_ratio(lcs_len, total_len)
}

/// Returns `true` when `sequence_similarity(a, b) >= min_threshold`, skipping
/// the quadratic LCS dynamic program whenever exact upper bounds rule out a match.
#[must_use]
pub(super) fn sequence_similarity_at_least(a: &str, b: &str, min_threshold: f64) -> bool {
    if let Some(decided) = trivial_threshold_result(a, b, min_threshold) {
        return decided;
    }
    if !upper_bounds_allow(a, b, min_threshold) {
        return false;
    }
    sequence_similarity(a, b) >= min_threshold
}

/// Exact O(1) upper-bound check on character counts `a_chars` and `b_chars`.
///
/// Since `LCS(a, b) <= min(|a|, |b|)`, the true similarity cannot exceed
/// `2 * min(|a|, |b|) / (|a| + |b|)`.
#[must_use]
pub(super) fn length_upper_bound_meets(a_chars: usize, b_chars: usize, min_threshold: f64) -> bool {
    let total = a_chars.saturating_add(b_chars);
    if total == 0 {
        return 1.0 >= min_threshold;
    }
    similarity_ratio(a_chars.min(b_chars), total) >= min_threshold
}

fn similarity_ratio(matches: usize, total_len: usize) -> f64 {
    (2.0 * matches as f64) / total_len as f64
}

fn trivial_threshold_result(a: &str, b: &str, min_threshold: f64) -> Option<bool> {
    if !(0.0..=1.0).contains(&min_threshold) {
        return Some(min_threshold < 0.0);
    }
    if min_threshold <= 0.0 || a == b {
        return Some(true);
    }
    if min_threshold >= 1.0 || a.is_empty() || b.is_empty() {
        return Some(false);
    }
    None
}

/// Exact O(1) upper-bound check using UTF-8 byte lengths.
///
/// Every UTF-8 scalar value encodes to 1..=4 bytes, so a string of `b` bytes has
/// between `ceil(b / 4)` and `b` characters. Whenever `ceil(max_bytes / 4) > min_bytes`,
/// `2 * min_bytes / (min_bytes + ceil(max_bytes / 4))` upper-bounds the true ratio.
fn byte_length_upper_bound_meets(a_bytes: usize, b_bytes: usize, min_threshold: f64) -> bool {
    let min_bytes = a_bytes.min(b_bytes);
    let max_bytes = a_bytes.max(b_bytes);
    let max_min_chars = max_bytes.div_ceil(4);
    if max_min_chars <= min_bytes {
        return true;
    }
    similarity_ratio(min_bytes, min_bytes.saturating_add(max_min_chars)) >= min_threshold
}

fn upper_bounds_allow(a: &str, b: &str, min_threshold: f64) -> bool {
    if !byte_length_upper_bound_meets(a.len(), b.len(), min_threshold) {
        return false;
    }
    if a.is_ascii() && b.is_ascii() {
        return ascii_upper_bounds_allow(a.as_bytes(), b.as_bytes(), min_threshold);
    }
    length_upper_bound_meets(a.chars().count(), b.chars().count(), min_threshold)
}

fn ascii_upper_bounds_allow(a: &[u8], b: &[u8], min_threshold: f64) -> bool {
    if !length_upper_bound_meets(a.len(), b.len(), min_threshold) {
        return false;
    }
    let overlap = ascii_multiset_overlap(a, b);
    similarity_ratio(overlap, a.len().saturating_add(b.len())) >= min_threshold
}

fn ascii_multiset_overlap(a: &[u8], b: &[u8]) -> usize {
    let mut counts = [0usize; 256];
    for &byte in a {
        counts[usize::from(byte)] += 1;
    }
    let mut overlap = 0usize;
    for &byte in b {
        let slot = &mut counts[usize::from(byte)];
        if *slot > 0 {
            *slot -= 1;
            overlap += 1;
        }
    }
    overlap
}

fn trim_common_edges<'a, 'b>(a: &'a str, b: &'b str) -> (usize, &'a str, &'b str) {
    let mut prefix_chars = 0usize;
    let mut prefix_bytes = 0usize;
    let prefix_pairs = a.chars().zip(b.chars());
    for (ca, cb) in prefix_pairs {
        if ca != cb {
            break;
        }
        prefix_chars += 1;
        prefix_bytes += ca.len_utf8();
    }

    let a_rest = &a[prefix_bytes..];
    let b_rest = &b[prefix_bytes..];

    let mut suffix_chars = 0usize;
    let mut suffix_bytes = 0usize;
    let suffix_pairs = a_rest.chars().rev().zip(b_rest.chars().rev());
    for (ca, cb) in suffix_pairs {
        if ca != cb {
            break;
        }
        suffix_chars += 1;
        suffix_bytes += ca.len_utf8();
    }

    let a_mid = &a_rest[..a_rest.len() - suffix_bytes];
    let b_mid = &b_rest[..b_rest.len() - suffix_bytes];
    (prefix_chars + suffix_chars, a_mid, b_mid)
}

/// Longest common subsequence length using O(min(|a|, |b|)) memory.
fn lcs_length(a: &[char], b: &[char]) -> usize {
    let (outer, inner) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut row = vec![0usize; inner.len() + 1];
    for &ch_a in outer {
        let mut prev_diag = 0usize;
        for (j, &ch_b) in inner.iter().enumerate() {
            let saved = row[j + 1];
            row[j + 1] = if ch_a == ch_b {
                prev_diag + 1
            } else {
                saved.max(row[j])
            };
            prev_diag = saved;
        }
    }
    row[inner.len()]
}
