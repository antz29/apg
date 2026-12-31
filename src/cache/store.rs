//! The redb substrate of the shared fact store: one typed multi-writer database
//! at `<git-common-dir>/apg/facts.db`, shared by every worktree and branch of
//! the repository.
//!
//! Opening ([`Store::open`]) first takes the external advisory writer gate
//! [`StoreLock`] on `facts.lock` beside the database, so an open behind another
//! process's live open/write transaction waits at most [`WRITER_WAIT_BUDGET`]
//! and then fails with the named [`contention_error`] rather than blocking
//! inside redb. With the gate held it sets [`ConcurrencyMode::MultiWriter`] and
//! an integrity check on open, and records [`FACTS_FORMAT_VERSION`] in the `meta`
//! table — redb 5.0.0 exposes no database `user_version`, so the meta row is
//! the format marker. A recorded format other than [`FACTS_FORMAT_VERSION`], an
//! integrity failure, or any other open failure drops the handle, removes the
//! database file (with its sidecars) and rebuilds it empty. Reads take no lock.
//! A caller opens the one write transaction it needs through
//! [`Store::begin_write`], which carries the same `facts.lock` for exactly that
//! transaction's lifetime and releases it at `commit`/drop — the gate is never
//! held while a frontend runs.
//!
//! The write-through per-stream schema: a [`LanguageRecordRow`] per stream id
//! (`language_records`), that stream's standard facts (`language_facts`, keyed
//! by stream id and ordinal), the stream's recorded identity base
//! (`language_identity_bases`, keyed by stream id) and the scan-level
//! [`ScanHistoryRow`] table (`scan_history`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use redb::{
    ConcurrencyMode, Database, Key, ReadOnlyTable, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, TableDefinition, TableError, TableHandle, Value,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::schema::Record;

/// The fact store's explicit format version: the rebuild predicate. The store
/// carries one [`LanguageRecordRow`] per stream id (`language_records`), that
/// stream's standard facts (`language_facts`, keyed by stream id and ordinal),
/// the stream's recorded identity base (`language_identity_bases`, keyed by
/// stream id) and the scan-level [`ScanHistoryRow`] table (`scan_history`),
/// beside the `meta` format marker. A format other than this one — or an absent
/// marker — is dropped and rebuilt on open ([`format_needs_rebuild`]). Format 6
/// adds the per-stream trigger baseline `trigger_map` to the language record
/// row, and format 7 adds the per-stream recorded identity base table, so an
/// older store is dropped and rebuilt on open.
pub const FACTS_FORMAT_VERSION: u32 = 7;

/// How long [`Store::begin_write`] waits for a competing writer before failing
/// with [`contention_error`].
pub const WRITER_WAIT_BUDGET: Duration = Duration::from_secs(30);

/// The pause between `try_begin_write` attempts while waiting out a competing
/// writer.
const WRITER_WAIT_POLL: Duration = Duration::from_millis(50);

/// The external advisory lock file beside `facts.db`: the cross-process gate
/// redb's own open cannot provide.
pub const LOCK_FILE: &str = "facts.lock";

/// The lock path for a store at `db`: [`LOCK_FILE`] beside it in the same
/// directory (`<root>/facts.db` -> `<root>/facts.lock`).
pub fn lock_path(db: &Path) -> PathBuf {
    let dir = db.parent().unwrap_or_else(|| Path::new(""));
    dir.join(LOCK_FILE)
}

/// The `meta` table key holding [`FACTS_FORMAT_VERSION`].
const META_FORMAT_KEY: &str = "format";

/// One stream's persisted record metadata: the provenance and diff baseline for
/// `language` (the row's key): the core and scanner versions, the git sha of
/// the scan, the scanner's config digest, the scan time, the repo-relative
/// path -> content OID map the run covered, and the stream's own trigger
/// baseline (the trigger paths it observed and their OIDs at that run). The
/// stream's standard fact set lives beside it under the same stream id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct LanguageRecordRow {
    pub apg_version: String,
    pub scanner_version: String,
    pub git_sha: String,
    pub config_digest: String,
    pub scanned_at: String,
    pub file_map: BTreeMap<String, String>,
    pub trigger_map: BTreeMap<String, String>,
}

/// One scan-level history/state row: the scan id (the row's key), its ISO-8601
/// time, and its outcome, recorded for the divergence check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ScanHistoryRow {
    pub scan_id: String,
    pub scanned_at: String,
    pub outcome: String,
}

/// The declared tables. Keys are canonical bytes: the write-through tables key
/// on the stream id (`language_records`, `language_identity_bases`), on the
/// stream id plus the fact ordinal (`language_facts`), and on the scan id
/// (`scan_history`); encoded values are postcard bytes, JSON or the identity
/// base string.
const META: TableDefinition<&str, u32> = TableDefinition::new("meta");
const LANGUAGE_RECORDS: TableDefinition<&str, &[u8]> = TableDefinition::new("language_records");
const LANGUAGE_FACTS: TableDefinition<&[u8], &str> = TableDefinition::new("language_facts");
const LANGUAGE_IDENTITY_BASES: TableDefinition<&str, &str> =
    TableDefinition::new("language_identity_bases");
const SCAN_HISTORY: TableDefinition<&str, &[u8]> = TableDefinition::new("scan_history");

/// Every declared table's name — the named schema a fresh store materializes
/// as its rows land. Pure, so the schema can be asserted without opening a
/// database.
pub fn table_names() -> Vec<&'static str> {
    vec![
        META.name(),
        LANGUAGE_RECORDS.name(),
        LANGUAGE_FACTS.name(),
        LANGUAGE_IDENTITY_BASES.name(),
        SCAN_HISTORY.name(),
    ]
}

/// True when a stored database recording `recorded` must be discarded: the
/// format marker is absent (a fresh or foreign database) or carries another
/// version.
pub fn format_needs_rebuild(recorded: Option<u32>) -> bool {
    recorded != Some(FACTS_FORMAT_VERSION)
}

/// The named contention failure: the store file, and how long the caller waited
/// on the external `facts.lock` gate before giving up. Typed so callers can
/// distinguish contention ([`is_contention`]) from every other store failure.
#[derive(Debug)]
pub struct Contention {
    pub path: PathBuf,
    pub waited: Duration,
}

impl std::fmt::Display for Contention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "fact store `{}` is held by another writer; waited {:?} for the write lock (budget {WRITER_WAIT_BUDGET:?})",
            self.path.display(),
            self.waited
        )
    }
}

impl std::error::Error for Contention {}

/// The named contention error: another writer held the external `facts.lock`
/// gate past the budget.
pub fn contention_error(path: &Path, waited: Duration) -> anyhow::Error {
    anyhow::Error::new(Contention {
        path: path.to_path_buf(),
        waited,
    })
}

/// True when `err` is the named writer contention, not an ordinary store
/// failure.
pub fn is_contention(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Contention>().is_some()
}

/// True once the writer wait has spent its whole budget.
fn writer_wait_exhausted(waited: Duration) -> bool {
    waited >= WRITER_WAIT_BUDGET
}

/// The held external writer gate: an exclusive advisory lock on `facts.lock`,
/// released when the owned file is dropped (or explicitly unlocked).
pub struct StoreLock {
    file: std::fs::File,
    path: PathBuf,
}

impl StoreLock {
    /// Takes the external writer gate for the store at `db`, creating the
    /// lock file (and its directory) on demand. A live holder is waited out for
    /// at most [`WRITER_WAIT_BUDGET`], then failure is the named
    /// [`contention_error`]; every other I/O failure propagates.
    pub fn acquire(db: &Path) -> Result<StoreLock> {
        let path = lock_path(db);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("creating the fact-store directory `{}`", parent.display())
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening the fact-store lock `{}`", path.display()))?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(StoreLock { file, path }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let waited = started.elapsed();
                    if writer_wait_exhausted(waited) {
                        return Err(contention_error(db, waited));
                    }
                    std::thread::sleep(WRITER_WAIT_POLL);
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(err).with_context(|| {
                        format!("locking the fact-store lock `{}`", path.display())
                    });
                }
            }
        }
    }

    /// The lock file path this guard holds.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The opened fact store. Reads and writes happen through explicit
/// [`ReadTxn`]/[`WriteTxn`] handles so a caller can hold exactly one write
/// transaction across a record sequence; the handle itself holds no lock — the
/// external gate is taken during open and for a write transaction only.
pub struct Store {
    db: Database,
    path: PathBuf,
}

impl Store {
    /// Opens (or creates) the store at `path` under the external
    /// [`StoreLock`], creating its parent directory. A live holder is waited
    /// out for at most [`WRITER_WAIT_BUDGET`] and then fails with
    /// [`contention_error`]. A missing format marker, another format version,
    /// or any open/integrity failure discards the file and rebuilds it empty at
    /// [`FACTS_FORMAT_VERSION`]. The gate is released before the handle is
    /// returned; no write transaction is taken to open an already-valid store.
    pub fn open(path: &Path) -> Result<Store> {
        let lock = StoreLock::acquire(path)?;
        let db = if path.exists() {
            match Self::database(path, false) {
                Ok(db) => match recorded_format(&db) {
                    Ok(recorded) if !format_needs_rebuild(recorded) => db,
                    Ok(recorded) => {
                        drop(db);
                        Self::rebuild(
                            path,
                            &format!("the recorded facts format {recorded:?} is not current"),
                        )?
                    }
                    Err(err) => {
                        drop(db);
                        Self::rebuild(path, &format!("reading the recorded facts format: {err:#}"))?
                    }
                },
                Err(err) => Self::rebuild(path, &format!("opening the fact store: {err:#}"))?,
            }
        } else {
            Self::rebuild(path, "the fact store does not exist yet")?
        };
        // The cached handle holds no external lock: release the gate before
        // handing the store back.
        drop(lock);
        Ok(Store {
            db,
            path: path.to_path_buf(),
        })
    }

    /// Opens the redb database at `path` with the frozen builder settings.
    fn database(path: &Path, create: bool) -> Result<Database> {
        let mut builder = Database::builder();
        builder
            .set_concurrency_mode(ConcurrencyMode::MultiWriter)
            .set_check_integrity_on_open(true);
        let db = if create {
            builder.create(path)
        } else {
            builder.open(path)
        };
        db.with_context(|| format!("opening the fact store `{}`", path.display()))
    }

    /// Drops whatever is at `path`, creates an empty database and stamps the
    /// format marker. Returns the new handle.
    fn rebuild(path: &Path, reason: &str) -> Result<Database> {
        remove_db_files(path)
            .with_context(|| format!("rebuilding the fact store `{}`: {reason}", path.display()))?;
        let db = Self::database(path, true)
            .with_context(|| format!("recording the fact-store format: {reason}"))?;
        let txn = db
            .begin_write()
            .context("recording the fact-store format")?;
        txn.open_table(META)?
            .insert(META_FORMAT_KEY, FACTS_FORMAT_VERSION)?;
        txn.commit().context("recording the fact-store format")?;
        Ok(db)
    }

    /// Opens the one write transaction a caller holds across a record
    /// sequence under the external `facts.lock` gate, waiting out a competing
    /// writer for at most [`WRITER_WAIT_BUDGET`] and carrying the held gate in
    /// the [`WriteTxn`] until `commit`/drop. The bounded `try_begin_write` loop
    /// stays as defence in depth for direct in-process contenders. Any error
    /// other than contention propagates.
    pub fn begin_write(&self) -> Result<WriteTxn> {
        let lock = StoreLock::acquire(&self.path)?;
        let started = Instant::now();
        loop {
            match self.db.try_begin_write() {
                Ok(txn) => {
                    return Ok(WriteTxn { txn, _lock: lock });
                }
                Err(redb::TransactionError::WouldBlock) => {
                    let waited = started.elapsed();
                    if writer_wait_exhausted(waited) {
                        return Err(contention_error(&self.path, waited));
                    }
                    std::thread::sleep(WRITER_WAIT_POLL);
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("opening a write transaction on `{}`", self.path.display())
                    });
                }
            }
        }
    }

    /// Opens a read transaction (no write lock, no writer wait).
    pub fn read(&self) -> Result<ReadTxn> {
        let txn = self
            .db
            .begin_read()
            .with_context(|| format!("opening a read transaction on `{}`", self.path.display()))?;
        Ok(ReadTxn { txn })
    }
}

/// Removes `path` and its `-wal`/`-shm` sidecars, tolerating absence.
fn remove_db_files(path: &Path) -> Result<()> {
    for candidate in [
        path.to_path_buf(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
    ] {
        match std::fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("removing `{}`", candidate.display()));
            }
        }
    }
    Ok(())
}

/// A sibling of `path` carrying `suffix` (`facts.db` -> `facts.db-wal`).
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The format marker a live database records, or `None` when it has no `meta`
/// table yet.
fn recorded_format(db: &Database) -> Result<Option<u32>> {
    let txn = db.begin_read().context("reading the fact-store format")?;
    match txn.open_table(META) {
        Ok(table) => Ok(table
            .get(META_FORMAT_KEY)
            .context("reading the fact-store format marker")?
            .map(|guard| guard.value())),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(err) => Err(err).context("opening the fact-store meta table"),
    }
}

/// Canonical postcard bytes of a typed key or row.
fn to_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    postcard::to_allocvec(value).context("postcard-encoding a fact-store row")
}

/// Decodes canonical postcard bytes back into a typed key or row.
fn from_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    postcard::from_bytes(bytes).context("postcard-decoding a fact-store row")
}

/// The byte prefix shared by one stream's standard-fact rows: the stream id
/// followed by a NUL separator, so one stream's rows are a contiguous byte
/// prefix and no other stream's id can match it.
fn language_fact_prefix(language: &str) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(language.len() + 1);
    prefix.extend_from_slice(language.as_bytes());
    prefix.push(0);
    prefix
}

/// The canonical standard-fact-row key: the stream's prefix followed by the
/// fact's 8-byte big-endian ordinal.
fn language_fact_key(language: &str, ordinal: u64) -> Vec<u8> {
    let mut key = language_fact_prefix(language);
    key.extend_from_slice(&ordinal.to_be_bytes());
    key
}

/// Opens a read table, treating a table a fresh store has not materialized yet
/// as empty.
fn read_table<K: Key + 'static, V: Value + 'static>(
    txn: &redb::ReadTransaction,
    definition: TableDefinition<K, V>,
) -> Result<Option<ReadOnlyTable<K, V>>> {
    match txn.open_table(definition) {
        Ok(table) => Ok(Some(table)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(err) => Err(anyhow::Error::from(err)).context("opening a fact-store table"),
    }
}

/// One write transaction, held by the caller from the first write to
/// [`WriteTxn::commit`], carrying the external `facts.lock` gate for exactly
/// that lifetime (released at commit/drop). Every mutation is a method here so
/// the whole record sequence lands atomically.
pub struct WriteTxn {
    txn: redb::WriteTransaction,
    _lock: StoreLock,
}

impl WriteTxn {
    /// Replaces one stream's record metadata row and its whole standard-fact
    /// set wholesale: every existing fact row under `language` is dropped, then
    /// each fact is stored in order and the record row is written. The stream's
    /// recorded identity base row is cleared. Every other stream's record,
    /// facts and base are untouched.
    pub fn replace_language(
        &self,
        language: &str,
        record: &LanguageRecordRow,
        facts: &[Record],
    ) -> Result<()> {
        self.replace_language_rows(language, record, facts)?;
        self.txn
            .open_table(LANGUAGE_IDENTITY_BASES)?
            .remove(language)?;
        Ok(())
    }

    /// Like [`WriteTxn::replace_language`], and also records `identity_base` as
    /// the stream's recording identity base in the same transaction.
    pub fn replace_language_with_identity_base(
        &self,
        language: &str,
        record: &LanguageRecordRow,
        identity_base: &str,
        facts: &[Record],
    ) -> Result<()> {
        self.replace_language_rows(language, record, facts)?;
        self.txn
            .open_table(LANGUAGE_IDENTITY_BASES)?
            .insert(language, identity_base)?;
        Ok(())
    }

    /// Replaces one stream's record row and whole standard-fact set, leaving
    /// the stream's identity base untouched.
    fn replace_language_rows(
        &self,
        language: &str,
        record: &LanguageRecordRow,
        facts: &[Record],
    ) -> Result<()> {
        let prefix = language_fact_prefix(language);
        let mut facts_table = self.txn.open_table(LANGUAGE_FACTS)?;
        let mut stale: Vec<Vec<u8>> = Vec::new();
        for row in facts_table.range(prefix.as_slice()..)? {
            let (key, _) = row?;
            let key = key.value();
            if !key.starts_with(&prefix) {
                break;
            }
            stale.push(key.to_vec());
        }
        for key in stale {
            facts_table.remove(key.as_slice())?;
        }
        for (ordinal, fact) in facts.iter().enumerate() {
            let json = serde_json::to_string(fact).context("serializing a standard fact record")?;
            facts_table.insert(
                language_fact_key(language, ordinal as u64).as_slice(),
                json.as_str(),
            )?;
        }
        drop(facts_table);
        self.txn
            .open_table(LANGUAGE_RECORDS)?
            .insert(language, to_bytes(record)?.as_slice())?;
        Ok(())
    }

    /// Drops one stream's record metadata row, its whole standard-fact set
    /// (every fact row under its key prefix) and its recorded identity-base
    /// row. Every other stream's record, facts and base are untouched.
    pub fn remove_language(&self, language: &str) -> Result<()> {
        let prefix = language_fact_prefix(language);
        let mut facts_table = self.txn.open_table(LANGUAGE_FACTS)?;
        let mut stale: Vec<Vec<u8>> = Vec::new();
        for row in facts_table.range(prefix.as_slice()..)? {
            let (key, _) = row?;
            let key = key.value();
            if !key.starts_with(&prefix) {
                break;
            }
            stale.push(key.to_vec());
        }
        for key in stale {
            facts_table.remove(key.as_slice())?;
        }
        drop(facts_table);
        self.txn.open_table(LANGUAGE_RECORDS)?.remove(language)?;
        self.txn
            .open_table(LANGUAGE_IDENTITY_BASES)?
            .remove(language)?;
        Ok(())
    }

    /// Persists one scan-history/state row, keyed by its scan id.
    pub fn put_scan_history(&self, row: &ScanHistoryRow) -> Result<()> {
        self.txn
            .open_table(SCAN_HISTORY)?
            .insert(row.scan_id.as_str(), to_bytes(row)?.as_slice())?;
        Ok(())
    }

    /// The stored per-stream record count visible to this transaction (its own
    /// pending writes included).
    pub fn len(&self) -> Result<usize> {
        let len = self.txn.open_table(LANGUAGE_RECORDS)?.len()?;
        Ok(usize::try_from(len).unwrap_or(usize::MAX))
    }

    /// True when this transaction sees no stored stream record.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Commits every write applied to this transaction.
    pub fn commit(self) -> Result<()> {
        self.txn.commit().context("committing the fact store")
    }
}

/// One read transaction over the last committed state.
pub struct ReadTxn {
    txn: redb::ReadTransaction,
}

impl ReadTxn {
    /// One stream's record metadata row, or `None` when none was stored.
    pub fn language_record(&self, language: &str) -> Result<Option<LanguageRecordRow>> {
        let Some(table) = read_table(&self.txn, LANGUAGE_RECORDS)? else {
            return Ok(None);
        };
        let Some(row) = table.get(language)? else {
            return Ok(None);
        };
        Ok(Some(from_bytes(row.value())?))
    }

    /// Every stored stream's record metadata row, in stream-id order.
    pub fn language_records(&self) -> Result<Vec<(String, LanguageRecordRow)>> {
        let Some(table) = read_table(&self.txn, LANGUAGE_RECORDS)? else {
            return Ok(Vec::new());
        };
        let mut records = Vec::new();
        for row in table.iter()? {
            let (key, value) = row?;
            records.push((key.value().to_string(), from_bytes(value.value())?));
        }
        Ok(records)
    }

    /// Every stored stream's recorded identity base, in stream-id order; a
    /// stream whose base was never recorded (or was cleared) reads as the empty
    /// string.
    pub fn language_identity_bases(&self) -> Result<Vec<(String, String)>> {
        let Some(records) = read_table(&self.txn, LANGUAGE_RECORDS)? else {
            return Ok(Vec::new());
        };
        let Some(bases) = read_table(&self.txn, LANGUAGE_IDENTITY_BASES)? else {
            let mut out = Vec::new();
            for row in records.iter()? {
                let (key, _) = row?;
                out.push((key.value().to_string(), String::new()));
            }
            return Ok(out);
        };
        let mut out = Vec::new();
        for row in records.iter()? {
            let (key, _) = row?;
            let language = key.value().to_string();
            let base = match bases.get(language.as_str())? {
                Some(value) => value.value().to_string(),
                None => String::new(),
            };
            out.push((language, base));
        }
        Ok(out)
    }

    /// One stream's whole standard-fact set, in stored ordinal order.
    pub fn language_facts(&self, language: &str) -> Result<Vec<Record>> {
        let Some(table) = read_table(&self.txn, LANGUAGE_FACTS)? else {
            return Ok(Vec::new());
        };
        let prefix = language_fact_prefix(language);
        let mut facts = Vec::new();
        for row in table.range(prefix.as_slice()..)? {
            let (key, value) = row?;
            let key = key.value();
            if !key.starts_with(&prefix) {
                break;
            }
            facts.push(
                serde_json::from_str(value.value())
                    .context("deserializing a standard fact record")?,
            );
        }
        Ok(facts)
    }

    /// One scan-history/state row by scan id, or `None` when absent.
    pub fn get_scan_history(&self, scan_id: &str) -> Result<Option<ScanHistoryRow>> {
        let Some(table) = read_table(&self.txn, SCAN_HISTORY)? else {
            return Ok(None);
        };
        let Some(row) = table.get(scan_id)? else {
            return Ok(None);
        };
        Ok(Some(from_bytes(row.value())?))
    }

    /// Every stored scan-history/state row, in scan-id order.
    pub fn iter_scan_history(&self) -> Result<Vec<ScanHistoryRow>> {
        let Some(table) = read_table(&self.txn, SCAN_HISTORY)? else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        for row in table.iter()? {
            let (_, value) = row?;
            rows.push(from_bytes(value.value())?);
        }
        Ok(rows)
    }

    /// The stored per-stream record count.
    pub fn len(&self) -> Result<usize> {
        let Some(table) = read_table(&self.txn, LANGUAGE_RECORDS)? else {
            return Ok(0);
        };
        let len = table.len()?;
        Ok(usize::try_from(len).unwrap_or(usize::MAX))
    }

    /// True when the store holds no stream record.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

#[cfg(test)]
mod tests;
