//! Incremental content: the snapshot **manifest** file-map builder, the shared
//! per-stream **fact store**, and the checkout-local toolchain cache.
//!
//! Three concerns live here:
//!
//! 1. [`Manifest`] — the snapshot `path -> git blob OID` file-map builder of a
//!    checkout's working tree ([`Manifest::build`] / [`Manifest::from_status`]).
//!    The blob OID is the manifest's content identity, never mtime: touching a
//!    file without changing a byte keeps the same OID; a byte edit changes the
//!    OID.
//!    The OID is git's own blob hash of the working-tree bytes
//!    ([`git2::Oid::hash_object`]), so the manifest is exactly the git content
//!    identity of the tree.
//!
//! 2. The shared **fact store** ([`FactStore`] over the redb substrate
//!    [`Store`]) — **one** redb database at `<git-common-dir>/apg/facts.db`
//!    shared by every worktree and branch of the repository, beside its
//!    external `facts.lock` writer gate. The store is **per stream**: a
//!    [`LanguageRecordRow`] per stream id (`language_records`), that stream's
//!    standard [`crate::schema::Record`] facts (`language_facts`, keyed by
//!    stream id and ordinal), and the scan-level [`ScanHistoryRow`] table
//!    (`scan_history`), beside the `meta` format marker
//!    ([`FACTS_FORMAT_VERSION`]). A scanner run's [`LanguageSet`] replaces one
//!    stream's record and whole fact set wholesale in a single committed write
//!    transaction, leaving every other stream untouched. Opening and every
//!    write transaction hold the exclusive `facts.lock` gate for its lifetime
//!    (never across a frontend run), waiting a bounded ~30 s before failing
//!    with a named contention error; reads take no lock.
//!
//! 3. The per-worktree toolchain cache layout ([`toolchain`]) — each frontend's
//!    own native build cache lives under the checkout's
//!    `apg/.trans/cache/<language>/`, resolved from the apg root alone. The
//!    store **never** touches it: it is neither the shared fact store nor under
//!    the git common dir, a store format or config change leaves it intact, and
//!    every worktree keeps its own.
//!
//! Every fact a scan records lives in the redb tables alone — the per-stream
//! record rows and standard-fact rows plus the scan-history table, beside the
//! `meta` format row. There are no `manifest.json`, `scan.json` or
//! `index/*.json` files beside `facts.db` — the store carries everything.

// The implementation is split across cohesive submodules — the snapshot
// manifest builder ([`manifest`]), the redb substrate and its `facts.lock`
// writer gate ([`store`]), the per-stream write-through fact set and the
// `FactStore` facade over the redb store ([`factset`], [`factstore`]), and the
// checkout-local toolchain cache layout ([`toolchain`]) — all re-exported here
// so `crate::cache::<name>` keeps resolving.

pub mod factset;
pub mod factstore;
pub mod manifest;
pub mod store;
pub mod toolchain;

pub use factset::*;
pub use factstore::*;
pub use manifest::*;
pub use store::*;
pub use toolchain::*;

#[cfg(test)]
mod tests;
