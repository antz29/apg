//! The in-flight, append-only stamp/feedback event log.
//!
//! The log is one redb database in the worktree's `apg/.trans/` (`stamp.redb`).
//! Every append inserts a new row under the next sequence number and never
//! overwrites or removes an earlier row: the log is insert-only, and the
//! `seq` assigned at append is strictly increasing. Appends run under
//! [`acquire_spec_lock`], the blocking durable-write flock every other durable
//! write takes, with the next `seq` read *inside* the write transaction — so a
//! concurrent append queues behind the lock and the sequence never repeats.
//!
//! The event payload stays generic: [`StampStore::append`] takes any
//! `serde::Serialize` value and [`StampStore::events`] reads back any
//! `serde::de::DeserializeOwned` value, so the event model owns the payload
//! while the store owns sequencing, ordering and durability.
//!
//! [`StampLog`] is the same event sequence held in memory: no redb handle,
//! lock or filesystem, so a gate or fold consumer runs over an injected log.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use redb::{
    Database, ReadOnlyDatabase, ReadableDatabase, ReadableTable, TableDefinition, TableError,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::artifacts::acquire_spec_lock;

use super::event::StampEvent;
use super::fold::{AuditState, fold_events};

/// The event log's redb file name inside a worktree's `apg/.trans/`.
pub const STAMP_DB_FILE: &str = "stamp.redb";

/// One row per event: the append-assigned sequence number -> the event's JSON
/// bytes, in sequence order.
const EVENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("events");

/// The event log path for a worktree's `apg/` layout directory:
/// `<apg_root>/.trans/stamp.redb`.
pub fn store_path(apg_root: &Path) -> PathBuf {
    apg_root.join(".trans").join(STAMP_DB_FILE)
}

/// An in-memory stamp/feedback event log: the `(seq, event)` pairs
/// [`StampStore::events`] returns, in ascending `seq` order, with the same
/// append-assigned strictly increasing sequence and no redb handle, lock or
/// filesystem. A gate or fold consumer takes an injected log in place of the
/// store so its decisions run purely.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StampLog {
    events: Vec<(u64, StampEvent)>,
}

impl StampLog {
    /// An empty log: no event, so every required stamp name is missing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps seq-ordered `(seq, event)` pairs — the shape
    /// [`StampStore::events`] yields — keeping them in the order given.
    pub fn from_events(events: Vec<(u64, StampEvent)>) -> Self {
        Self { events }
    }

    /// Appends `event` as the log's next event and returns the assigned `seq`:
    /// one past the last event's seq, or 1 for an empty log. The log is
    /// append-only; no earlier event is edited or removed.
    pub fn append(&mut self, event: StampEvent) -> u64 {
        let seq = self.events.last().map_or(1, |(seq, _)| seq + 1);
        self.events.push((seq, event));
        seq
    }

    /// Every event in ascending `seq` order — the sequence a gate matches
    /// effective stamps over and the audit-state fold reads.
    pub fn events(&self) -> &[(u64, StampEvent)] {
        &self.events
    }

    /// The audit state folded from this log, keyed by `items`' feedback FQNs
    /// ([`fold_events`]).
    pub fn fold(&self, items: &[String]) -> AuditState {
        fold_events(&self.events, items)
    }
}

/// The open store: a read-write [`Database`] for appends, or a
/// [`ReadOnlyDatabase`] for a reader that must never create the log.
enum StoreDb {
    ReadWrite(Database),
    ReadOnly(ReadOnlyDatabase),
}

impl StoreDb {
    fn begin_read(&self) -> Result<redb::ReadTransaction> {
        Ok(match self {
            StoreDb::ReadWrite(db) => db.begin_read()?,
            StoreDb::ReadOnly(db) => db.begin_read()?,
        })
    }

    fn begin_write(&self) -> Result<redb::WriteTransaction> {
        match self {
            StoreDb::ReadWrite(db) => Ok(db.begin_write()?),
            StoreDb::ReadOnly(_) => bail!("the stamp log was opened read-only"),
        }
    }
}

/// The worktree's in-flight event log: an insert-only redb store whose rows
/// are addressed by the `seq` assigned when each event was appended.
pub struct StampStore {
    db: StoreDb,
    /// The worktree's `apg/` layout directory, which roots the durable-write
    /// lock a later append takes.
    apg_root: PathBuf,
    path: PathBuf,
}

impl StampStore {
    /// Wraps an already-open redb database as the log for `apg_root`.
    ///
    /// This is the backend-agnostic primitive behind [`create`](Self::create):
    /// it adds sequencing and locking to whatever database the caller opened —
    /// the file-backed one this module creates, or an in-memory redb backend a
    /// test builds — so both exercise the same append path.
    pub fn from_database(db: Database, apg_root: &Path) -> StampStore {
        StampStore {
            db: StoreDb::ReadWrite(db),
            apg_root: apg_root.to_path_buf(),
            path: store_path(apg_root),
        }
    }

    /// Opens (or creates) the in-flight log for appending, creating
    /// `apg/.trans/` and the store on demand. An existing store is opened in
    /// place; nothing already appended is touched.
    pub fn create(apg_root: &Path) -> Result<StampStore> {
        let path = store_path(apg_root);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("creating the stamp log directory `{}`", parent.display())
            })?;
        }
        let db = if path.exists() {
            Database::open(&path)
        } else {
            Database::create(&path)
        }
        .with_context(|| format!("opening the stamp log `{}`", path.display()))?;
        Ok(StampStore::from_database(db, apg_root))
    }

    /// Opens the in-flight log for reading only, never creating it: a worktree
    /// without an event log answers `None` rather than an empty store.
    pub fn open(apg_root: &Path) -> Result<Option<StampStore>> {
        let path = store_path(apg_root);
        let exists = path
            .try_exists()
            .with_context(|| format!("reading the stamp log `{}`", path.display()))?;
        if !exists {
            return Ok(None);
        }
        let db = ReadOnlyDatabase::open(&path)
            .with_context(|| format!("opening the stamp log `{}`", path.display()))?;
        Ok(Some(StampStore {
            db: StoreDb::ReadOnly(db),
            apg_root: apg_root.to_path_buf(),
            path,
        }))
    }

    /// Appends `event` as a new row and returns the `seq` assigned to it.
    ///
    /// The append holds [`acquire_spec_lock`] across the whole sequence — read
    /// the highest assigned `seq`, insert the next one, commit — so appends
    /// queue behind the durable-write lock and `seq` is strictly increasing.
    /// No earlier row is ever overwritten or removed.
    pub fn append<E: Serialize>(&self, event: &E) -> Result<u64> {
        let payload = serde_json::to_vec(event).context("serialising a stamp log event")?;
        let _lock = acquire_spec_lock(&self.apg_root)?;
        let txn = self
            .db
            .begin_write()
            .with_context(|| format!("writing the stamp log `{}`", self.path.display()))?;
        let seq = {
            let mut table = txn
                .open_table(EVENTS)
                .with_context(|| format!("opening the stamp log `{}`", self.path.display()))?;
            // Rows iterate in key order, so the last row carries the highest
            // assigned `seq`; the next one follows it.
            let mut seq = 1;
            for row in table.iter()? {
                let (key, _) = row?;
                seq = key.value() + 1;
            }
            table
                .insert(seq, payload.as_slice())
                .with_context(|| format!("appending to the stamp log `{}`", self.path.display()))?;
            seq
        };
        txn.commit()
            .with_context(|| format!("committing the stamp log `{}`", self.path.display()))?;
        Ok(seq)
    }

    /// Every event in ascending `seq` order, each paired with its assigned
    /// sequence number. An empty (or never-appended) log reads as no events.
    pub fn events<E: DeserializeOwned>(&self) -> Result<Vec<(u64, E)>> {
        let txn = self
            .db
            .begin_read()
            .with_context(|| format!("reading the stamp log `{}`", self.path.display()))?;
        let table = match txn.open_table(EVENTS) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => {
                return Err(anyhow::Error::from(err))
                    .with_context(|| format!("opening the stamp log `{}`", self.path.display()));
            }
        };
        let mut events = Vec::new();
        for row in table.iter()? {
            let (key, value) = row?;
            let seq = key.value();
            let event = serde_json::from_slice(value.value())
                .with_context(|| format!("decoding stamp log event {seq}"))?;
            events.push((seq, event));
        }
        Ok(events)
    }
}
