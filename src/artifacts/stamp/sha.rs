//! The pure content fold behind a stamp.
//!
//! [`content_sha`] is the one fold every stamp name routes through: it sorts the
//! resolved relevant-set entries by `(path, bytes)` and hashes each entry's path
//! and content under fixed-width little-endian length prefixes, so the digest is
//! independent of input order and byte-identical across machines. It is pure —
//! the bytes are handed in; nothing is read.

/// One resolved relevant-set entry: the repo-relative `path` and the `bytes` a
/// stamp folds for it — committed and working-tree content alike.
pub struct ResolvedEntry {
    /// The repo-relative path the bytes belong to.
    pub path: String,
    /// The bytes folded for `path`.
    pub bytes: Vec<u8>,
}

/// The content sha of `entries`: a 64-character lowercase hex BLAKE3 digest.
///
/// Entries are sorted by `(path, bytes)` first, so the same relevant set yields
/// the same digest in any input order. Each entry contributes its path bytes and
/// then its content bytes, each behind a fixed-width little-endian `u64` length
/// prefix — never a host-width or host-endian length — so the digest is stable
/// across machines and no two distinct entries can collide (`("ab", "c")` and
/// `("a", "bc")` differ).
pub fn content_sha(entries: &[ResolvedEntry]) -> String {
    let mut sorted: Vec<&ResolvedEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| (a.path.as_str(), &a.bytes).cmp(&(b.path.as_str(), &b.bytes)));

    let mut hasher = blake3::Hasher::new();
    for entry in sorted {
        hasher.update(&(entry.path.len() as u64).to_le_bytes());
        hasher.update(entry.path.as_bytes());
        hasher.update(&(entry.bytes.len() as u64).to_le_bytes());
        hasher.update(&entry.bytes);
    }
    hasher.finalize().to_hex().to_string()
}
