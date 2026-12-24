//! The per-worktree session server: one held lbug connection shared by every
//! client connection through a single request queue, and its lifecycle.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::artifacts::{ArtifactDb, PreviousScan};
use crate::layers::NodeFile;
use crate::schema::Record;

use super::durable::{self, PendingWrite};
use super::protocol;

/// A queued request and the channel its response lines are written back on.
type QueuedRequest = (protocol::Request, mpsc::Sender<Vec<protocol::Response>>);

/// A query result's column names in order plus one column-name to
/// stringified-value object per row.
pub type QueryRows = (Vec<String>, Vec<serde_json::Map<String, serde_json::Value>>);

/// A held blocking `specs.lock` acquisition returned by
/// [`SessionIo::acquire_spec_lock`]. Production holds the real flock guard
/// (dropping it releases the flock); a fake seam returns [`SpecLockHold::no_lock`].
#[must_use = "dropping the hold releases the specs.lock flock"]
pub struct SpecLockHold {
    _guard: Option<crate::artifacts::SpecLockGuard>,
}

impl SpecLockHold {
    /// A no-op hold for a seam that acquires no real lock file.
    pub fn no_lock() -> Self {
        Self { _guard: None }
    }
}

/// The session's injectable I/O seam: every database, layout-root or git
/// operation [`SessionServer`] performs, so a fake implementation can stand in
/// for the database and the layout in a pure in-memory test.
///
/// [`ArtifactDb`] is the production implementation, each method delegating to
/// the existing handle and on-disk/git call. The trait is object-safe (the
/// opening hook is a `Sized`-bounded associated function), so the server can
/// hold it as a trait object.
pub trait SessionIo {
    /// Opens a session I/O handle over the layout root's `apg/.trans/db.lbug`.
    fn open_handle(apg_root: &Path) -> anyhow::Result<Self>
    where
        Self: Sized;

    /// Runs `cypher` on the held database and returns the result's column
    /// names in order plus one column-name to stringified-value object per
    /// result row.
    fn query_rows(&self, cypher: &str) -> anyhow::Result<QueryRows>;

    /// Returns the scanned and planned code-FQN universes the write path
    /// validates `implemented-by`/`details` targets against.
    fn code_universes(&self) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)>;

    /// Reads every durable node file under `apg_root`'s `apg/layers/` as the
    /// disk node base.
    fn read_existing_nodes(&self, apg_root: &Path) -> anyhow::Result<Vec<NodeFile>>;

    /// Appends the transient plan/feedback records under `apg_root` to
    /// `records`.
    fn append_transient_records(
        &self,
        apg_root: &Path,
        records: &mut Vec<Record>,
    ) -> anyhow::Result<()>;

    /// Applies the projection delta — detaching `deletes` and merging
    /// `records` — to the held database in one transaction.
    fn apply_projection(
        &self,
        deletes: &BTreeSet<String>,
        records: &[Record],
    ) -> anyhow::Result<()>;

    /// Re-projects each `PlanPhase` node's derived `completion` column from
    /// the assembled transient `records` on the held database, with no
    /// second `ArtifactDb::open`.
    fn reproject_plan_completion(&self, apg_root: &Path, records: &[Record]) -> anyhow::Result<()>;

    /// Records one identity in the held database's pending-removal ledger,
    /// MERGEing the `PendingRemoval` row on the session's held handle.
    fn record_pending_removal_on(&self, fqn: &str) -> anyhow::Result<()>;

    /// Makes one pending write durable: serialises its node files, makes the
    /// one git commit, and refreshes the held `Scan` row to the post-commit
    /// git state.
    fn commit_pending(&self, pending: &PendingWrite) -> anyhow::Result<()>;

    /// Re-anchors the held database's single `Scan` row to the given git
    /// state.
    fn refresh_scan(
        &self,
        git_sha: Option<&str>,
        git_clean: Option<bool>,
        content_key: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Reads the single `Scan` row from the held database as the recorded scan
    /// state, with `None` when the row is absent or carries no recorded sha.
    fn recorded_scan(&self) -> anyhow::Result<Option<crate::git::RecordedScan>>;

    /// Answers whether the held database carries pending state — the
    /// `PendingRemoval` ledger folded with each durable node table's
    /// `updated = 1` row count — with a read error returned as `Err`, never a
    /// silent pending.
    fn pending_state(&self) -> anyhow::Result<bool>;

    /// Flushes the held database's WAL into its main file so the database file
    /// is self-contained when the handle closes (the splice seed clones the
    /// file, not the sidecars).
    fn checkpoint(&self) -> anyhow::Result<()>;

    /// Runs the schema-shape probe against the held database, returning the
    /// seed fallback when the held database's structural fingerprint cannot be
    /// read or differs from this binary's expected schema.
    fn schema_compatible(&self) -> Result<(), crate::splice::seed::SeedFallback>;

    /// Computes the held database's authored/transient digest through the same
    /// canonical fold the splice seed compares against the tree, over the held
    /// handle's `query_rows` (no second open, no `session::request`).
    fn authored_digest(&self) -> Result<String, crate::splice::seed::SeedFallback>;

    /// Captures the held database's previous-scan snapshot (scanned/planned
    /// universes, recorded kinds, `Agent` records, content key). Defaults to
    /// fail-closed `None` for seams without a database handle; production
    /// reads through the held handle's `query_rows` (no second open, no
    /// `session::request`).
    fn previous_scan(&self) -> Option<PreviousScan> {
        None
    }

    /// Acquires the exclusive blocking `apg/.trans/specs.lock` flock for the
    /// transient/reproject/pending-removal critical section, held until the
    /// returned guard drops.
    fn acquire_spec_lock(&self, apg_root: &Path) -> anyhow::Result<SpecLockHold>;

    /// Attempts the same exclusive `apg/.trans/specs.lock` flock as
    /// [`SessionIo::acquire_spec_lock`] without blocking: `Ok(Some(hold))`
    /// when acquired, `Ok(None)` on contention, and `Err` on any other
    /// failure.
    fn try_acquire_spec_lock(&self, apg_root: &Path) -> anyhow::Result<Option<SpecLockHold>>;

    /// Runs the project membership guard for `project`, or the universal
    /// project-context guard when `project` is `None`.
    fn membership_guard(&self, apg_root: &Path, project: Option<&str>) -> anyhow::Result<()>;

    /// Answers whether `apg_root`'s `apg/.trans/db.lbug` exists.
    fn db_present(&self, apg_root: &Path) -> bool;

    /// Captures the git state of the repo containing `apg_root`.
    fn git_state(&self, apg_root: &Path) -> crate::git::GitState;

    /// Evaluates freshness from one captured `GitState`, the held-handle
    /// probes (`recorded_scan`, `pending_state`, `schema_compatible`,
    /// `authored_digest`, `previous_scan`) and the tree authored digest.
    fn freshness_snapshot(
        &self,
        apg_root: &Path,
        current: crate::git::GitState,
    ) -> crate::git::FreshnessSnapshot;

    /// Assembles the project's transient records, substituting `substitute`
    /// for its listed file (or appending it when the listing omits it).
    fn assembled_records(
        &self,
        apg_root: &Path,
        project: &str,
        substitute: Option<(&Path, &[Record])>,
    ) -> anyhow::Result<Vec<Record>>;

    /// Writes `records` as JSONL atomically: a non-empty set is written to a
    /// `.tmp` sibling and renamed over `path`; an empty set removes `path`.
    fn write_jsonl_atomic(&self, path: &Path, records: &[Record]) -> anyhow::Result<()>;

    /// Canonicalises `path` for identity comparison, tolerating a missing
    /// leaf (a staged deletion) and falling back to the lexical path.
    fn canonical_path(&self, path: &Path) -> PathBuf;
}

impl SessionIo for ArtifactDb {
    fn open_handle(apg_root: &Path) -> anyhow::Result<Self> {
        ArtifactDb::open(apg_root)
    }

    fn query_rows(&self, cypher: &str) -> anyhow::Result<QueryRows> {
        let conn = self.conn()?;
        let result = conn.query(cypher)?;
        let names = result.get_column_names();
        let mut rows = Vec::new();
        for row in result {
            let mut object = serde_json::Map::new();
            for (index, name) in names.iter().enumerate() {
                let value = row.get(index).map(|v| v.to_string()).unwrap_or_default();
                object.insert(name.clone(), serde_json::Value::String(value));
            }
            rows.push(object);
        }
        Ok((names, rows))
    }

    fn code_universes(&self) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
        self.code_universes_from_db()
    }

    fn read_existing_nodes(&self, apg_root: &Path) -> anyhow::Result<Vec<NodeFile>> {
        crate::layers::read_existing_nodes(apg_root)
    }

    fn append_transient_records(
        &self,
        apg_root: &Path,
        records: &mut Vec<Record>,
    ) -> anyhow::Result<()> {
        crate::layers::write::append_transient_records(apg_root, records)
    }

    fn apply_projection(
        &self,
        deletes: &BTreeSet<String>,
        records: &[Record],
    ) -> anyhow::Result<()> {
        ArtifactDb::reingest_layers_on(self, deletes, records)
    }

    fn reproject_plan_completion(&self, apg_root: &Path, records: &[Record]) -> anyhow::Result<()> {
        ArtifactDb::reproject_plan_completion_on(self, apg_root, records)
    }

    fn record_pending_removal_on(&self, fqn: &str) -> anyhow::Result<()> {
        ArtifactDb::record_pending_removal(self, fqn)
    }

    fn commit_pending(&self, pending: &PendingWrite) -> anyhow::Result<()> {
        durable::commit_pending(pending, self)
    }

    fn refresh_scan(
        &self,
        git_sha: Option<&str>,
        git_clean: Option<bool>,
        content_key: Option<&str>,
    ) -> anyhow::Result<()> {
        ArtifactDb::refresh_scan_row(self, git_sha, git_clean, content_key)
    }

    fn recorded_scan(&self) -> anyhow::Result<Option<crate::git::RecordedScan>> {
        ArtifactDb::recorded_scan_from_db(self)
    }

    fn pending_state(&self) -> anyhow::Result<bool> {
        ArtifactDb::pending_state_result_from_db(self)
    }

    fn checkpoint(&self) -> anyhow::Result<()> {
        self.conn()?.query("CHECKPOINT")?;
        Ok(())
    }

    fn schema_compatible(&self) -> Result<(), crate::splice::seed::SeedFallback> {
        crate::splice::seed::validate_compatible_with(|cypher| self.query_rows(cypher))
    }

    fn authored_digest(&self) -> Result<String, crate::splice::seed::SeedFallback> {
        crate::splice::seed::seed_authored_identity_with(|cypher| self.query_rows(cypher))
    }

    fn previous_scan(&self) -> Option<PreviousScan> {
        ArtifactDb::capture_previous_scan_from_db(self)
    }

    fn acquire_spec_lock(&self, apg_root: &Path) -> anyhow::Result<SpecLockHold> {
        Ok(SpecLockHold {
            _guard: Some(crate::artifacts::acquire_spec_lock(apg_root)?),
        })
    }

    fn try_acquire_spec_lock(&self, apg_root: &Path) -> anyhow::Result<Option<SpecLockHold>> {
        Ok(
            crate::artifacts::try_acquire_spec_lock(apg_root)?.map(|guard| SpecLockHold {
                _guard: Some(guard),
            }),
        )
    }

    fn membership_guard(&self, apg_root: &Path, project: Option<&str>) -> anyhow::Result<()> {
        match project {
            Some(project) => crate::git::require_membership(apg_root, project),
            None => crate::git::require_project_context(apg_root),
        }
    }

    fn db_present(&self, apg_root: &Path) -> bool {
        apg_root.join(crate::specs::TRANS).join("db.lbug").exists()
    }

    fn git_state(&self, apg_root: &Path) -> crate::git::GitState {
        crate::git::git_state(apg_root)
    }

    fn freshness_snapshot(
        &self,
        apg_root: &Path,
        current: crate::git::GitState,
    ) -> crate::git::FreshnessSnapshot {
        crate::git::freshness_snapshot_with_probes(
            apg_root,
            current,
            || Ok(true),
            || self.recorded_scan(),
            || self.pending_state(),
            || self.schema_compatible(),
            || self.authored_digest(),
            || crate::splice::seed::tree_authored_identity_with(apg_root, self.previous_scan()),
        )
    }

    fn assembled_records(
        &self,
        apg_root: &Path,
        project: &str,
        substitute: Option<(&Path, &[Record])>,
    ) -> anyhow::Result<Vec<Record>> {
        crate::artifacts::project::assembled_records(apg_root, project, substitute)
    }

    fn write_jsonl_atomic(&self, path: &Path, records: &[Record]) -> anyhow::Result<()> {
        if records.is_empty() {
            return crate::specs::write_jsonl(path, records);
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        crate::specs::write_jsonl(&tmp, records)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    fn canonical_path(&self, path: &Path) -> PathBuf {
        crate::git::state::canonical_allow_missing(path)
    }
}

/// The lifecycle phase of a worktree's live session process.
///
/// The states cycle strictly `Starting -> Active -> Closing -> Closed ->
/// Starting`: [`Starting`](Self::Starting) opens the database handle and binds
/// the socket, [`Active`](Self::Active) serves requests,
/// [`Closing`](Self::Closing) stops attaching new clients and drains pending
/// writes durably, and [`Closed`](Self::Closed) lets a new caller start the
/// session again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleState {
    /// The session is opening its database handle and binding its socket.
    Starting,
    /// The session is serving requests.
    Active,
    /// The session is closing: no new client attaches and pending writes drain
    /// durably.
    Closing,
    /// The session has finished closing.
    Closed,
}

impl LifecycleState {
    /// Advances to `next` when it is the lifecycle cycle's next state, refusing
    /// every other transition.
    pub fn transition(self, next: LifecycleState) -> anyhow::Result<LifecycleState> {
        let expected = match self {
            LifecycleState::Starting => LifecycleState::Active,
            LifecycleState::Active => LifecycleState::Closing,
            LifecycleState::Closing => LifecycleState::Closed,
            LifecycleState::Closed => LifecycleState::Starting,
        };
        if next != expected {
            anyhow::bail!(
                "invalid session lifecycle transition {self:?} -> {next:?} (expected {expected:?})"
            );
        }
        Ok(next)
    }
}

/// The session loop's idle-timeout decision: given the current `deadline` (the
/// superseded deadline — a received request always resets it), the configured
/// `idle_timeout`, the current instant `now`, and the last wait's `outcome`
/// (`Ok(())` when a request was received, `Err(_)` for a wait timeout or a
/// disconnected queue), returns `Some((next_deadline, wait))` with the deadline
/// reset to `now + idle_timeout` and `wait` its remaining
/// `saturating_duration_since(now)`, or `None` when the loop must stop.
pub fn next_idle_deadline(
    _deadline: Instant,
    idle_timeout: Duration,
    now: Instant,
    outcome: Result<(), mpsc::RecvTimeoutError>,
) -> Option<(Instant, Duration)> {
    match outcome {
        Ok(()) => {
            let next_deadline = now + idle_timeout;
            Some((next_deadline, next_deadline.saturating_duration_since(now)))
        }
        Err(_) => None,
    }
}

// A test-only one-shot injection fired in `SessionServer::run` after the
// Closing `session.lock` attempt and before the Closing incoming-drain loop.
// Tests use it to queue a request after the session entered Closing and hold
// the drain until the request is queued. Compiled unconditionally (never
// installed outside tests, so the hook is a no-op) so the `tests/main_e2e.rs`
// integration crate can reach `install_closing_drain_hook`.
type ClosingDrainHook = Box<dyn FnOnce() -> anyhow::Result<()>>;

thread_local! {
    static CLOSING_DRAIN_HOOK: std::cell::RefCell<Option<ClosingDrainHook>> =
        const { std::cell::RefCell::new(None) };
}

pub fn install_closing_drain_hook(hook: impl FnOnce() -> anyhow::Result<()> + 'static) {
    CLOSING_DRAIN_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

fn fire_closing_drain_hook() -> anyhow::Result<()> {
    let hook = CLOSING_DRAIN_HOOK.with(|cell| cell.borrow_mut().take());
    match hook {
        Some(hook) => hook(),
        None => Ok(()),
    }
}

/// The worktree's live session server: the one held lbug database handle every
/// request executes on, and the single request queue every client connection
/// shares.
///
/// Every accepted client connection clones the queue's sender and pushes its
/// request with the channel its response lines go back on; the server's one
/// consumer takes requests from the matching receiver in receive order and runs
/// each through [`dispatch`](Self::dispatch) on the held handle, so concurrent
/// clients never touch lbug at the same time.
///
/// The queue also carries the exclusive `rebuild-scan` operation: `dispatch`
/// runs it inline, so every request queued behind it waits for its reply and
/// the scan opens no database handle outside the session.
///
/// The server holds no `session.lock` while it is Active: its startup lock is
/// released before [`run`](Self::run) starts serving, so concurrent callers and
/// rebuilds can take it. `apg_root` is kept so `run` can re-acquire
/// `<apg_root>/.trans/session.lock` when the session enters Closing.
pub struct SessionServer<I: SessionIo = ArtifactDb> {
    /// The one held lbug database handle every queued request executes on, or
    /// `None` while no handle is open. `I` is the [`SessionIo`] seam: production
    /// runs with [`ArtifactDb`], and a test can inject an in-memory fake.
    pub handle: Option<I>,
    /// The single shared request queue: every client connection pushes its
    /// request and reply channel here.
    pub requests: mpsc::Sender<QueuedRequest>,
    /// The server loop's end of the single request queue.
    pub incoming: mpsc::Receiver<QueuedRequest>,
    /// The apg layout root whose `<apg_root>/.trans/session.lock` `run`
    /// re-acquires on close.
    pub apg_root: PathBuf,
    /// Applied writes whose durable step (node-file serialisation and one git
    /// commit) has not landed yet, in apply order; `run` drains them through
    /// [`durable::drain_pending`] before entering `Closed`.
    pub pending: Vec<PendingWrite>,
}

impl<I: SessionIo> SessionServer<I> {
    /// Performs the scan's database work on the worktree database and swaps the
    /// session's held seam handle at publish: checkpoints the held handle (so
    /// the file carries every committed row once the handle closes), closes
    /// (drops) it, runs `work` with no handle held — the full load can discard
    /// and rebuild `db.lbug`, and the splice can clone, apply and publish its
    /// seeded copy — then opens a fresh handle at `apg_root` as the published
    /// handle. A failing `work` propagates its error and leaves no handle held.
    pub fn swap_handle<T>(
        &mut self,
        apg_root: &Path,
        work: impl FnOnce(&Path) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if let Some(handle) = self.handle.as_ref() {
            handle.checkpoint()?;
        }
        drop(self.handle.take());
        let out = work(apg_root)?;
        self.handle = Some(I::open_handle(apg_root)?);
        Ok(out)
    }

    /// Executes one queued request on the held [`SessionIo`] handle and returns
    /// the response lines to write back to its caller.
    ///
    /// The `query` operation reads its Cypher string from `args.cypher` and
    /// streams one `rows` response line per result row (an object of column
    /// name to string value), followed by a terminal `ok` response line
    /// carrying the result's column names in RETURN order (even when the query
    /// returned zero rows). A query that fails answers a single `error`
    /// response line.
    ///
    /// The `write` operation validates and applies one change over the session's
    /// applied durable node set — the on-disk node files overlaid with the
    /// pending queue, so it sees every earlier applied-but-not-durable write —
    /// to the held lbug handle at once (the write is immediately queryable and a
    /// delete's row is removed at once) and queues its durable step in apply
    /// order. Its `args`
    /// is an object carrying `writes` — a list of serialised
    /// [`NodeFile`](crate::layers::node_file::NodeFile)s — and `deletes` — a
    /// list of node-file path strings as derived by
    /// [`node_file_path`](crate::layers::node_file::node_file_path); an absent
    /// list is empty. A malformed `args` value answers one `error` response
    /// line; a change refused by the write path answers one `error` response
    /// line carrying the refusal message and leaves nothing applied and nothing
    /// queued; a successful write answers one `ok` response line.
    ///
    /// The `nodes` read operation replies one `ok` response line whose `result`
    /// is the session's applied node set — the on-disk node files read through
    /// the held handle overlaid with the pending queue through
    /// [`durable::applied_base`], serialised as a JSON array of
    /// [`NodeFile`](crate::layers::node_file::NodeFile)s. It is the client's
    /// read-modify-write base. It needs the open handle (like `query` and
    /// `write`); a missing handle, read or serialise error answers one `error`
    /// response line.
    ///
    /// The durable barrier: when `request.durable` is true — on `query`,
    /// `nodes` or `write` alike — [`durable::drain_pending_with`] commits every
    /// earlier pending write through the handle's
    /// [`SessionIo::commit_pending`] (and, for a durable write, that write
    /// itself, in apply order) before the reply is built. A durable write
    /// returns only after its own durable step completes; a durable read drains
    /// the pending queue first, performs no write step of its own, then
    /// answers. A non-durable write applies and queues its durable step and
    /// returns before that step runs; a non-durable read does no barrier. A
    /// drain error answers one `error` response line carrying the message and
    /// leaves the failing and later writes queued for a later drain. Every
    /// write-path refusal and durable-step error reaches the caller in the
    /// `error` response's message (the client reports it on stderr).
    ///
    /// The `transient` operation writes one transient JSONL mirror file and
    /// projects its delta on the held handle: its `args` is an object carrying
    /// `path` (the file path), `project` (the project id) and `records` (the
    /// serialised [`Record`] list). The membership guard (project membership,
    /// or any project context for the universal `_invariants.jsonl` ledger)
    /// through [`SessionIo::membership_guard`] runs first, then the pending
    /// durable queue is drained through [`durable::drain_pending_with`] over
    /// [`SessionIo::commit_pending`] whatever `request.durable` says, so the
    /// refuse-on-stale gate never reads stale for an earlier applied write's
    /// own pending durable step (a drain error answers one `error` line
    /// carrying `durable step failed: …`), and the refuse-on-stale gate
    /// runs next — one captured `GitState` through [`SessionIo::git_state`]
    /// passed into [`SessionIo::freshness_snapshot`] beside the held handle's
    /// probes — then the delta is computed from the assembled transient records
    /// before and after this write ([`SessionIo::assembled_records`] +
    /// [`transient_delta`](crate::artifacts::project::transient_delta)), the
    /// file is written atomically (or removed for an empty record set) through
    /// [`SessionIo::write_jsonl_atomic`], the delta is applied in one
    /// transaction through [`SessionIo::apply_projection`], and every
    /// `PlanPhase`'s derived completion is reprojected through
    /// [`SessionIo::reproject_plan_completion`]. It answers one `ok` response
    /// line (result null) or one `error` line carrying the refusal.
    ///
    /// The `reproject` operation carries `records` (the serialised [`Record`]
    /// list) and republishes every `PlanPhase`'s derived completion on the
    /// held handle through [`SessionIo::reproject_plan_completion`]. When
    /// `request.durable` is true it drains the pending queue first, so a
    /// durable reproject returns only after every earlier pending write's
    /// durable step completes.
    ///
    /// The `pending-removal` operation carries `fqn` (a string) and records
    /// the `PendingRemoval` row on the held handle through
    /// [`SessionIo::record_pending_removal_on`].
    ///
    /// The `transient`, `reproject` and `pending-removal` operations each hold
    /// the exclusive `apg/.trans/specs.lock` flock
    /// ([`SessionIo::acquire_spec_lock`]) across their whole critical section
    /// and release it on the reply.
    ///
    /// The `close` operation requires no arguments and changes no state: it
    /// answers one `ok` response line (result null), acknowledging a close
    /// request idempotently.
    ///
    /// The `rebuild-scan` operation is the non-force rebuilding scan's
    /// exclusive database-work request on the session's single connection
    /// queue: it runs inline in this dispatch, so every read or write queued
    /// behind it waits for its reply and the scan opens no database handle
    /// elsewhere. Its `args` is an object carrying `mode`: `"full"` with a
    /// string `load_dir` — the client-prepared parquet load directory the
    /// rebuilt graph is loaded from — or `"splice"` with an object `delta`
    /// decoded as [`protocol::SpliceDeltaWire`] (`nodes`, `contains`, `calls`,
    /// `uses`, `unresolved_calls`, `unresolved_uses`, `uses_properties`,
    /// `targets`, `removed_fqns`, `git_sha`, `git_clean`, `content_key`,
    /// `scanned_at`, `newly_real`, `expected_content_key` and
    /// `assembled_authored`). A malformed `args`, an unknown `mode`, a mode's
    /// missing argument or a `delta` whose node values are not serialized
    /// `graph::Node` objects answers one `error` response line. A well-formed
    /// request first drains the pending applied writes through
    /// [`durable::drain_pending_with`] (the scan rebuilds from the durable node
    /// files on disk); a drain error answers one `error` line carrying the
    /// message.
    ///
    /// The `splice` arm gates the seed over the held handle's [`SessionIo`]
    /// probes only — the recorded `Scan` row's content key through
    /// [`crate::splice::seed_key_matches`], the schema-shape probe, and the
    /// held authored digest against `assembled_authored` — and on eligibility
    /// checkpoints and drops the held handle ([`swap_handle`](Self::swap_handle)),
    /// clones `<apg_root>/.trans/db.lbug` to a same-directory temp sibling,
    /// opens the copy with `Database::new`, applies the delta, re-resolves its
    /// `newly_real` unresolved edges, publishes the copy over `db.lbug`, and
    /// reopens the held handle over the published database.
    ///
    /// The `full` arm discards the derived index at
    /// `<apg_root>/.trans/db.lbug` (plus its `.wal`/`.shm` sidecars) and
    /// rebuilds a fresh database at that path from the client-prepared parquet
    /// `load_dir`: `Database::new` with
    /// [`crate::artifacts::db::system_config`]`(false)`, `Connection::new`,
    /// [`crate::load::create_schema`] and [`crate::load::copy_from`], then
    /// drops the connection and database before [`swap_handle`](Self::swap_handle)
    /// reopens the held handle over the loaded file (the swap drops the old
    /// handle first — it works with `handle` `None` too). It uses only `lbug`,
    /// `crate::load`, `crate::session::discard_derived_index` and
    /// [`crate::artifacts::db::system_config`] — no `session::request`, no
    /// pipeline call and no `ArtifactDb::open` of its own.
    ///
    /// Reply contract: success answers exactly one `ok` response line
    /// (`status: "ok"`, empty `rows` and `columns`) after the swap reopened the
    /// held handle over the rebuilt database — `result` is `null` for `full`
    /// and the serialized [`crate::splice::SpliceReport`] for `splice` (the
    /// client logs its per-run counts and the database total); a seed refusal
    /// or a clone/apply/publish/swap failure discards the seeded copy and
    /// answers exactly one `error` line carrying the reason, while a `full`
    /// discard/open/schema/load/swap failure answers one `error` line carrying
    /// the message and leaves no handle held. Neither mode sends `rows` lines;
    /// a failed `full` fails the scan, while a splice error is the client's
    /// signal to fall back to a `full` request.
    ///
    /// Every operation other than `query`, `write`, `nodes`, `transient`,
    /// `reproject`, `pending-removal`, `close` and `rebuild-scan` is unsupported
    /// here and answers one `error` response line naming it.
    pub fn dispatch(&mut self, request: &protocol::Request) -> Vec<protocol::Response> {
        let failure = |message: String| {
            vec![protocol::Response {
                status: "error".to_string(),
                result: None,
                error: Some(message),
                rows: Vec::new(),
                columns: Vec::new(),
            }]
        };
        match request.operation.as_str() {
            "query" => {
                let Some(cypher) = request.args.get("cypher").and_then(|v| v.as_str()) else {
                    return failure(
                        "query request requires a string `cypher` argument".to_string(),
                    );
                };
                let Some(handle) = self.handle.as_ref() else {
                    return failure("session database handle is not open".to_string());
                };
                if request.durable
                    && let Err(err) = durable::drain_pending_with(&mut self.pending, |pending| {
                        handle.commit_pending(pending)
                    })
                {
                    return failure(format!("durable step failed: {err:#}"));
                }
                let (columns, rows) = match handle.query_rows(cypher) {
                    Ok(result) => result,
                    Err(err) => return failure(format!("query failed: {err}")),
                };
                let mut responses: Vec<protocol::Response> = rows
                    .into_iter()
                    .map(|object| protocol::Response {
                        status: "rows".to_string(),
                        result: None,
                        error: None,
                        rows: vec![serde_json::Value::Object(object)],
                        columns: Vec::new(),
                    })
                    .collect();
                responses.push(protocol::Response {
                    status: "ok".to_string(),
                    result: None,
                    error: None,
                    rows: Vec::new(),
                    columns,
                });
                responses
            }
            "write" => {
                let Some(args) = request.args.as_object() else {
                    return failure(
                        "write request requires an object `args` with `writes` and `deletes` lists"
                            .to_string(),
                    );
                };
                let writes: Vec<crate::layers::node_file::NodeFile> = match args.get("writes") {
                    None => Vec::new(),
                    Some(value) => match serde_json::from_value(value.clone()) {
                        Ok(writes) => writes,
                        Err(err) => {
                            return failure(format!("write request `writes` is malformed: {err}"));
                        }
                    },
                };
                let deletes: Vec<PathBuf> = match args.get("deletes") {
                    None => Vec::new(),
                    Some(value) => match serde_json::from_value::<Vec<PathBuf>>(value.clone()) {
                        Ok(deletes) => deletes,
                        Err(err) => {
                            return failure(format!("write request `deletes` is malformed: {err}"));
                        }
                    },
                };
                let Some(handle) = self.handle.as_ref() else {
                    return failure("session database handle is not open".to_string());
                };
                // Normalise the layout root and each client delete path through
                // the seam so a caller whose root is a symlinked or alias
                // spelling of the session's still matches.
                let apg_root = handle.canonical_path(&self.apg_root);
                let deletes: Vec<PathBuf> = deletes
                    .into_iter()
                    .map(|path| handle.canonical_path(&path))
                    .collect();
                let disk_base = match handle.read_existing_nodes(&apg_root) {
                    Ok(nodes) => nodes,
                    Err(err) => return failure(format!("write failed: {err:#}")),
                };
                let (scanned, planned) = match handle.code_universes() {
                    Ok(universes) => universes,
                    Err(err) => return failure(format!("write failed: {err:#}")),
                };
                let pending = match durable::apply_write_over(
                    &apg_root,
                    &disk_base,
                    &writes,
                    &deletes,
                    &self.pending,
                    &scanned,
                    &planned,
                    |records| handle.append_transient_records(&apg_root, records),
                    &|deletes, records| handle.apply_projection(deletes, records),
                    |path| handle.canonical_path(path),
                ) {
                    Ok(pending) => pending,
                    Err(err) => return failure(format!("write failed: {err:#}")),
                };
                self.pending.push(pending);
                if request.durable
                    && let Err(err) = durable::drain_pending_with(&mut self.pending, |pending| {
                        handle.commit_pending(pending)
                    })
                {
                    return failure(format!("durable step failed: {err:#}"));
                }
                vec![protocol::Response {
                    status: "ok".to_string(),
                    result: None,
                    error: None,
                    rows: Vec::new(),
                    columns: Vec::new(),
                }]
            }
            "nodes" => {
                let Some(handle) = self.handle.as_ref() else {
                    return failure("session database handle is not open".to_string());
                };
                if request.durable
                    && let Err(err) = durable::drain_pending_with(&mut self.pending, |pending| {
                        handle.commit_pending(pending)
                    })
                {
                    return failure(format!("durable step failed: {err:#}"));
                }
                let apg_root = handle.canonical_path(&self.apg_root);
                let disk_base = match handle.read_existing_nodes(&apg_root) {
                    Ok(nodes) => nodes,
                    Err(err) => return failure(format!("nodes read failed: {err:#}")),
                };
                let applied = durable::applied_base(&apg_root, &disk_base, &self.pending, |path| {
                    handle.canonical_path(path)
                });
                let result = match serde_json::to_value(applied) {
                    Ok(result) => result,
                    Err(err) => return failure(format!("nodes encoding failed: {err}")),
                };
                vec![protocol::Response {
                    status: "ok".to_string(),
                    result: Some(result),
                    error: None,
                    rows: Vec::new(),
                    columns: Vec::new(),
                }]
            }
            "transient" => {
                let Some(args) = request.args.as_object() else {
                    return failure(
                        "transient request requires an object `args` with `path`, `project` and `records`"
                            .to_string(),
                    );
                };
                let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
                    return failure(
                        "transient request requires a string `path` argument".to_string(),
                    );
                };
                let Some(project) = args.get("project").and_then(|v| v.as_str()) else {
                    return failure(
                        "transient request requires a string `project` argument".to_string(),
                    );
                };
                let Some(value) = args.get("records") else {
                    return failure("transient request requires a `records` list".to_string());
                };
                let records: Vec<Record> = match serde_json::from_value(value.clone()) {
                    Ok(records) => records,
                    Err(err) => {
                        return failure(format!("transient request `records` is malformed: {err}"));
                    }
                };
                let Some(handle) = self.handle.as_ref() else {
                    return failure("session database handle is not open".to_string());
                };
                let _lock = match handle.acquire_spec_lock(&self.apg_root) {
                    Ok(guard) => guard,
                    Err(err) => return failure(format!("transient write failed: {err:#}")),
                };
                // Normalise the layout root and the client path through the seam
                // so a caller whose root is a symlinked or alias spelling of the
                // session's still matches the transient tree.
                let apg_root = handle.canonical_path(&self.apg_root);
                let path = handle.canonical_path(Path::new(path));
                let guard_refusal =
                    match crate::artifacts::project::transient_funnel_guard(&path, project) {
                        crate::artifacts::project::TransientFunnelGuard::ProjectContext => {
                            handle.membership_guard(&apg_root, None)
                        }
                        crate::artifacts::project::TransientFunnelGuard::ProjectMembership(
                            name,
                        ) => handle.membership_guard(&apg_root, Some(&name)),
                    }
                    .err()
                    .map(|err| format!("{err:#}"));
                // Guard refusal precedes the durable drain, the database probe
                // and the snapshot, so only the guard can refuse here.
                if let crate::artifacts::project::TransientFunnelGate::Refuse(message) =
                    crate::artifacts::project::transient_funnel_gate(
                        &apg_root,
                        guard_refusal,
                        true,
                        None,
                    )
                {
                    return failure(message);
                }
                // A preceding applied write's pending durable step moves the
                // tree the freshness gate compares against, so commit the
                // pending queue before capturing the snapshot.
                if let Err(err) = durable::drain_pending_with(&mut self.pending, |pending| {
                    handle.commit_pending(pending)
                }) {
                    return failure(format!("durable step failed: {err:#}"));
                }
                let has_db = handle.db_present(&apg_root);
                let snapshot_refusal = if has_db {
                    // One-capture handoff: the single `GitState` read is taken
                    // through the seam and passed into the freshness snapshot,
                    // which never re-reads the tree; its snapshot carries this
                    // same value. The database facts come from the held handle's
                    // probes, so no nested session request runs.
                    let current = handle.git_state(&apg_root);
                    let snapshot = handle.freshness_snapshot(&apg_root, current);
                    crate::git::refusal_message_from_snapshot(snapshot)
                } else {
                    None
                };
                // A transient write without a database skips the freshness gate
                // and still writes its JSONL (pinned by the invariants-ledger
                // FakeIo test), so the gate only applies with a present db.
                if has_db
                    && let crate::artifacts::project::TransientFunnelGate::Refuse(message) =
                        crate::artifacts::project::transient_funnel_gate(
                            &apg_root,
                            None,
                            has_db,
                            snapshot_refusal,
                        )
                {
                    return failure(message);
                }
                let delta = if has_db && path.starts_with(apg_root.join(crate::specs::TRANS)) {
                    let before = match handle.assembled_records(&apg_root, project, None) {
                        Ok(records) => records,
                        Err(err) => return failure(format!("transient write failed: {err:#}")),
                    };
                    let after = match handle.assembled_records(
                        &apg_root,
                        project,
                        Some((path.as_path(), &records)),
                    ) {
                        Ok(records) => records,
                        Err(err) => return failure(format!("transient write failed: {err:#}")),
                    };
                    Some((
                        crate::artifacts::project::transient_delta(&before, &after),
                        after,
                    ))
                } else if has_db {
                    Some((BTreeSet::new(), records.clone()))
                } else {
                    None
                };
                // The seam has no path-existence probe; an empty record set is
                // treated as the remove-existing case, and the write path's
                // empty-set write removes an existing file and is a no-op on an
                // absent path (creating no parent directory).
                match crate::artifacts::project::transient_write_action(&records, true) {
                    crate::artifacts::project::TransientWriteAction::NoOp => {}
                    crate::artifacts::project::TransientWriteAction::Remove
                    | crate::artifacts::project::TransientWriteAction::AtomicWrite => {
                        if let Err(err) = handle.write_jsonl_atomic(&path, &records) {
                            return failure(format!("transient write failed: {err:#}"));
                        }
                    }
                }
                if let Some((deletes, after)) = delta {
                    if let Err(err) = handle.apply_projection(&deletes, &after) {
                        return failure(format!("transient write failed: {err:#}"));
                    }
                    if after.iter().any(|r| matches!(r, Record::PlanPhase { .. }))
                        && let Err(err) = handle.reproject_plan_completion(&apg_root, &after)
                    {
                        return failure(format!("transient write failed: {err:#}"));
                    }
                }
                vec![protocol::Response {
                    status: "ok".to_string(),
                    result: None,
                    error: None,
                    rows: Vec::new(),
                    columns: Vec::new(),
                }]
            }
            "reproject" => {
                let Some(args) = request.args.as_object() else {
                    return failure(
                        "reproject request requires an object `args` with `records`".to_string(),
                    );
                };
                let Some(value) = args.get("records") else {
                    return failure("reproject request requires a `records` list".to_string());
                };
                let records: Vec<Record> = match serde_json::from_value(value.clone()) {
                    Ok(records) => records,
                    Err(err) => {
                        return failure(format!("reproject request `records` is malformed: {err}"));
                    }
                };
                let Some(handle) = self.handle.as_ref() else {
                    return failure("session database handle is not open".to_string());
                };
                let _lock = match handle.acquire_spec_lock(&self.apg_root) {
                    Ok(guard) => guard,
                    Err(err) => return failure(format!("reproject failed: {err:#}")),
                };
                if request.durable
                    && let Err(err) = durable::drain_pending_with(&mut self.pending, |pending| {
                        handle.commit_pending(pending)
                    })
                {
                    return failure(format!("durable step failed: {err:#}"));
                }
                if let Err(err) = handle.reproject_plan_completion(&self.apg_root, &records) {
                    return failure(format!("reproject failed: {err:#}"));
                }
                vec![protocol::Response {
                    status: "ok".to_string(),
                    result: None,
                    error: None,
                    rows: Vec::new(),
                    columns: Vec::new(),
                }]
            }
            "pending-removal" => {
                let Some(fqn) = request.args.get("fqn").and_then(|v| v.as_str()) else {
                    return failure(
                        "pending-removal request requires a string `fqn` argument".to_string(),
                    );
                };
                let Some(handle) = self.handle.as_ref() else {
                    return failure("session database handle is not open".to_string());
                };
                let _lock = match handle.acquire_spec_lock(&self.apg_root) {
                    Ok(guard) => guard,
                    Err(err) => return failure(format!("pending-removal failed: {err:#}")),
                };
                if let Err(err) = handle.record_pending_removal_on(fqn) {
                    return failure(format!("pending-removal failed: {err:#}"));
                }
                vec![protocol::Response {
                    status: "ok".to_string(),
                    result: None,
                    error: None,
                    rows: Vec::new(),
                    columns: Vec::new(),
                }]
            }
            "close" => vec![protocol::Response {
                status: "ok".to_string(),
                result: None,
                error: None,
                rows: Vec::new(),
                columns: Vec::new(),
            }],
            "rebuild-scan" => {
                let Some(args) = request.args.as_object() else {
                    return failure(
                        "rebuild-scan request requires an object `args` carrying `mode`"
                            .to_string(),
                    );
                };
                let Some(mode) = args.get("mode").and_then(|v| v.as_str()) else {
                    return failure(
                        "rebuild-scan request requires a string `mode` argument (`full` or `splice`)"
                            .to_string(),
                    );
                };
                let (full_load_dir, splice_delta) = match mode {
                    "full" => {
                        let Some(load_dir) = args.get("load_dir").and_then(|v| v.as_str()) else {
                            return failure(
                                "rebuild-scan `full` request requires a string `load_dir` argument"
                                    .to_string(),
                            );
                        };
                        (Some(load_dir.to_string()), None)
                    }
                    "splice" => {
                        let Some(value) = args.get("delta").filter(|v| v.is_object()) else {
                            return failure(
                                "rebuild-scan `splice` request requires an object `delta` argument"
                                    .to_string(),
                            );
                        };
                        let delta: protocol::SpliceDeltaWire =
                            match serde_json::from_value(value.clone()) {
                                Ok(delta) => delta,
                                Err(err) => {
                                    return failure(format!(
                                        "rebuild-scan `splice` request `delta` is malformed: {err}"
                                    ));
                                }
                            };
                        if let Some(fqn) = delta
                            .nodes
                            .iter()
                            .find(|(_, value)| !splice_delta_node_valid(value))
                            .map(|(fqn, _)| fqn)
                        {
                            return failure(format!(
                                "rebuild-scan `splice` request `delta` node `{fqn}` is malformed"
                            ));
                        }
                        (None, Some(delta))
                    }
                    other => {
                        return failure(format!(
                            "rebuild-scan request `mode` `{other}` is unsupported (expected `full` or `splice`)"
                        ));
                    }
                };
                // The scan's graph is assembled from the node files on disk, so
                // the session admits the rebuild only once its pending applied
                // writes are durable.
                if let Some(handle) = self.handle.as_ref() {
                    if let Err(err) = durable::drain_pending_with(&mut self.pending, |pending| {
                        handle.commit_pending(pending)
                    }) {
                        return failure(format!("durable step failed: {err:#}"));
                    }
                } else if !self.pending.is_empty() {
                    return failure(
                        "cannot drain pending durable writes before a rebuilding scan: session database handle is not open"
                            .to_string(),
                    );
                }
                if let Some(load_dir) = full_load_dir {
                    let apg_root = self.apg_root.clone();
                    if let Err(err) =
                        self.swap_handle(&apg_root, |root| full_load_and_replace(root, &load_dir))
                    {
                        return failure(format!("rebuild-scan `full` failed: {err:#}"));
                    }
                    return vec![protocol::Response {
                        status: "ok".to_string(),
                        result: None,
                        error: None,
                        rows: Vec::new(),
                        columns: Vec::new(),
                    }];
                }
                let Some(delta) = splice_delta else {
                    return failure("rebuild-scan request carries no scan payload".to_string());
                };
                let Some(handle) = self.handle.as_ref() else {
                    return failure(
                        "rebuild-scan `splice`: session database handle is not open".to_string(),
                    );
                };
                if let Some(reason) = splice_seed_refusal(handle, &delta) {
                    return failure(format!("rebuild-scan `splice`: {reason}"));
                }
                let graph = delta.into_graph();
                let apg_root = self.apg_root.clone();
                let report = match self.swap_handle(&apg_root, |root| {
                    splice_seed_and_publish(root, &delta, &graph)
                }) {
                    Ok(report) => report,
                    Err(err) => return failure(format!("rebuild-scan `splice` failed: {err:#}")),
                };
                vec![protocol::Response {
                    status: "ok".to_string(),
                    result: serde_json::to_value(report).ok(),
                    error: None,
                    rows: Vec::new(),
                    columns: Vec::new(),
                }]
            }
            other => failure(format!("unsupported session operation `{other}`")),
        }
    }

    /// Serves the session over the bound `listener` until `idle_timeout` expires
    /// with no request, then closes.
    ///
    /// The lifecycle runs `Starting -> Active -> Closing -> Closed` through
    /// [`LifecycleState::transition`]. Every accepted client connection reads
    /// JSONL requests, pushes each onto the shared request queue with a reply
    /// channel, and writes the response lines back. Each dispatched request
    /// resets `idle_timeout`; its expiry enters `Closing`, which stops accepting
    /// new client connections, re-acquires `<apg_root>/.trans/session.lock`
    /// non-blockingly (skipping it when a rebuild already holds it) and holds it
    /// through the drain until after `Closed`, drains the already-queued
    /// requests, drains pending durable writes, and enters `Closed` before
    /// returning.
    ///
    /// A queued `close` request is intercepted in the Active loop before
    /// dispatch: the accept thread is stopped at once and the loop breaks into
    /// that same `Closing` sequence without dispatching the request. Its
    /// responder is retained and answered exactly one `ok` response line
    /// (result null, no rows/columns) only after the durable drain has
    /// committed every pending write, the session has reached `Closed`, and
    /// both its held lbug handle (`handle.take()`) and its `session.lock`
    /// (when one was acquired) were released. A `close` that reaches the Closing
    /// incoming-drain loop is answered by the `close` dispatch arm with one
    /// `ok` line and no second transition.
    ///
    /// The Active session holds no `session.lock`: a rebuild guard takes
    /// `session.lock` first and sends `close` while holding it, so the Closing
    /// non-blocking `session.lock` re-acquire is skipped and no deadlock
    /// arises, preserving the `session.lock` then `specs.lock` order.
    ///
    /// A queued `transient`, `reproject` or `pending-removal` request is
    /// dispatched only while holding `specs.lock`: while Active, `run` attempts
    /// [`SessionIo::try_acquire_spec_lock`] non-blockingly before
    /// dispatching one, parks a contended request in a FIFO parked list so the
    /// queue keeps serving the other queued requests, and retries the parked
    /// list on a short poll until the lock is acquired.
    ///
    /// The Closing contract for these spec-lock-bound requests is an
    /// unconditional drop: requests still parked when the Active loop exits are
    /// dropped rather than answered, and a request that reaches the Closing
    /// incoming-drain loop while `specs.lock` is contended is dropped too (its
    /// responder is dropped, ending the caller's connection) — whether or not
    /// the Closing `session.lock` attempt (`closing_lock`) was acquired. The
    /// closing session never parks or polls `specs.lock` (waiting there would
    /// take it in the reverse `session.lock` then `specs.lock` order); the
    /// caller's bounded stream-end retry and lock-order fence recover on the
    /// next attempt.
    pub fn run(
        &mut self,
        listener: std::os::unix::net::UnixListener,
        idle_timeout: std::time::Duration,
    ) -> anyhow::Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;

        let mut state = LifecycleState::Starting;
        state = state.transition(LifecycleState::Active)?;

        let wake_addr = listener.local_addr()?;
        let closing = Arc::new(AtomicBool::new(false));
        let serve_stream = |stream: UnixStream, requests: mpsc::Sender<QueuedRequest>| {
            let Ok(mut reader) = stream.try_clone().map(BufReader::new) else {
                return;
            };
            let mut writer = stream;
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let reply = match protocol::decode_request(&line) {
                    Ok(request) => {
                        let (responder, responses) = mpsc::channel();
                        if requests.send((request, responder)).is_err() {
                            return;
                        }
                        // A dropped responder (a request dropped without a
                        // reply, e.g. while Closing) ends this connection so
                        // the caller sees a stream end and retries.
                        match responses.recv() {
                            Ok(replies) => replies,
                            Err(_) => return,
                        }
                    }
                    Err(err) => vec![protocol::Response {
                        status: "error".to_string(),
                        result: None,
                        error: Some(format!("malformed session request: {err}")),
                        rows: Vec::new(),
                        columns: Vec::new(),
                    }],
                };
                for response in reply {
                    let Ok(encoded) = protocol::encode_response(&response) else {
                        return;
                    };
                    if writer.write_all(encoded.as_bytes()).is_err() {
                        return;
                    }
                }
            }
        };

        let accept_closing = Arc::clone(&closing);
        let requests = self.requests.clone();
        let accept_handle = thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                if accept_closing.load(Ordering::SeqCst) {
                    break;
                }
                let requests = requests.clone();
                thread::spawn(move || serve_stream(stream, requests));
            }
        });

        let mut deadline = Instant::now() + idle_timeout;
        let mut parked: VecDeque<QueuedRequest> = VecDeque::new();
        let mut close_responder: Option<mpsc::Sender<Vec<protocol::Response>>> = None;
        let takes_spec_lock = |request: &protocol::Request| {
            matches!(
                request.operation.as_str(),
                "transient" | "reproject" | "pending-removal"
            )
        };
        let try_acquire_spec_lock = |io: Option<&I>, apg_root: &Path| match io {
            Some(io) => io.try_acquire_spec_lock(apg_root),
            None => anyhow::bail!("session database handle is not open"),
        };
        loop {
            // While a request waits for `specs.lock`, poll on a short interval
            // instead of the idle deadline, and treat a poll timeout as a retry
            // tick rather than an idle close.
            let wait = if parked.is_empty() {
                deadline.saturating_duration_since(Instant::now())
            } else {
                Duration::from_millis(10)
            };
            let outcome = self.incoming.recv_timeout(wait);
            let poll_tick =
                matches!(&outcome, Err(mpsc::RecvTimeoutError::Timeout)) && !parked.is_empty();
            if !poll_tick {
                let decision = outcome.as_ref().map(|_| ()).map_err(|err| *err);
                let Some((next_deadline, _wait)) =
                    next_idle_deadline(deadline, idle_timeout, Instant::now(), decision)
                else {
                    break;
                };
                deadline = next_deadline;
            }
            if let Ok((request, responder)) = outcome {
                if request.operation == "close" {
                    // A close request leaves the Active loop at once so the
                    // accept thread stops accepting and the Closing sequence
                    // drains; its responder is answered after `Closed`.
                    closing.store(true, Ordering::SeqCst);
                    close_responder = Some(responder);
                    break;
                }
                if !takes_spec_lock(&request) {
                    let responses = self.dispatch(&request);
                    let _ = responder.send(responses);
                } else if !parked.is_empty() {
                    // Keep eligible requests in FIFO order behind the parked ones.
                    parked.push_back((request, responder));
                } else {
                    match try_acquire_spec_lock(self.handle.as_ref(), &self.apg_root) {
                        Ok(Some(guard)) => {
                            let responses = self.dispatch(&request);
                            drop(guard);
                            let _ = responder.send(responses);
                        }
                        Ok(None) => parked.push_back((request, responder)),
                        // Any other acquire failure is reported by dispatch's
                        // own blocking acquire, exactly as before.
                        Err(_) => {
                            let responses = self.dispatch(&request);
                            let _ = responder.send(responses);
                        }
                    }
                }
            }
            while let Some((request, responder)) = parked.pop_front() {
                let guard = match try_acquire_spec_lock(self.handle.as_ref(), &self.apg_root) {
                    Ok(Some(guard)) => Some(guard),
                    Ok(None) => {
                        parked.push_front((request, responder));
                        break;
                    }
                    // Let dispatch's blocking acquire report a non-contention
                    // lock failure to the caller.
                    Err(_) => None,
                };
                let responses = self.dispatch(&request);
                drop(guard);
                let _ = responder.send(responses);
            }
        }

        // Any requests still parked on `specs.lock` are dropped rather than
        // answered: the closing drain must not poll `specs.lock` while it
        // holds `session.lock` (the reverse lock order).
        drop(parked);
        // Stop the accept thread at once, before the state transition and the
        // lock attempt: a caller arriving in that window must not attach to a
        // session already in Closing.
        closing.store(true, Ordering::SeqCst);
        state = state.transition(LifecycleState::Closing)?;
        // Non-blocking: a rebuild holding `session.lock` is mid-rebuild, so skip
        // acquiring rather than deadlock; otherwise hold it until after `Closed`
        // so a new start's blocking startup lock waits for this session to close.
        let lock_dir = self.apg_root.join(".trans");
        std::fs::create_dir_all(&lock_dir)?;
        let lock_file = std::fs::File::create(lock_dir.join("session.lock"))?;
        let closing_lock = unsafe {
            libc::flock(
                std::os::unix::io::AsRawFd::as_raw_fd(&lock_file),
                libc::LOCK_EX | libc::LOCK_NB,
            ) == 0
        }
        .then_some(lock_file);
        let woken = wake_addr
            .as_pathname()
            .and_then(|path| UnixStream::connect(path).ok())
            .is_some();
        if woken {
            let _ = accept_handle.join();
        }
        fire_closing_drain_hook()?;
        while let Ok((request, responder)) = self.incoming.try_recv() {
            if !takes_spec_lock(&request) {
                let responses = self.dispatch(&request);
                let _ = responder.send(responses);
            } else {
                match try_acquire_spec_lock(self.handle.as_ref(), &self.apg_root) {
                    Ok(Some(guard)) => {
                        let responses = self.dispatch(&request);
                        drop(guard);
                        let _ = responder.send(responses);
                    }
                    // Contended while Closing holds `session.lock`: do not
                    // park or poll `specs.lock` (the reverse lock order);
                    // dropping the responder closes the caller's connection.
                    Ok(None) => drop(responder),
                    Err(_) => {
                        let responses = self.dispatch(&request);
                        let _ = responder.send(responses);
                    }
                }
            }
        }
        // Pending applied writes drain durably here before the session closes.
        if let Some(handle) = self.handle.as_ref() {
            durable::drain_pending_with(&mut self.pending, |pending| {
                handle.commit_pending(pending)
            })?;
        } else if !self.pending.is_empty() {
            anyhow::bail!(
                "cannot drain {} pending durable write(s) before closing: session database handle is not open",
                self.pending.len()
            );
        }
        state.transition(LifecycleState::Closed)?;
        drop(self.handle.take());
        if let Some(lock) = &closing_lock {
            unsafe {
                libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(lock), libc::LOCK_UN);
            }
        }
        drop(closing_lock);
        if let Some(responder) = close_responder {
            let _ = responder.send(vec![protocol::Response {
                status: "ok".to_string(),
                result: None,
                error: None,
                rows: Vec::new(),
                columns: Vec::new(),
            }]);
        }
        Ok(())
    }
}

/// Serves the worktree's session, optionally skipping the startup lock when
/// the caller already holds it: when `startup_lock_held` is true the process
/// skips [`StartupLock::acquire`](super::socket::StartupLock::acquire) so a
/// spawned child does not deadlock re-contending the lock the spawner holds;
/// when false it takes the blocking startup lock for the startup work only —
/// waiting for any pre-existing closing session or rebuild holding
/// `session.lock`. Either way the process opens the worktree's lbug
/// connection, resolves the idle timeout (`APG_SESSION_IDLE_TIMEOUT_SECS`,
/// default 300 s), and binds the worktree's session socket via
/// [`socket_path`](super::socket::socket_path). Only a lock this process
/// acquired is released (after the socket is bound) before
/// [`SessionServer::run`] starts serving — and the socket stays bound before
/// `run` so the spawner's discovery finds it. The live Active session does not
/// hold `session.lock` for its lifetime: concurrent callers blocked in
/// `StartupLock::acquire` can take the lock, re-discover the bound socket and
/// attach, and a rebuild can take `session.lock` to drain-close. The server
/// carries the layout root so `run` can re-acquire `session.lock` on close; the
/// socket is unlinked after `run` returns.
///
/// `worktree` is the worktree root (`<worktree>/apg` holds the layout), or the
/// `apg/` layout root itself.
pub fn serve_worktree_with_lock(worktree: &Path, startup_lock_held: bool) -> anyhow::Result<()> {
    let apg_root = if worktree.join(crate::specs::TRANS).is_dir() {
        worktree.to_path_buf()
    } else {
        worktree.join(crate::specs::LAYOUT)
    };
    // Blocking flock: a pre-existing closing session or rebuild holds it, so
    // this start waits for it rather than racing its connection. Held across
    // startup only, then released before `run` serves. When the spawner
    // already holds `session.lock` (`startup_lock_held`), skip acquiring it so
    // the child does not deadlock re-contending the lock the spawner holds.
    let lock: Option<super::socket::StartupLock> = if startup_lock_held {
        None
    } else {
        Some(super::socket::StartupLock::acquire(&apg_root)?)
    };
    let identity = crate::git::repo_identity(&apg_root)?;
    let project_id = super::project_id(&identity)?;
    let handle = ArtifactDb::open_handle(&apg_root)?;
    let idle_timeout = match std::env::var("APG_SESSION_IDLE_TIMEOUT_SECS") {
        Ok(value) if !value.trim().is_empty() => {
            let secs: u64 = value
                .trim()
                .parse()
                .ok()
                .filter(|secs| *secs > 0)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid APG_SESSION_IDLE_TIMEOUT_SECS `{value}`: expected a positive whole number of seconds"
                    )
                })?;
            std::time::Duration::from_secs(secs)
        }
        _ => std::time::Duration::from_secs(300),
    };
    let socket_path = super::socket::socket_path(&identity.main_root, &project_id)?;
    let listener = std::os::unix::net::UnixListener::bind(&socket_path)
        .map_err(|err| anyhow::anyhow!("could not bind session socket {socket_path}: {err}"))?;
    drop(lock);
    let (requests, incoming) = mpsc::channel();
    let mut server: SessionServer = SessionServer {
        handle: Some(handle),
        requests,
        incoming,
        apg_root,
        pending: Vec::new(),
    };
    let result = server.run(listener, idle_timeout);
    let _ = std::fs::remove_file(&socket_path);
    result
}

/// Serves the worktree's session, acquiring the startup lock itself.
///
/// Delegates to [`serve_worktree_with_lock`] with `startup_lock_held = false`.
pub fn serve_worktree(worktree: &Path) -> anyhow::Result<()> {
    serve_worktree_with_lock(worktree, false)
}

/// Performs the rebuilding scan's `full`-mode database work on the worktree
/// database at `<apg_root>/.trans/db.lbug`: discards the derived index (with
/// its `.wal`/`.shm` sidecars), opens a fresh database at that path, creates
/// the schema and copies in the client-prepared parquet `load_dir`. Runs inside
/// [`SessionServer::swap_handle`] with the old handle dropped, so the discard
/// removes a file nobody holds open and the connection and database are dropped
/// before the swap's `open_handle` reopens the freshly loaded file. Uses only
/// `lbug`, `crate::load`, [`crate::session::discard_derived_index`] and
/// [`crate::artifacts::db::system_config`] — no `session::request`, no
/// pipeline call and no `ArtifactDb::open` of its own.
fn full_load_and_replace(apg_root: &Path, load_dir: &str) -> anyhow::Result<()> {
    let trans = apg_root.join(crate::specs::TRANS);
    crate::session::discard_derived_index(&trans);
    let db_path = trans.join("db.lbug");
    let db = lbug::Database::new(&db_path, crate::artifacts::db::system_config(false)?)?;
    let conn = lbug::Connection::new(&db)?;
    crate::load::create_schema(&conn)?;
    crate::load::copy_from(&conn, Path::new(load_dir))?;
    drop(conn);
    drop(db);
    Ok(())
}

/// Whether a `SpliceDeltaWire.nodes` JSON value has the serialized
/// `graph::Node` shape `SpliceDeltaWire::into_graph` deserializes (its private
/// `WireNode` twin): `kind` one of the 26 lowercased `NodeKind` spellings, a
/// well-typed optional `location`, and every optional field of its wire type.
/// Guards the untrusted wire so a malformed node answers one `error` line
/// instead of hitting `into_graph`'s `expect` panic.
fn splice_delta_node_valid(value: &serde_json::Value) -> bool {
    const KINDS: [&str; 26] = [
        "module",
        "struct",
        "function",
        "file",
        "unresolvedtarget",
        "language",
        "requirement",
        "note",
        "feedback",
        "planphase",
        "task",
        "stakeholder",
        "user",
        "group",
        "entity",
        "value",
        "service",
        "system",
        "container",
        "component",
        "person",
        "actor",
        "role",
        "constraint",
        "agent",
        "scan",
    ];
    let Some(object) = value.as_object() else {
        return false;
    };
    if !object
        .get("kind")
        .and_then(|kind| kind.as_str())
        .is_some_and(|kind| KINDS.contains(&kind))
    {
        return false;
    }
    if let Some(location) = object.get("location")
        && !location.is_null()
    {
        let Some(location) = location.as_object() else {
            return false;
        };
        if location
            .get("path")
            .and_then(|path| path.as_str())
            .is_none()
        {
            return false;
        }
        for key in ["start", "end", "start_line", "end_line"] {
            if location
                .get(key)
                .and_then(|n| n.as_u64())
                .is_none_or(|n| n > u32::MAX as u64)
            {
                return false;
            }
        }
    }
    for key in [
        "category",
        "title",
        "id",
        "name",
        "root",
        "attribute",
        "feature",
        "body",
        "sub_kind",
        "deliverable",
        "status",
        "disposition",
        "git_sha",
        "content_key",
        "scanned_at",
    ] {
        if let Some(field) = object.get(key)
            && !field.is_null()
            && !field.is_string()
        {
            return false;
        }
    }
    if let Some(code_type) = object.get("code_type")
        && !code_type.is_string()
    {
        return false;
    }
    for key in ["completion", "git_clean"] {
        if let Some(field) = object.get(key)
            && !field.is_null()
            && !field.is_boolean()
        {
            return false;
        }
    }
    if let Some(number) = object.get("number")
        && !number.is_null()
        && number.as_u64().is_none_or(|n| n > u32::MAX as u64)
    {
        return false;
    }
    if let Some(properties) = object.get("properties") {
        let Some(properties) = properties.as_object() else {
            return false;
        };
        if properties.values().any(|value| !value.is_string()) {
            return false;
        }
    }
    true
}

/// Gates the rebuilding scan's splice seed over the held handle's [`SessionIo`]
/// probes only — never `splice::seed_checked` (which routes through
/// `crate::session::request` and would deadlock this session's single
/// connection queue): the recorded `Scan` row's content key through
/// [`crate::splice::seed_key_matches`] against `expected_content_key`, the
/// schema-shape probe, and the held authored digest against
/// `assembled_authored`. Returns the refusal reason when the seed is ineligible.
fn splice_seed_refusal<I: SessionIo>(
    handle: &I,
    delta: &protocol::SpliceDeltaWire,
) -> Option<String> {
    let seed_key = match handle.recorded_scan() {
        Ok(scan) => scan.and_then(|scan| scan.content_key),
        Err(err) => {
            return Some(crate::splice::SeedFallback::Unreadable(err.to_string()).describe());
        }
    };
    if !crate::splice::seed_key_matches(seed_key.as_deref(), delta.expected_content_key.as_deref())
    {
        return Some(
            crate::splice::SeedFallback::StaleSeed {
                seed: seed_key.unwrap_or_else(|| "(none)".to_string()),
                recorded: delta
                    .expected_content_key
                    .clone()
                    .unwrap_or_else(|| "(none)".to_string()),
            }
            .describe(),
        );
    }
    if let Err(fallback) = handle.schema_compatible() {
        return Some(fallback.describe());
    }
    let seed_authored = match handle.authored_digest() {
        Ok(digest) => digest,
        Err(fallback) => return Some(fallback.describe()),
    };
    if seed_authored != delta.assembled_authored {
        return Some(
            crate::splice::SeedFallback::UnrepresentedAuthored {
                assembled: delta.assembled_authored.clone(),
                seed: seed_authored,
            }
            .describe(),
        );
    }
    None
}

/// Performs the session-side splice seed: clones `<apg_root>/.trans/db.lbug`
/// to a same-directory temp sibling, opens the copy with `Database::new`,
/// applies `graph` as the decoded delta, re-resolves its `newly_real`
/// unresolved edges, and publishes the copy atomically over `db.lbug`. Runs
/// under [`SessionServer::swap_handle`] with the held handle checkpointed and
/// dropped, so the clone sees the closed database and the publish renames over
/// a file nobody holds open. Returns the delta's [`SpliceReport`](crate::splice::SpliceReport).
/// Any failure before publish discards the seeded copy.
fn splice_seed_and_publish(
    apg_root: &Path,
    wire: &protocol::SpliceDeltaWire,
    graph: &crate::graph::Graph,
) -> anyhow::Result<crate::splice::SpliceReport> {
    let db_path = apg_root.join(crate::specs::TRANS).join("db.lbug");
    let temp_path = splice_temp_sibling(&db_path);
    let _ = std::fs::remove_file(&temp_path);
    if let Err(err) = crate::splice::seed::clone_or_copy(&db_path, &temp_path) {
        return Err(anyhow::anyhow!(
            "{}",
            crate::splice::SeedFallback::Unreadable(format!(
                "seed copy of {} failed: {err}",
                db_path.display()
            ))
        ));
    }
    let opened = crate::artifacts::db::system_config(false)
        .and_then(|config| Ok(lbug::Database::new(&temp_path, config)?));
    let db = match opened {
        Ok(db) => db,
        Err(err) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(anyhow::anyhow!(
                "{}",
                crate::splice::SeedFallback::SeededCopyUnreadable(err.to_string())
            ));
        }
    };
    let seeded = crate::splice::SeededDb {
        db,
        temp_path,
        target_path: db_path,
    };
    let delta = crate::splice::SpliceDelta {
        graph,
        targets: &wire.targets,
        removed_fqns: &wire.removed_fqns,
        scan: crate::splice::ScanRow {
            git_sha: wire.git_sha.clone(),
            git_clean: wire.git_clean,
            content_key: wire.content_key.clone(),
            scanned_at: wire.scanned_at.clone(),
        },
    };
    let report = match seeded.apply(&delta) {
        Ok(report) => report,
        Err(err) => {
            let _ = seeded.discard();
            return Err(err);
        }
    };
    if let Err(err) = seeded.conn().and_then(|conn| {
        crate::splice::unresolved::resolve_delta_unresolved(&conn, &wire.newly_real)
    }) {
        let _ = seeded.discard();
        return Err(err);
    }
    crate::splice::publish(seeded)?;
    Ok(report)
}

/// A unique same-directory temp sibling of `target` for the session's splice
/// seed copy (named with this process id and the current nanosecond time), so
/// the publish's rename stays a same-filesystem atomic rename.
fn splice_temp_sibling(target: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "db.lbug".to_string());
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!(".{file}.seed-{}-{nanos}.tmp", std::process::id()))
}
