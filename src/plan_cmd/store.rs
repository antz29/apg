//! The per-worktree plan store — the split, structured home of one plan.
//!
//! A worktree holds exactly one plan, and that plan lives in one store
//! directory per worktree at `apg/.trans/plan/`
//! ([`crate::specs::plan_store_dir`]). The directory holds exactly four kinds
//! of file:
//!
//! - `phase-<n>.jsonl` — one phase's metadata: its `PlanPhase` record, its
//!   `Gates` records, and the phase→task `Contains` (the containment
//!   lives with the phase).
//! - `tasks-<n>.jsonl` — that phase's task definitions: each `Task` record
//!   without its status, plus its `assigned-to`, `implements` and per-kind
//!   operation records — never the phase→task `Contains`.
//! - `planned.jsonl` — the plan-wide planned Implementation nodes and their
//!   containment `Contains` records (a planned node belongs to no single
//!   phase, so it is the one plan-wide bucket).
//! - `progress.jsonl` — one progress record per task carrying its status.
//!
//! The plans-tier file `.trans/plans/<project>.jsonl`
//! ([`crate::specs::plan_jsonl_path`]) is the store's companion, not the plan:
//! it holds feedback on plan targets — `Feedback` records and their `Reviews`
//! edges, and nothing else.
//!
//! What does not exist:
//!
//! - no `plan.jsonl` — the plan is split across the four buckets above;
//! - no `plans/<project>/` directory — the store has no per-project
//!   subdirectory;
//! - no plan-level `Plan` record anywhere in the store — the plan is implicit,
//!   born with the worktree and dead with it;
//! - no note store file — a note has no store home, so the plan-note ban
//!   holds: `Note`/`Details` records are never persisted;
//! - no migration of a legacy single-file plan — a legacy
//!   `.trans/plans/<project>.jsonl` plan is never read as, nor moved into, the
//!   store: overwriting or deleting it is data loss, so [`save_store`] refuses
//!   a companion that still holds one, naming the file and the store dir.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::artifacts;
use crate::schema::Record;
use crate::specs;

/// The plan store's injectable I/O seam: every read, write, listing, rename
/// and removal a plan-store operation performs.
///
/// The store's readers and writers resolve the worktree's `apg/.trans/plan/`
/// directory and its plans-tier companion as paths and hand every file
/// operation to a `StoreIo`, so the store has one real-filesystem
/// implementation ([`FsStoreIo`]) and one in-memory implementation that runs
/// with no filesystem, git or database I/O. The trait is object-safe, so a
/// caller may hold `&dyn StoreIo`.
///
/// Paths are the absolute store paths the store's own code builds: a bucket
/// file inside the store directory (`phase-<n>.jsonl`, `tasks-<n>.jsonl`,
/// `planned.jsonl`, `progress.jsonl`) or the plans-tier companion. A bucket
/// `write` takes the bucket's records and the caller's `durable` flag; the real
/// filesystem projects the write through the durable reingest funnel
/// ([`artifacts::write_jsonl_and_reingest_with_durable`]) when the worktree has
/// a branch `db.lbug`, and writes the bucket JSONL directly — atomic sibling
/// temp + rename via [`specs::write_jsonl`], change-only, an empty set removing
/// the file — when it does not.
pub trait StoreIo {
    /// Reads `path` as text; `Ok(None)` when the file does not exist.
    fn read(&self, path: &Path) -> anyhow::Result<Option<String>>;

    /// Whether `path` exists; the default derives it from [`Self::read`].
    fn exists(&self, path: &Path) -> anyhow::Result<bool> {
        Ok(self.read(path)?.is_some())
    }

    /// Lists the `*.jsonl` files directly under `dir`, in the store's natural
    /// numeric order ([`specs::jsonl_files`]): `phase-2.jsonl` before
    /// `phase-10.jsonl`. An absent directory lists empty.
    fn list(&self, dir: &Path) -> anyhow::Result<Vec<PathBuf>>;

    /// Writes `records` to `path` as the store's JSONL — one serialized record
    /// per line plus `\n`, the form [`jsonl_bytes`] renders — with an empty
    /// slice removing the file and creating nothing. On the real filesystem,
    /// when the worktree has no branch `db.lbug`, the bucket JSONL is written
    /// directly — change-only, atomically via a sibling temp and rename through
    /// [`specs::write_jsonl`] — after waiting on the worktree startup lock (the
    /// window a `--force` rebuild holds while `db.lbug` is discarded); when
    /// `db.lbug` exists the write goes through the durable reingest funnel
    /// ([`artifacts::write_jsonl_and_reingest_with_durable`]), so the session
    /// applies and projects it, and `durable` is that call's durable flag.
    fn write(&self, path: &Path, records: &[Record], durable: bool) -> anyhow::Result<()>;

    /// Renames `from` to `to`.
    fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()>;

    /// Removes `path` — a file, or an empty directory (the store directory
    /// once its last bucket is gone); an absent path is a successful no-op.
    fn remove(&self, path: &Path) -> anyhow::Result<()>;
}

/// In-memory [`StoreIo`]: file contents live in a map keyed by store path.
///
/// Directories are implicit in the paths held, so an empty directory never
/// exists to be listed, and removing a directory succeeds only once no file
/// remains under it. Every call is pure in-memory (no filesystem, git or
/// database I/O), so the store's read/write/list/rename/remove decisions run
/// without real I/O; `write`'s `durable` flag is accepted and ignored.
#[derive(Default)]
pub struct MemStoreIo {
    files: RefCell<BTreeMap<PathBuf, String>>,
}

impl StoreIo for MemStoreIo {
    fn read(&self, path: &Path) -> anyhow::Result<Option<String>> {
        Ok(self.files.borrow().get(path).cloned())
    }

    fn list(&self, dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
        fn natural_key(stem: &str) -> (&str, Option<&str>, &str) {
            match stem.char_indices().find(|(_, c)| c.is_ascii_digit()) {
                Some((start, _)) => {
                    let end = stem[start..]
                        .char_indices()
                        .find(|(_, c)| !c.is_ascii_digit())
                        .map_or(stem.len(), |(i, _)| start + i);
                    (&stem[..start], Some(&stem[start..end]), &stem[end..])
                }
                None => (stem, None, ""),
            }
        }
        fn cmp_digits(a: &str, b: &str) -> std::cmp::Ordering {
            let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        }
        let mut paths: Vec<PathBuf> = self
            .files
            .borrow()
            .keys()
            .filter(|p| p.parent() == Some(dir) && p.extension().is_some_and(|x| x == "jsonl"))
            .cloned()
            .collect();
        paths.sort_by(|a, b| {
            let (ap, an, ar) = natural_key(a.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
            let (bp, bn, br) = natural_key(b.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
            ap.cmp(bp)
                .then_with(|| match (an, bn) {
                    (Some(x), Some(y)) => cmp_digits(x, y),
                    _ => an.is_some().cmp(&bn.is_some()),
                })
                .then_with(|| ar.cmp(br))
                .then_with(|| a.cmp(b))
        });
        Ok(paths)
    }

    fn write(&self, path: &Path, records: &[Record], _durable: bool) -> anyhow::Result<()> {
        if records.is_empty() {
            self.files.borrow_mut().remove(path);
        } else {
            self.files
                .borrow_mut()
                .insert(path.to_path_buf(), jsonl_bytes(records)?);
        }
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let mut files = self.files.borrow_mut();
        let Some(content) = files.remove(from) else {
            anyhow::bail!("mem store: cannot rename absent `{}`", from.display());
        };
        files.insert(to.to_path_buf(), content);
        Ok(())
    }

    fn remove(&self, path: &Path) -> anyhow::Result<()> {
        let mut files = self.files.borrow_mut();
        if files.remove(path).is_some() {
            return Ok(());
        }
        if files.keys().any(|p| p.starts_with(path)) {
            anyhow::bail!("mem store: directory `{}` is not empty", path.display());
        }
        Ok(())
    }
}

/// Real-filesystem [`StoreIo`]: reads, lists, renames and removes on the
/// worktree's store paths, and writes each bucket JSONL directly (atomic
/// sibling temp + rename via [`specs::write_jsonl`], an empty set removing the
/// file) when the worktree has no branch `db.lbug` — waiting on the worktree
/// startup lock for a rebuild's transiently-discarded database window first —
/// or, when `db.lbug` exists, projects the write through the durable reingest
/// funnel ([`artifacts::write_jsonl_and_reingest_with_durable`]) rooted at the
/// resolved worktree `apg` root for the named project.
pub struct FsStoreIo {
    project_root: PathBuf,
    project: String,
}

impl StoreIo for FsStoreIo {
    fn read(&self, path: &Path) -> anyhow::Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn list(&self, dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
        Ok(specs::jsonl_files(dir))
    }

    fn write(&self, path: &Path, records: &[Record], durable: bool) -> anyhow::Result<()> {
        let db = self.project_root.join(specs::TRANS).join("db.lbug");
        if !db.exists() {
            // A rebuild holding session.lock may have discarded db.lbug
            // transiently (scan --force): wait on the startup lock and re-check
            // under it, unless taking it would invert the lock order or
            // self-deadlock (mirrors session::request's missing-db handling).
            let _lock = if crate::artifacts::db::spec_lock_held(&self.project_root)
                || crate::session::rebuild_guard_held(&self.project_root)
            {
                None
            } else {
                let lock = crate::session::socket::StartupLock::acquire(&self.project_root)?;
                if db.exists() {
                    drop(lock);
                    return artifacts::write_jsonl_and_reingest_with_durable(
                        &self.project_root,
                        path,
                        &self.project,
                        records,
                        durable,
                    );
                }
                Some(lock)
            };
            if records.is_empty() {
                return specs::write_jsonl(path, records);
            }
            let want = jsonl_bytes(records)?;
            if std::fs::read(path).is_ok_and(|on_disk| on_disk == want.as_bytes()) {
                return Ok(());
            }
            let mut tmp = path.as_os_str().to_owned();
            tmp.push(".tmp");
            let tmp = PathBuf::from(tmp);
            specs::write_jsonl(&tmp, records)?;
            std::fs::rename(&tmp, path)?;
            return Ok(());
        }
        artifacts::write_jsonl_and_reingest_with_durable(
            &self.project_root,
            path,
            &self.project,
            records,
            durable,
        )
    }

    fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(from, to)?;
        Ok(())
    }

    fn remove(&self, path: &Path) -> anyhow::Result<()> {
        let result = if path.is_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        match result {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// The plan-store directory of the named project's worktree.
///
/// This is the single point where a project name becomes a store directory:
/// [`super::envelope::project_apg_root`] resolves the name to its worktree's
/// `apg` layout root through the registry, and [`specs::plan_store_dir`] joins
/// that root's `.trans/plan`. It creates nothing, reads nothing and never
/// consults the cwd's own store, so `apg plan render <project>` run from the
/// default checkout reaches that project's worktree store, and `main` reaches
/// the main checkout's own (absent) one.
///
/// Every store reader and writer — `load_store`, `save_store` and any later
/// verb — resolves through this function, so a plan tool can never touch a
/// store other than the named project's.
pub fn project_store_dir(apg_root_hint: &Path, project: &str) -> anyhow::Result<PathBuf> {
    Ok(specs::plan_store_dir(&super::envelope::project_apg_root(
        apg_root_hint,
        project,
    )?))
}

/// The store's typed view of one `progress.jsonl` line: a task FQN and its
/// status.
///
/// It is deliberately **not** a [`crate::schema::Record`] variant. The progress
/// file exists for its statuses alone, while [`Record::Task`] is the record
/// shape it shares with the task definition because the projection merges one
/// flat record set. Reading a progress line through this type keeps `(fqn,
/// status)` and re-serializes as `{"fqn":…,"status":…}`; the line's `type` and
/// `title` fields (carried so the flat merge never blanks a definition) are
/// ignored.
///
/// A task has at most one line: a task absent from the file reads `planned`,
/// and if an FQN ever repeats the last line wins. A line's meaning is its
/// status only — editing a task's title never changes it.
///
/// [`Record::Task`]: crate::schema::Record::Task
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ProgressRecord {
    pub fqn: String,
    pub status: String,
}

/// Folds `progress.jsonl`'s lines into one status per task FQN — last line
/// wins, so a task whose status is re-applied ends on its final line.
///
/// A folded map may name an FQN no task record exists for; the store read
/// ignores such an orphan because it only applies statuses to the `Task`
/// records it loaded.
pub(crate) fn fold_progress(lines: Vec<ProgressRecord>) -> BTreeMap<String, String> {
    let mut statuses = BTreeMap::new();
    for line in lines {
        statuses.insert(line.fqn, line.status);
    }
    statuses
}

/// The shared read-side status normaliser: a stored task status that is absent
/// (the empty string) or the legacy `pending` reads `planned`, and every other
/// status passes through unchanged.
pub(crate) fn task_status_or_planned(status: &str) -> &str {
    match status {
        "" | "pending" => "planned",
        other => other,
    }
}

/// Writes the folded statuses into the `Task` records, so a task's stored status
/// is always the fold's value and never the (absent) task-definition copy. A
/// task with no progress line reads `planned`.
fn apply_progress(records: &mut [Record], statuses: &BTreeMap<String, String>) {
    for record in records {
        if let Record::Task { fqn, status, .. } = record {
            *status = task_status_or_planned(statuses.get(fqn).map(String::as_str).unwrap_or(""))
                .to_string();
        }
    }
}

/// The store's one read: every record of the named project's plan.
///
/// The directory is resolved through [`project_store_dir`] — never the cwd
/// checkout's own store — and its every file except `progress.jsonl` is read in
/// [`specs::jsonl_files`] order: a phase's `phase-<n>.jsonl` metadata, that
/// phase's `tasks-<n>.jsonl` definitions and the plan-wide `planned.jsonl`.
/// `progress.jsonl`, when present, is read through [`ProgressRecord`] and
/// folded into each [`Record::Task`]'s `status`: a task with no progress line
/// reads `planned`, a progress line naming no task is ignored, and the task's
/// stored status is whatever the fold yields (the task file never carries one).
///
/// The plans-tier companion [`specs::plan_jsonl_path`] is appended last and
/// contributes its `Feedback` records and their `Reviews` edges and **only**
/// those: a legacy single-file plan's retired `plan` line is skipped by name on
/// read, and its `PlanPhase`/`Task`/`PlannedNode` records are filtered out, so a
/// worktree whose only plan is the legacy file reads as an empty store (no
/// migration, no dual read).
///
/// An absent store directory and an absent companion file are both a successful
/// (possibly empty) read, never a `no plan` refusal — the empty-store refusal
/// belongs to the caller that requires a phase. A malformed line still fails
/// loudly through [`specs::read_jsonl`], naming the file and its 1-based line.
///
/// The returned record set is the same `Vec<Record>` shape the plan command
/// surface already consumes, so no caller needs two code paths.
pub fn load_store(apg_root_hint: &Path, project: &str) -> anyhow::Result<Vec<Record>> {
    let project_root = super::envelope::project_apg_root(apg_root_hint, project)?;
    let io = FsStoreIo {
        project_root: project_root.clone(),
        project: project.to_string(),
    };
    load_store_with_io(&io, &project_root, project)
}

/// [`load_store`] over an injected [`StoreIo`]: every read, listing and
/// existence check goes through `io`, against the store directory and
/// plans-tier companion under `apg_root` (the resolved worktree `apg` root).
///
/// The decisions are the same as [`load_store`]'s: absent store and absent
/// companion read empty; the store's non-progress `*.jsonl` files load in
/// `io.list` order; `progress.jsonl` folds last-wins into each task's status
/// (absent progress → `planned`, orphan progress ignored); the companion
/// contributes only its `Feedback`/`Reviews` records, with retired plan-store
/// lines skipped by name and every other record filtered out.
pub fn load_store_with_io(
    io: &dyn StoreIo,
    apg_root: &Path,
    project: &str,
) -> anyhow::Result<Vec<Record>> {
    let store_dir = specs::plan_store_dir(apg_root);
    let mut records: Vec<Record> = Vec::new();
    let mut progress_path: Option<PathBuf> = None;
    for path in io.list(&store_dir)? {
        if path
            .file_name()
            .is_some_and(|name| name == "progress.jsonl")
        {
            progress_path = Some(path);
            continue;
        }
        let Some(text) = io.read(&path)? else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let at = format!("{}:{}", path.display(), i + 1);
            if let Some(record) = specs::parse_jsonl_line::<Record>(line, &at)? {
                records.push(record);
            }
        }
    }
    let statuses = match progress_path {
        Some(path) => {
            let mut lines: Vec<ProgressRecord> = Vec::new();
            if let Some(text) = io.read(&path)? {
                for (i, line) in text.lines().enumerate() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let at = format!("{}:{}", path.display(), i + 1);
                    if let Some(record) = specs::parse_jsonl_line::<ProgressRecord>(line, &at)? {
                        lines.push(record);
                    }
                }
            }
            fold_progress(lines)
        }
        None => BTreeMap::new(),
    };
    apply_progress(&mut records, &statuses);

    let companion = specs::plan_jsonl_path(apg_root, project);
    if let Some(text) = io.read(&companion)? {
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let at = format!("{}:{}", companion.display(), i + 1);
            if let Some(record) = specs::parse_jsonl_line::<Record>(line, &at)?
                && matches!(record, Record::Feedback { .. } | Record::Reviews { .. })
            {
                records.push(record);
            }
        }
    }
    Ok(records)
}

/// The store's bucket layout for one record set — each store file's records,
/// keyed by the phase number a file name carries.
#[derive(Default)]
pub(crate) struct StoreBuckets {
    /// `phase-<n>.jsonl` — its `PlanPhase` record plus its
    /// `Contains`/`Gates` records.
    pub phases: BTreeMap<u32, Vec<Record>>,
    /// `tasks-<n>.jsonl` — its `Task` records (status emptied) plus their
    /// `assigned-to`/`implements`/`target`/per-kind operation records.
    pub tasks: BTreeMap<u32, Vec<Record>>,
    /// `planned.jsonl` — the `PlannedNode` records and their containment
    /// `Contains` records.
    pub planned: Vec<Record>,
    /// `progress.jsonl` — one status-bearing `Task` record per task.
    pub progress: Vec<Record>,
    /// The plans-tier companion — `Feedback` records and their `Reviews` edges.
    pub companion: Vec<Record>,
}

/// The phase number a phase FQN (`<project>/plan.phase-<n>`) names: the digits
/// after `plan.phase-`, parsed (so `phase-01` and `phase-7` both canonicalize to
/// a file name's bare number). `None` for anything that is not a phase FQN.
fn phase_number(fqn: &str) -> Option<u32> {
    fqn.rsplit_once("plan.phase-")?.1.parse().ok()
}

/// The phase number a task FQN (`<project>/plan.phase-<n>.task-<k>`) belongs to.
pub(crate) fn task_phase(fqn: &str) -> Option<u32> {
    phase_number(fqn.rsplit_once(".task-")?.0)
}

/// Buckets one plan record set by owning store file.
///
/// Each record lands in exactly one bucket (a duplicate would double a record
/// in the flat merge [`load_store`] returns):
///
/// - `Phase`/`Gates`/`Contains` sourced by a phase FQN → that
///   phase's file (so the phase→task containment lives with the phase);
/// - `Task` → its phase's task file, status emptied, plus a status-bearing
///   progress record (an unset status reads `planned`);
/// - `assigned-to`/`implements`/`target`/per-kind operation records sourced by
///   a task FQN → that task's phase's task file;
/// - `PlannedNode` and any `Contains` targeting a planned FQN → `planned.jsonl`
///   (a planned node belongs to no single phase);
/// - `Feedback`/`Reviews` → the plans-tier companion.
///
/// Dropped, with no store home: `Note`/`Details` (the plan-note ban — a note is
/// never persisted), a plan-level `Contains` (source `<project>/plan` — the
/// plan is implicit), and any other record.
pub(crate) fn bucket_records(project: &str, records: &[Record]) -> StoreBuckets {
    let mut buckets = StoreBuckets::default();
    let planned_fqns: BTreeSet<&str> = records
        .iter()
        .filter_map(|record| match record {
            Record::PlannedNode { fqn, .. } => Some(fqn.as_str()),
            _ => None,
        })
        .collect();
    let plan_fqn = format!("{project}/plan");
    for record in records {
        match record {
            Record::Note { .. } | Record::Details { .. } => {}
            Record::PlanPhase { number, .. } => {
                buckets
                    .phases
                    .entry(*number)
                    .or_default()
                    .push(record.clone());
            }
            Record::Task { fqn, title, status } => {
                let Some(n) = task_phase(fqn) else {
                    continue;
                };
                buckets.tasks.entry(n).or_default().push(Record::Task {
                    fqn: fqn.clone(),
                    title: title.clone(),
                    status: String::new(),
                });
                buckets.progress.push(Record::Task {
                    fqn: fqn.clone(),
                    title: title.clone(),
                    status: task_status_or_planned(status).to_string(),
                });
            }
            Record::Contains { from, to, .. } => {
                if from == &plan_fqn {
                    continue;
                }
                if planned_fqns.contains(to.as_str()) {
                    buckets.planned.push(record.clone());
                } else if let Some(n) = phase_number(from) {
                    buckets.phases.entry(n).or_default().push(record.clone());
                } else if let Some(n) = task_phase(from) {
                    buckets.tasks.entry(n).or_default().push(record.clone());
                }
            }
            Record::Gates { from, .. } => {
                if let Some(n) = phase_number(from) {
                    buckets.phases.entry(n).or_default().push(record.clone());
                }
            }
            Record::PlannedNode { .. } => buckets.planned.push(record.clone()),
            Record::Feedback { .. } | Record::Reviews { .. } => {
                buckets.companion.push(record.clone());
            }
            Record::AssignedTo { from, .. }
            | Record::Implements { from, .. }
            | Record::Target { from, .. }
            | Record::ModuleCreate { from, .. }
            | Record::ModuleModify { from, .. }
            | Record::ModuleDelete { from, .. }
            | Record::ModuleMove { from, .. }
            | Record::ModuleRename { from, .. }
            | Record::FileCreate { from, .. }
            | Record::FileModify { from, .. }
            | Record::FileDelete { from, .. }
            | Record::FileMove { from, .. }
            | Record::FileRename { from, .. }
            | Record::StructCreate { from, .. }
            | Record::StructModify { from, .. }
            | Record::StructDelete { from, .. }
            | Record::StructMove { from, .. }
            | Record::StructRename { from, .. }
            | Record::FunctionCreate { from, .. }
            | Record::FunctionModify { from, .. }
            | Record::FunctionDelete { from, .. }
            | Record::FunctionMove { from, .. }
            | Record::FunctionRename { from, .. } => {
                if let Some(n) = task_phase(from) {
                    buckets.tasks.entry(n).or_default().push(record.clone());
                }
            }
            _ => {}
        }
    }
    buckets
}

/// A bucket's serialized JSONL bytes, in exactly the form
/// [`specs::write_jsonl`] writes (one `serde_json::to_string` plus `\n` per
/// record) so the change check compares like for like.
fn jsonl_bytes(records: &[Record]) -> anyhow::Result<String> {
    let mut s = String::new();
    for record in records {
        s.push_str(&serde_json::to_string(record)?);
        s.push('\n');
    }
    Ok(s)
}

/// Whether writing `records` to `path` would change the file: an absent file
/// with a non-empty bucket differs, an existing file with byte-identical
/// content does not, and an empty bucket differs only when a file is present
/// (its desired state is "no file"). The store is read through `io`, so the
/// check works over any [`StoreIo`].
fn bucket_changed(io: &dyn StoreIo, path: &Path, records: &[Record]) -> anyhow::Result<bool> {
    let want = jsonl_bytes(records)?;
    if want.is_empty() {
        return io.exists(path);
    }
    Ok(io.read(path)?.as_deref() != Some(want.as_str()))
}

/// The bucket a store file name carries: `phase-<n>.jsonl` or
/// `tasks-<n>.jsonl` with a parseable numeric run, as `(is_tasks, n)`. `None`
/// for everything else — `planned.jsonl`, `progress.jsonl`, a non-matching
/// prefix and a stem whose numeric run does not parse.
fn bucket_number(path: &Path) -> Option<(bool, u32)> {
    let stem = path.file_stem()?.to_str()?;
    let (prefix, digits) = stem.split_once('-')?;
    let is_tasks = match prefix {
        "phase" => false,
        "tasks" => true,
        _ => return None,
    };
    Some((is_tasks, digits.parse().ok()?))
}

/// The store's one write: every bucket of the named project's plan.
///
/// The store directory is resolved through [`project_store_dir`] and the
/// funnel root is that same resolution's **worktree** `apg` root, so the write
/// opens, guards and projects into the project's branch DB — never the cwd
/// checkout's when the two differ.
///
/// A bucket is every phase and task file the store currently holds: the
/// bucket map's entries plus every `phase-<n>.jsonl`/`tasks-<n>.jsonl`
/// [`specs::jsonl_files`] lists on disk, written as an empty slice when the
/// bucket map has no entry for it. Records are bucketed by [`bucket_records`]
/// and written bucket by bucket through
/// [`StoreIo::write`], one call per bucket whose
/// serialized content differs from the file on disk, ordered phase files →
/// task files → `planned.jsonl` → the plans-tier companion → `progress.jsonl`
/// **last**, so a removed phase's files are gone before the final projection
/// carries the true statuses. A status-only transition therefore rewrites
/// `progress.jsonl` alone, and an unrelated save leaves every other bucket
/// byte-identical (its file untouched, never reprojected). The one exception is
/// a phase's one-way completion latch: the save derives the stamp evidence once
/// for the resolved worktree `apg` root
/// ([`crate::artifacts::stamp::gate::implementation_phase_stamps`]) and folds it
/// through [`super::status::latch_completed_phases`] (injected via
/// [`StampSource`] by [`save_store_with_io`]), so a save latches a phase
/// exactly while the phase owns a non-empty task set, every task is `done` or
/// `cancelled`, its `review:implementation-phase-<n>` stamp is present and
/// current, and zero open Feedback reviews the phase or its tasks — never a
/// recorded review — adding only `completion` to that phase's file and leaving
/// an unlatched phase's wire form unchanged.
///
/// The write is **fail-closed against a legacy plan**: when the plans-tier
/// companion exists and holds a line that is not `Feedback`/`Reviews` — the
/// retired `plan` line included, which `specs::parse_jsonl_line` skips on
/// every ordinary read — the save returns an error naming the companion and the
/// store dir and writes nothing. [`bucket_records`] gives a legacy
/// `plan`/`PlanPhase`/`Task`/`PlannedNode` no companion home and
/// [`bucket_changed`] reads an empty bucket as "desired state = no file", so
/// without the guard a save would delete (or, carrying feedback, overwrite) the
/// user's plan. The guard reads the file line by line, never the masked
/// `read_jsonl` result and never the in-memory bucket, so a skipped `plan` line
/// counts as legacy-plan-present and both cases refuse; a feedback-only
/// companion is unaffected.
///
/// An emptied bucket is one funnel call with an empty slice, which deletes its
/// file and detaches its nodes — so a bucket the map no longer has (a phase's
/// last task removed, or the phase itself) leaves neither its file nor its
/// graph rows behind. Once the store directory holds no file it is removed
/// too, so a fully emptied plan leaves no directory behind. `Note`/`Details` and
/// a plan-level `Contains` have no bucket and are dropped (see
/// [`bucket_records`]).
pub fn save_store(apg_root_hint: &Path, project: &str, records: &[Record]) -> anyhow::Result<()> {
    save_store_with_durable(apg_root_hint, project, records, false)
}

/// The implementation-phase stamp evidence a plan-store save folds into its
/// one-way completion latch.
///
/// The save decision takes this evidence injected rather than reading the git
/// stamp log itself, so the save path runs over an in-memory store with no
/// filesystem, git or database I/O; [`save_store_with_durable`] builds the real
/// evidence from the worktree's stamp log
/// ([`crate::artifacts::stamp::gate::implementation_phase_stamps`]) and hands
/// it through.
#[derive(Default, Clone, Debug)]
pub struct StampSource {
    stamps: BTreeMap<u32, String>,
}

impl StampSource {
    /// No current implementation-phase stamp: no phase latches unless it
    /// already carries the latch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Injected evidence: each phase number mapped to its current
    /// `review:implementation-phase-<n>` stamp sha.
    pub fn from_stamps(stamps: BTreeMap<u32, String>) -> Self {
        Self { stamps }
    }

    /// The phase number → current stamp sha map the latch derives over.
    pub fn stamps(&self) -> &BTreeMap<u32, String> {
        &self.stamps
    }
}

/// Like [`save_store`], but forwards `durable` to
/// [`artifacts::write_jsonl_and_reingest_with_durable`] so the caller can wait
/// behind every earlier pending write's durable step.
pub fn save_store_with_durable(
    apg_root_hint: &Path,
    project: &str,
    records: &[Record],
    durable: bool,
) -> anyhow::Result<()> {
    let project_root = super::envelope::project_apg_root(apg_root_hint, project)?;
    let io = FsStoreIo {
        project_root: project_root.clone(),
        project: project.to_string(),
    };
    let stamps = StampSource::from_stamps(
        crate::artifacts::stamp::gate::implementation_phase_stamps(&project_root)?,
    );
    save_store_with_io(&io, &project_root, project, records, durable, &stamps)
}

/// [`save_store`] over an injected [`StoreIo`] with the phase's stamp evidence
/// injected through [`StampSource`].
///
/// Every read, listing, write and removal goes through `io`, against the store
/// directory and plans-tier companion under `apg_root` (the resolved worktree
/// `apg` root): the legacy-companion guard reads the companion through `io` and
/// refuses before any write; the latch folds `stamps` through
/// [`super::status::latch_completed_phases`]; records are bucketed by
/// [`bucket_records`]; the bucket set is the map's entries plus every
/// `phase-<n>.jsonl`/`tasks-<n>.jsonl` `io.list` returns; each changed bucket
/// ([`bucket_changed`]) is written through `io` in phase → tasks → planned →
/// companion → progress order; and the store directory is removed through `io`
/// once it lists no file.
pub fn save_store_with_io(
    io: &dyn StoreIo,
    apg_root: &Path,
    project: &str,
    records: &[Record],
    durable: bool,
    stamps: &StampSource,
) -> anyhow::Result<()> {
    let store_dir = specs::plan_store_dir(apg_root);
    let companion = specs::plan_jsonl_path(apg_root, project);

    // Fail closed before any write: the companion may still be an
    // installed-binary plan, and its records have no companion bucket, so an
    // empty bucket would delete it and a feedback-carrying one overwrite it.
    // The helper is consulted line by line, not through the masked `read_jsonl`
    // result: a retired `plan` line (skipped as `None` on every ordinary read)
    // counts as legacy-plan-present, so the guard never becomes a silent pass.
    if let Some(text) = io.read(&companion)? {
        let mut legacy = false;
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let at = format!("{}:{}", companion.display(), i + 1);
            if !matches!(
                specs::parse_jsonl_line::<Record>(line, &at)?,
                Some(Record::Feedback { .. } | Record::Reviews { .. })
            ) {
                legacy = true;
            }
        }
        if legacy {
            anyhow::bail!(
                "plan write refused: the plans-tier companion `{}` holds a legacy single-file plan, \
                 not plans-tier feedback — the plan store never migrates or deletes a legacy plan. \
                 Migrate its plan into the split store `{}` (`phase-<n>.jsonl`, `tasks-<n>.jsonl`, \
                 `planned.jsonl`, `progress.jsonl`) or delete `{}` explicitly, then retry.",
                companion.display(),
                store_dir.display(),
                companion.display()
            );
        }
    }

    // One-way latch: a phase whose verdict holds gains `completion: Some(true)`
    // and an already-latched phase keeps it, so an unlatched phase still
    // serializes exactly as before. The verdict rests on the injected
    // implementation-phase stamp evidence, never a recorded review.
    let records = super::status::latch_completed_phases(records, stamps.stamps());
    let buckets = bucket_records(project, &records);

    let mut phases: BTreeSet<u32> = buckets.phases.keys().copied().collect();
    let mut tasks: BTreeSet<u32> = buckets.tasks.keys().copied().collect();
    for path in io.list(&store_dir)? {
        let Some((is_tasks, n)) = bucket_number(&path) else {
            continue;
        };
        if is_tasks {
            tasks.insert(n);
        } else {
            phases.insert(n);
        }
    }

    let mut writes: Vec<(PathBuf, Vec<Record>)> = Vec::new();
    for n in phases {
        writes.push((
            store_dir.join(format!("phase-{n}.jsonl")),
            buckets.phases.get(&n).cloned().unwrap_or_default(),
        ));
    }
    for n in tasks {
        writes.push((
            store_dir.join(format!("tasks-{n}.jsonl")),
            buckets.tasks.get(&n).cloned().unwrap_or_default(),
        ));
    }
    writes.push((store_dir.join("planned.jsonl"), buckets.planned));
    writes.push((companion, buckets.companion));
    writes.push((store_dir.join("progress.jsonl"), buckets.progress));

    for (path, bucket) in writes {
        if bucket_changed(io, &path, &bucket)? {
            io.write(&path, &bucket, durable)?;
        }
    }

    if io.list(&store_dir)?.is_empty() {
        io.remove(&store_dir)?;
    }
    Ok(())
}
