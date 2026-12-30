//! The scan's filtered current-tree snapshot and the per-stream file-map diff.
//!
//! The snapshot is the repo-relative path -> content-OID file map built once
//! per scan from the captured git status collection
//! ([`Manifest::from_status`]), with the built-in prunes and the config
//! `ignore` list applied before any claim glob matches against it. Each
//! stream's current file map is the subset of that snapshot its claim owns
//! ([`crate::frontends::claiming_stream`]), diffed against the stream's stored
//! `file_map` by content OID.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::cache::Manifest;
use crate::classify;
use crate::classify::gitignore::Gitignore;
use crate::frontends::{ClaimIndex, ClaimOwner, DeclaredStream};
use crate::git::StatusCollection;

/// A repo-relative path -> git blob content OID file map.
pub type FileMap = BTreeMap<String, String>;

/// One stream's file-map change against its stored baseline: added (current
/// only), modified (both, OID differs) and removed (stored only) paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileMapDiff {
    pub added: BTreeSet<String>,
    pub modified: BTreeSet<String>,
    pub removed: BTreeSet<String>,
}

impl FileMapDiff {
    /// True when the current and stored file maps agree on every path.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }

    /// The number of differing paths (added + modified + removed).
    pub fn len(&self) -> usize {
        self.added.len() + self.modified.len() + self.removed.len()
    }

    /// Every differing path (added ∪ modified ∪ removed).
    pub fn changed(&self) -> BTreeSet<String> {
        self.added
            .iter()
            .chain(&self.modified)
            .chain(&self.removed)
            .cloned()
            .collect()
    }
}

/// The scan's current filtered tree snapshot: the repo-relative path -> content
/// OID file map after the built-in prunes and the config `ignore` list are
/// applied. No claim glob has matched against it yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub files: FileMap,
}

impl Snapshot {
    /// Builds the filtered snapshot from the one captured status collection
    /// through [`Manifest::from_status`], then applies the built-in prunes, the
    /// config `ignore` matcher and the checkout's `.gitignore` predicate.
    pub fn capture(
        root: &Path,
        collection: &StatusCollection,
        ignore: Option<&Gitignore>,
        checkout_ignored: &dyn Fn(&str) -> bool,
    ) -> Snapshot {
        let manifest = Manifest::from_status(root, collection);
        Snapshot::from_manifest(&manifest, ignore, checkout_ignored)
    }

    /// Filters an already-built manifest's entries into a snapshot.
    pub fn from_manifest(
        manifest: &Manifest,
        ignore: Option<&Gitignore>,
        checkout_ignored: &dyn Fn(&str) -> bool,
    ) -> Snapshot {
        Snapshot::filter(&manifest.entries, ignore, checkout_ignored)
    }

    /// Applies the built-in prunes and the config `ignore` list to a raw
    /// path -> OID map. Pure — no filesystem or git access.
    pub fn filter(
        entries: &FileMap,
        ignore: Option<&Gitignore>,
        checkout_ignored: &dyn Fn(&str) -> bool,
    ) -> Snapshot {
        let files = entries
            .iter()
            .filter(|(path, _)| {
                !is_builtin_prune(path)
                    && !ignore.is_some_and(|matcher| matcher.is_ignored(path))
                    && !checkout_ignored(path)
            })
            .map(|(path, oid)| (path.clone(), oid.clone()))
            .collect();
        Snapshot { files }
    }

    /// The current file map for `stream` over this snapshot: every path the
    /// stream owns through [`crate::frontends::claiming_stream`] precedence
    /// (the residual takes only paths no explicit stream claims), restricted to
    /// this snapshot. A caller needing every stream's map resolves them once
    /// with [`Snapshot::stream_maps`].
    pub fn stream_file_map(&self, stream: &DeclaredStream, claims: &[DeclaredStream]) -> FileMap {
        let index = ClaimIndex::new(claims);
        self.files
            .iter()
            .filter(|(path, _)| {
                index
                    .claiming_stream(path)
                    .is_some_and(|owner| owner.language == stream.language)
            })
            .map(|(path, oid)| (path.clone(), oid.clone()))
            .collect()
    }

    /// Resolves every snapshot path's owning claim stream once, returning each
    /// stream's current file map and trigger baseline beside each claimed
    /// path's claim class. A stream with no trigger paths has an empty trigger
    /// map; the residual claims only paths no explicit stream matches.
    pub fn stream_maps(&self, streams: &[DeclaredStream]) -> StreamMaps {
        let index = ClaimIndex::new(streams);
        let mut maps = StreamMaps::default();
        for stream in streams {
            maps.files.insert(stream.language.clone(), FileMap::new());
            maps.triggers
                .insert(stream.language.clone(), FileMap::new());
        }
        let trigger_streams: Vec<(usize, Vec<String>)> = streams
            .iter()
            .enumerate()
            .filter(|(_, stream)| !stream.triggers.is_empty())
            .map(|(index, stream)| {
                (
                    index,
                    stream
                        .triggers
                        .iter()
                        .map(|trigger| trigger.to_ascii_lowercase())
                        .collect(),
                )
            })
            .collect();
        for (path, oid) in &self.files {
            let path_lower = path.to_ascii_lowercase();
            if let Some(owner) = index.claiming_stream_lower(&path_lower) {
                maps.owners
                    .insert(path.clone(), ClaimOwner::of_stream(owner));
                maps.files
                    .entry(owner.language.clone())
                    .or_default()
                    .insert(path.clone(), oid.clone());
            }
            for (stream_index, triggers) in &trigger_streams {
                let stream = &streams[*stream_index];
                if triggers.iter().any(|trigger| {
                    classify::matches_claim_glob(trigger, &path_lower, stream.direct_child)
                }) {
                    maps.triggers
                        .entry(stream.language.clone())
                        .or_default()
                        .insert(path.clone(), oid.clone());
                }
            }
        }
        maps
    }

    /// The trigger paths `stream` observes in this snapshot: every snapshot
    /// path matching one of the stream's `triggers` (case-insensitive, honouring
    /// `direct_child`) paired with its current OID. This is the stream's own
    /// trigger baseline — a trigger path may be claimed by another stream, so it
    /// is recorded on this stream's record rather than read from the claiming
    /// stream's moving `file_map`. Pure.
    pub fn stream_trigger_map(&self, stream: &DeclaredStream) -> FileMap {
        if stream.triggers.is_empty() {
            return FileMap::new();
        }
        let triggers: Vec<String> = stream
            .triggers
            .iter()
            .map(|trigger| trigger.to_ascii_lowercase())
            .collect();
        self.files
            .iter()
            .filter(|(path, _)| {
                let path_lower = path.to_ascii_lowercase();
                triggers.iter().any(|trigger| {
                    classify::matches_claim_glob(trigger, &path_lower, stream.direct_child)
                })
            })
            .map(|(path, oid)| (path.clone(), oid.clone()))
            .collect()
    }

    /// Diffs `stream`'s current file map against its stored `file_map` by
    /// content OID.
    pub fn stream_diff(
        &self,
        stream: &DeclaredStream,
        claims: &[DeclaredStream],
        stored: &FileMap,
    ) -> FileMapDiff {
        diff_file_map(&self.stream_file_map(stream, claims), stored)
    }
}

/// The snapshot's claim resolution: every snapshot path matched to its owning
/// claim stream once, so per-stream file maps, trigger baselines and leftover
/// ownership all derive from one path -> stream pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamMaps {
    /// Each claimed snapshot path's claim class; an absent path is unclaimed.
    pub owners: BTreeMap<String, ClaimOwner>,
    /// Per stream language: the snapshot paths the stream claims.
    pub files: BTreeMap<String, FileMap>,
    /// Per stream language: the stream's current trigger baseline.
    pub triggers: BTreeMap<String, FileMap>,
}

/// The stored-record fields the stale-language verdict compares: a
/// snapshot-local view the scan driver adapts from a stored `LanguageRecord`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredRecord {
    pub apg_version: String,
    pub scanner_version: String,
    pub git_sha: String,
    pub scanned_at: String,
    pub file_map: FileMap,
    pub trigger_map: FileMap,
}

/// `file_map` plus `trigger_map` as one coverage map (a path in both keeps its
/// file-map OID — both come from the same snapshot at record time).
fn coverage_map(file_map: &FileMap, trigger_map: &FileMap) -> FileMap {
    let mut coverage = file_map.clone();
    for (path, oid) in trigger_map {
        coverage.entry(path.clone()).or_insert_with(|| oid.clone());
    }
    coverage
}

/// Compares every stream's stored record with the snapshot's claim-resolved
/// stream maps (`Snapshot::stream_maps`) and returns one stale-language verdict
/// per stale stream, in `streams` order. A
/// stream is stale when its recorded `apg_version` or `scanner_version` differs
/// from the current values, or its stored coverage (`file_map` plus the
/// `trigger_map` trigger baseline) differs from the stream's current coverage
/// (its claimed files plus the trigger paths it currently observes). A stream
/// named in `failed` also reports stale — its scanner ran and failed this scan
/// without publishing a record, so it keeps its last successful record even
/// where that record still matches the snapshot (a trigger-only or
/// config-digest-only divergence). A `git_sha`-only difference does not make a
/// stream stale — a skipped language keeps its recorded sha (provenance) when
/// the tree advances. Each verdict names the recorded
/// `(apg_version, scanner_version, git_sha, scanned_at)` beside the current
/// values and the differing-file count; a failed stream with no record names
/// the absence of a successful scan beside the current values. Pure — no I/O.
pub fn stale_languages(
    streams: &[DeclaredStream],
    maps: &StreamMaps,
    records: &BTreeMap<String, StoredRecord>,
    current_apg_version: &str,
    current_git_sha: &str,
    failed: &[String],
) -> Vec<String> {
    let mut verdicts = Vec::new();
    let empty = FileMap::new();
    for stream in streams {
        let is_failed = failed.iter().any(|language| language == &stream.language);
        let Some(record) = records.get(&stream.language) else {
            if is_failed {
                verdicts.push(format!(
                    "[scan] WARNING: language `{}` is stale — no successful scan recorded; current: apg {}, scanner {}, sha {}",
                    stream.language,
                    current_apg_version,
                    stream.version,
                    current_git_sha,
                ));
            }
            continue;
        };
        let current = coverage_map(
            maps.files.get(&stream.language).unwrap_or(&empty),
            maps.triggers.get(&stream.language).unwrap_or(&empty),
        );
        let stored = coverage_map(&record.file_map, &record.trigger_map);
        let diff = diff_file_map(&current, &stored);
        let stale = record.apg_version != current_apg_version
            || record.scanner_version != stream.version
            || !diff.is_empty();
        if !stale && !is_failed {
            continue;
        }
        verdicts.push(format!(
            "[scan] WARNING: language `{}` is stale — last successful scan: apg {}, scanner {}, sha {} ({}), {} file(s) differ ({} added, {} modified, {} removed); current: apg {}, scanner {}, sha {}",
            stream.language,
            record.apg_version,
            record.scanner_version,
            record.git_sha,
            record.scanned_at,
            diff.len(),
            diff.added.len(),
            diff.modified.len(),
            diff.removed.len(),
            current_apg_version,
            stream.version,
            current_git_sha,
        ));
    }
    verdicts
}

/// True when `rel` is excluded by a built-in scan prune: a `.git` or `target`
/// segment ([`classify::is_build_output_path`]), a `node_modules` or
/// `.worktrees` segment, a `.terraform` segment in any letter case, or the
/// tool-owned top-level `apg/` layout. The checkout's `.gitignore`-driven
/// ignores are the separate `checkout_ignored` predicate. Pure.
pub fn is_builtin_prune(rel: &str) -> bool {
    rel == "apg"
        || rel.starts_with("apg/")
        || classify::is_build_output_path(rel)
        || rel.split('/').any(|seg| {
            matches!(seg, "node_modules" | ".worktrees") || seg.eq_ignore_ascii_case(".terraform")
        })
}

/// Diffs a stream's current file map against its stored file map by content
/// OID: added (current only), modified (both, OID differs) and removed (stored
/// only). A path whose current OID equals the stored OID — an edit reverted to
/// its stored content — is skipped. Pure.
pub fn diff_file_map(current: &FileMap, stored: &FileMap) -> FileMapDiff {
    let mut diff = FileMapDiff::default();
    for (path, oid) in current {
        match stored.get(path) {
            None => {
                diff.added.insert(path.clone());
            }
            Some(previous) if previous != oid => {
                diff.modified.insert(path.clone());
            }
            Some(_) => {}
        }
    }
    for path in stored.keys() {
        if !current.contains_key(path) {
            diff.removed.insert(path.clone());
        }
    }
    diff
}

#[cfg(test)]
mod tests;
