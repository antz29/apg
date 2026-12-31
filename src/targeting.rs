//! The pure per-stream target-selection decision table.
//!
//! For every stream in play — its claim owns a current snapshot file or it has
//! a stored record — the table decides whether the scan targets that stream
//! (its scanner runs) or skips it with its stored fact set used as-is. Every
//! input is injected in a [`TargetView`] (installed claims, the filtered
//! snapshot, the stored per-language records, the running apg version and each
//! stream's current config digest), so the table is pure and in-memory: no
//! filesystem, git or database access.

use std::collections::BTreeMap;

use crate::frontends::DeclaredStream;
use crate::snapshot::{FileMap, Snapshot, StreamMaps, diff_file_map};

/// One stream's stored target-decision fields: the record values the decision
/// table compares (the stored `apg_version`, `scanner_version` and
/// `config_digest`, plus the stored `file_map` and the stream's own trigger
/// baseline `trigger_map`). The scan driver adapts a stored
/// `cache::LanguageRecord` into this targeting-local view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetRecord {
    /// The apg version that wrote the record.
    pub apg_version: String,
    /// The declared scanner version that wrote the record.
    pub scanner_version: String,
    /// The digest of the stream's own frontend options when the record was
    /// written (never the global `ignore` list).
    pub config_digest: String,
    /// The repo-relative path -> content OID map the last successful run
    /// covered.
    pub file_map: FileMap,
    /// The stream's own trigger baseline: the trigger paths it observed and
    /// their content OIDs at its last successful run (a trigger path is often
    /// claimed by another stream, so it lives here rather than in `file_map`).
    pub trigger_map: FileMap,
}

/// The injected view the pure target-selection decision table reads. Pure and
/// in-memory, so unit and int tests drive the table with no store, git or
/// filesystem read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetView {
    /// The installed streams in claim order.
    pub streams: Vec<DeclaredStream>,
    /// The current filtered snapshot: built-in prunes and the config `ignore`
    /// list applied before any claim glob matched.
    pub snapshot: Snapshot,
    /// Stored records keyed by stream language id; an absent key is no record.
    pub records: BTreeMap<String, TargetRecord>,
    /// The running apg binary's version.
    pub apg_version: String,
    /// Each stream's current `config_digest`, keyed by language id: the digest
    /// of that stream's own frontend options (`frontend=<id>=<json>`), never
    /// the global `ignore` list — the ignore list reaches selection through
    /// the filtered snapshot and `file_map` comparison. An absent key is the
    /// empty digest.
    pub config_digests: BTreeMap<String, String>,
}

impl TargetView {
    /// True when `stream` is a scan target, false when it is skipped with its
    /// stored fact set used as-is. A stream not in play (it owns no current
    /// file and has no stored record) is skipped. A stream in play targets
    /// when:
    ///
    /// - any stored record has an `apg_version` mismatch (every language);
    /// - it has no record;
    /// - its `scanner_version` or `config_digest` differs from the declared
    ///   scanner version and the current config digest;
    /// - its current filtered file map differs from its stored `file_map` in
    ///   any added, modified or removed file;
    /// - its current trigger paths (the snapshot paths matching its `triggers`)
    ///   differ from its own stored trigger baseline `trigger_map` in any added,
    ///   modified or removed path — a current trigger path whose OID is missing
    ///   from or differs in `trigger_map`, or a baseline trigger path absent
    ///   from `snapshot.files` (the trigger file was removed from the tree).
    ///
    /// The trigger baseline belongs to the triggering stream's own record, so a
    /// failed stream's trigger divergence survives another stream recording the
    /// changed trigger path in its own `file_map`. Pure — reads only this view.
    pub fn targets(&self, stream: &DeclaredStream) -> bool {
        let maps = self.snapshot.stream_maps(&self.streams);
        self.targets_with(stream, &maps)
    }

    /// True when `stream` is a scan target given the snapshot's pre-resolved
    /// [`StreamMaps`].
    fn targets_with(&self, stream: &DeclaredStream, maps: &StreamMaps) -> bool {
        let empty = FileMap::new();
        let current = maps.files.get(&stream.language).unwrap_or(&empty);
        let record = self.records.get(&stream.language);
        if current.is_empty() && record.is_none() {
            return false;
        }
        if self
            .records
            .values()
            .any(|stored| stored.apg_version != self.apg_version)
        {
            return true;
        }
        let Some(record) = record else {
            return true;
        };
        if record.scanner_version != stream.version {
            return true;
        }
        let current_digest = self
            .config_digests
            .get(&stream.language)
            .map(String::as_str)
            .unwrap_or("");
        if record.config_digest != current_digest {
            return true;
        }
        if !diff_file_map(current, &record.file_map).is_empty() {
            return true;
        }
        !diff_file_map(
            maps.triggers.get(&stream.language).unwrap_or(&empty),
            &record.trigger_map,
        )
        .is_empty()
    }

    /// Every target stream's language id, in `streams` claim order. Pure.
    pub fn target_streams(&self) -> Vec<String> {
        let maps = self.snapshot.stream_maps(&self.streams);
        self.target_streams_with(&maps)
    }

    /// Every target stream's language id from the snapshot's pre-resolved
    /// [`StreamMaps`], in `streams` claim order. Pure.
    pub fn target_streams_with(&self, maps: &StreamMaps) -> Vec<String> {
        self.streams
            .iter()
            .filter(|stream| self.targets_with(stream, maps))
            .map(|stream| stream.language.clone())
            .collect()
    }
}

/// The stored stream ids that no installed claim declares: the stored ids
/// minus the claims' language ids, sorted.
pub fn undeclared_streams(stored: &[String], streams: &[DeclaredStream]) -> Vec<String> {
    let mut undeclared: Vec<String> = stored
        .iter()
        .filter(|language| {
            !streams
                .iter()
                .any(|stream| stream.language.as_str() == language.as_str())
        })
        .cloned()
        .collect();
    undeclared.sort();
    undeclared
}

#[cfg(test)]
mod tests;
