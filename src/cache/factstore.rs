//! The shared content-addressed fact-store facade over the redb substrate
//! ([`crate::cache::store`]).
//!
//! The store is **one redb database per repository** — `<git-common-dir>/apg/facts.db`
//! beside the external `<git-common-dir>/apg/facts.lock` writer gate — shared by
//! every worktree and branch of the repository, so a fresh worktree reuses the
//! main checkout's stored streams. [`FactStore::root`] is the store *directory*
//! (`<git-common-dir>/apg`) holding `facts.db` and its `facts.lock` sibling;
//! there are no `manifest.json`, `scan.json` or `index/*.json` files.
//!
//! The facade is **per stream**: each stream owns a [`LanguageRecord`] (its
//! record metadata) beside its standard-fact set. [`FactStore::put`] and
//! [`FactStore::replace_language`] replace one stream's record and whole fact
//! set wholesale in a single committed write transaction, leaving every other
//! stream untouched; [`FactStore::language_records`] and
//! [`FactStore::language_record_metas`] list every stored stream's metadata and
//! [`FactStore::language_facts`] one stream's fact set. [`FactStore::len`] and
//! [`FactStore::is_empty`] report the stored stream-record count.
//!
//! Opening is **lazy**: [`FactStore::at`] and [`FactStore::load`] only resolve
//! the path, and the first read or write opens the database. The open runs under
//! the external `facts.lock` gate, so a contended open waits a bounded time and
//! then surfaces the named, typed contention error
//! ([`crate::cache::store::is_contention`]) instead of blocking inside redb; the
//! facade caches that failure and replays it as contention on every later call.
//! An ordinary open failure still degrades every read to a cache miss
//! (`None`/`false`/`0`) and surfaces on the write path. Reads run in a read
//! transaction over the last committed state.
//!
//! The legacy `<store>/facts/` directory is retired once, on the first
//! successful open ([`retire_legacy_store`]): its bytes are reported and it is
//! removed best-effort. The checkout-local toolchain cache
//! (`<checkout>/apg/.trans/cache`, [`crate::cache::toolchain`]) is a different
//! directory and is never derived or touched here.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::cache::store::{
    Contention, LanguageRecordRow, ReadTxn, ScanHistoryRow, Store, contention_error,
};
use crate::graph::NodeKind;
use crate::schema::Record;
use crate::specs;

/// The subdirectory under the git common dir that hosts the repository's one
/// shared fact store.
pub const STORE_DIR: &str = "apg";
/// The redb database file inside the store directory: the repository's one
/// fact store, shared by every worktree and branch.
pub const FACTS_DB: &str = "facts.db";
pub const FACTS_DIR: &str = "facts";

/// One stream's record metadata: the provenance and diff baseline written
/// beside the stream's standard fact set — the core and scanner versions, the
/// git sha of the scan, the scanner's config digest, the scan time, the
/// repo-relative path -> content OID map the run covered, and the stream's own
/// trigger baseline (the trigger paths it observed and their OIDs at that run,
/// which may belong to another stream's file map).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageRecord {
    pub apg_version: String,
    pub scanner_version: String,
    pub git_sha: String,
    pub config_digest: String,
    pub scanned_at: String,
    pub file_map: BTreeMap<String, String>,
    pub trigger_map: BTreeMap<String, String>,
}

/// A cached open failure: enough to replay the typed contention error on every
/// later call, or an ordinary rendered message. A plain `String` is not enough —
/// it would flatten the named contention into an ordinary failure.
enum OpenFailure {
    Contention { path: PathBuf, waited: Duration },
    Other(String),
}

impl OpenFailure {
    fn from_error(err: anyhow::Error) -> OpenFailure {
        match err.downcast::<Contention>() {
            Ok(contention) => OpenFailure::Contention {
                path: contention.path,
                waited: contention.waited,
            },
            Err(err) => OpenFailure::Other(format!("{err:#}")),
        }
    }

    fn replay(&self) -> anyhow::Error {
        match self {
            OpenFailure::Contention { path, waited } => contention_error(path, *waited),
            OpenFailure::Other(message) => anyhow::anyhow!("{message}"),
        }
    }
}

/// The shared content-addressed fact store: the facade over the repository's one
/// redb database, rooted at the store directory `<git-common-dir>/apg`.
pub struct FactStore {
    /// The store **directory** (`<git-common-dir>/apg`); the database itself is
    /// `<root>/facts.db`.
    pub root: PathBuf,
    /// The lazily opened database, or the cached open failure — kept so a write
    /// surfaces it instead of silently dropping facts, and a contention replays
    /// as the typed, named error on every later call.
    db: OnceCell<Result<Store, OpenFailure>>,
}

impl FactStore {
    /// Resolves the store for the repository containing `apg_root`: the repo's
    /// **common** git dir (shared by linked worktrees) plus `apg`, opening
    /// `<root>/facts.db` and retiring the legacy `<root>/facts/` directory on
    /// the first successful open. A real open error — the named, typed
    /// contention included — propagates.
    pub fn resolve(apg_root: &Path) -> Result<FactStore> {
        let repo = git2::Repository::discover(apg_root)?;
        let root = common_git_dir(&repo).join(STORE_DIR);
        let store = FactStore::at(root);
        store.store()?;
        Ok(store)
    }

    /// The same store rooted at an explicit **store directory** (tests and
    /// callers that already resolved the common dir). The database inside it is
    /// opened lazily on first use; an open failure degrades reads to misses and
    /// surfaces on writes.
    pub fn at(root: PathBuf) -> FactStore {
        FactStore {
            root,
            db: OnceCell::new(),
        }
    }

    /// Opens the store (retiring the legacy directory on the first successful
    /// open). An open failure is deliberately not propagated here: reads
    /// degrade to misses and the first write re-surfaces the error.
    pub fn load(self) -> FactStore {
        let _ = self.store();
        self
    }

    /// The opened database, opening it once on first use underneath the external
    /// store gate. A contended open caches the typed contention and replays it
    /// on every later call; any other failure caches its rendered message.
    fn store(&self) -> Result<&Store> {
        let db = self.root.join(FACTS_DB);
        let opened = self.db.get_or_init(|| {
            Store::open(&db)
                .inspect(|_| retire_legacy_store(&self.root))
                .map_err(OpenFailure::from_error)
        });
        match opened {
            Ok(store) => Ok(store),
            Err(failure) => Err(failure.replay()),
        }
    }

    /// A read transaction over the last committed state, or `None` when the
    /// store cannot be opened/read (a cache miss, never a write).
    fn read(&self) -> Option<ReadTxn> {
        self.store().ok()?.read().ok()
    }

    /// Writes one stream's record metadata and whole standard-fact set
    /// wholesale in one committed write transaction, delegating to
    /// [`Self::replace_language`]: every other stream's record and fact set
    /// are untouched and a failed write commits nothing.
    pub fn put(&self, language: &str, record: &LanguageRecord, facts: &[Record]) -> Result<()> {
        self.replace_language(language, record, facts)
    }

    /// Replaces one stream's record metadata and whole standard-fact set
    /// wholesale in one committed write transaction: every existing fact row
    /// under `language` is dropped, each fact in `facts` is stored in emitted
    /// order, and the stream's record row is written. Every other stream's
    /// record and fact set are untouched; a failed write commits nothing.
    pub fn replace_language(
        &self,
        language: &str,
        record: &LanguageRecord,
        facts: &[Record],
    ) -> Result<()> {
        let row = LanguageRecordRow {
            apg_version: record.apg_version.clone(),
            scanner_version: record.scanner_version.clone(),
            git_sha: record.git_sha.clone(),
            config_digest: record.config_digest.clone(),
            scanned_at: record.scanned_at.clone(),
            file_map: record.file_map.clone(),
            trigger_map: record.trigger_map.clone(),
        };
        let txn = self.store()?.begin_write()?;
        txn.replace_language(language, &row, facts)?;
        txn.commit()
    }

    /// Replaces one stream's record metadata and whole standard-fact set
    /// wholesale in one committed write transaction, and records
    /// `identity_base` as the stream's identity base in the same transaction:
    /// every existing fact row under `language` is dropped, each fact in
    /// `facts` is stored in emitted order, the stream's record row is written,
    /// and `identity_base` is written to the language identity-bases table.
    /// Every other stream's record, fact set and identity base are untouched;
    /// a failed write commits nothing.
    pub fn replace_language_with_identity_base(
        &self,
        language: &str,
        record: &LanguageRecord,
        identity_base: &str,
        facts: &[Record],
    ) -> Result<()> {
        let row = LanguageRecordRow {
            apg_version: record.apg_version.clone(),
            scanner_version: record.scanner_version.clone(),
            git_sha: record.git_sha.clone(),
            config_digest: record.config_digest.clone(),
            scanned_at: record.scanned_at.clone(),
            file_map: record.file_map.clone(),
            trigger_map: record.trigger_map.clone(),
        };
        let txn = self.store()?.begin_write()?;
        txn.replace_language_with_identity_base(language, &row, identity_base, facts)?;
        txn.commit()
    }

    /// Drops one stream's record metadata, whole standard-fact set and
    /// recorded identity base in one committed write transaction: every fact
    /// row under `language` and the stream's record and identity-base rows are
    /// removed. Every other stream's record, fact set and identity base are
    /// untouched; a failed write commits nothing.
    pub fn remove_language(&self, language: &str) -> Result<()> {
        let txn = self.store()?.begin_write()?;
        txn.remove_language(language)?;
        txn.commit()
    }

    /// Persists one scan-level history row, keyed by its scan id, in one
    /// committed write transaction. Every other stored row is untouched; a
    /// failed write commits nothing.
    pub fn record_scan_history(&self, row: &ScanHistoryRow) -> Result<()> {
        let txn = self.store()?.begin_write()?;
        txn.put_scan_history(row)?;
        txn.commit()
    }

    /// Every stored scan-level history row, in scan-id order, through a read
    /// transaction. A store that cannot be read or a corrupt row returns the
    /// error.
    pub fn scan_history(&self) -> Result<Vec<ScanHistoryRow>> {
        self.store()?.read()?.iter_scan_history()
    }

    /// Every stored stream's record metadata paired with its whole standard-fact
    /// set, in stream-id order, over the new per-stream tables. A store that
    /// cannot be read or a corrupt row returns the error.
    pub fn language_records(&self) -> Result<Vec<(String, LanguageRecord, Vec<Record>)>> {
        let read = self.store()?.read()?;
        let mut streams = Vec::new();
        for (language, row) in read.language_records()? {
            let facts = read.language_facts(&language)?;
            streams.push((
                language,
                LanguageRecord {
                    apg_version: row.apg_version,
                    scanner_version: row.scanner_version,
                    git_sha: row.git_sha,
                    config_digest: row.config_digest,
                    scanned_at: row.scanned_at,
                    file_map: row.file_map,
                    trigger_map: row.trigger_map,
                },
                facts,
            ));
        }
        Ok(streams)
    }

    /// Every stored stream's record metadata, in stream-id order, without
    /// reading any stream's standard-fact set. A store that cannot be read or
    /// a corrupt record row returns the error.
    pub fn language_record_metas(&self) -> Result<Vec<(String, LanguageRecord)>> {
        let read = self.store()?.read()?;
        Ok(read
            .language_records()?
            .into_iter()
            .map(|(language, row)| {
                (
                    language,
                    LanguageRecord {
                        apg_version: row.apg_version,
                        scanner_version: row.scanner_version,
                        git_sha: row.git_sha,
                        config_digest: row.config_digest,
                        scanned_at: row.scanned_at,
                        file_map: row.file_map,
                        trigger_map: row.trigger_map,
                    },
                )
            })
            .collect())
    }

    /// Every stored stream's recorded identity base, in stream-id order, from the
    /// dedicated identity-bases table, without reading any stream's standard-fact
    /// set. A store that cannot be read returns the error; a stream whose base
    /// was never recorded reads as the empty string.
    pub fn language_identity_bases(&self) -> Result<Vec<(String, String)>> {
        self.store()?.read()?.language_identity_bases()
    }

    /// One stream's whole stored standard-fact set, in stored ordinal order. A
    /// store that cannot be read or a corrupt fact row returns the error.
    pub fn language_facts(&self, language: &str) -> Result<Vec<Record>> {
        self.store()?.read()?.language_facts(language)
    }

    /// The number of stored stream records, `0` when the store cannot be read.
    pub fn len(&self) -> usize {
        self.read().and_then(|read| read.len().ok()).unwrap_or(0)
    }

    /// True when the store holds no stream records (or cannot be read).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Retires the legacy store directory (`<store>/facts/`) once, on the
/// first successful open: report the bytes it holds, then remove it
/// best-effort. A failure warns and continues — the redb store is authoritative
/// either way. The checkout-local toolchain cache (`apg/.trans/cache`) is a
/// different directory: the retired path is derived from the store directory
/// alone and can never name it.
fn retire_legacy_store(root: &Path) {
    let legacy = root.join(FACTS_DIR);
    if !legacy.is_dir() {
        return;
    }
    let bytes = dir_bytes(&legacy);
    match std::fs::remove_dir_all(&legacy) {
        Ok(()) => eprintln!(
            "[cache] retired the legacy fact store `{}` ({bytes} bytes reclaimed)",
            legacy.display()
        ),
        Err(err) => eprintln!(
            "warning: could not retire the legacy fact store `{}`: {err}",
            legacy.display()
        ),
    }
}

/// The bytes one directory tree holds (symlinks are not followed and count as
/// their own entry's metadata size).
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => total += dir_bytes(&entry.path()),
            Ok(_) => total += entry.metadata().map(|meta| meta.len()).unwrap_or(0),
            Err(_) => {}
        }
    }
    total
}

/// The git **common** dir of a repository — for a linked worktree,
/// `<main>/.git`; for the main checkout, `<checkout>/.git`. Read from the
/// gitdir's `commondir` file when present (the linked-worktree case), else the
/// gitdir itself. Canonicalized when possible; falling back to the lexical
/// path. Every worktree of one checkout therefore resolves the same
/// `<git-common-dir>/apg/facts.db`.
pub fn common_git_dir(repo: &git2::Repository) -> PathBuf {
    let gitdir = repo.path();
    let rel = std::fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match rel {
        Some(rel) => {
            let joined = gitdir.join(rel);
            std::fs::canonicalize(&joined).unwrap_or(joined)
        }
        None => std::fs::canonicalize(gitdir).unwrap_or_else(|_| gitdir.to_path_buf()),
    }
}

/// The absolute path a relative path names under `root` (`/`-joined).
pub fn abs_path_of(root: &str, rel: &str) -> String {
    if root.ends_with('/') {
        format!("{root}{rel}")
    } else {
        format!("{root}/{rel}")
    }
}

/// The checkout-relative path of an absolute path under `root`, or the path
/// unchanged when it is not under `root`.
pub fn rel_path_of(root: &Path, abs: &str) -> String {
    Path::new(abs)
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| abs.to_string())
}

pub fn kind_str(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Module => "module",
        NodeKind::File => "file",
        NodeKind::Struct => "struct",
        NodeKind::Function => "function",
        NodeKind::Agent => "agent",
        _ => "unresolved",
    }
}

/// The store root the scan records facts into for `apg_root`, or `None` when
/// `apg_root` is not inside a git repo (no shared store to resolve).
pub fn store_root_for(apg_root: &Path) -> Option<PathBuf> {
    FactStore::resolve(apg_root).ok().map(|s| s.root)
}

/// Convenience: the shared store root under a checkout's `apg/` layout
/// (`<git-common-dir>/apg`, holding `facts.db`).
pub fn store_root_under_apg(apg_root: &Path) -> Option<PathBuf> {
    let _ = specs::TRANS;
    store_root_for(apg_root)
}
