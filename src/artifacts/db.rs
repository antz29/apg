use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use lbug::{Connection, Database, SystemConfig};

#[cfg(test)]
use crate::layers::NodeProperties;
use crate::load;
use crate::schema::Record;
use crate::session;
use crate::specs;
use crate::splice::seed::{cell, query_rows};

/// The four Implementation labels a plan can declare as a **planned** node. A
/// planned placeholder carries `status = 'planned'`; when a branch scan realizes
/// the FQN as real code the row loses that marker (`status IS NULL`), and it
/// must never be detached by a metadata-mutation delete.
pub(crate) const PLANNED_CODE_LABELS: [&str; 4] = ["Module", "File", "Struct", "Function"];

/// Code-graph labels that are never metadata: the four Implementation labels
/// (which can also hold a planned placeholder — see [`PLANNED_CODE_LABELS`]),
/// the scan control node, and unresolved references. A metadata delta must
/// never detach `UnresolvedTarget`/`Scan` by FQN — they are scanned code, not
/// spec/plan state.
pub(crate) const CODE_GRAPH_LABELS: [&str; 7] = [
    "Module",
    "File",
    "Struct",
    "Function",
    "UnresolvedTarget",
    "Scan",
    "Language",
];

/// The process-wide reentrant extended write lock (see `acquire_spec_lock`):
/// one `LOCK_EX` flock per lock-file path, held while any live guard exists and
/// released when the outermost guard drops (closing the fd).
static SPEC_LOCK: OnceLock<Mutex<SpecLockState>> = OnceLock::new();

/// The held flocks, keyed by lock-file path (a process can host several
/// fixtures/projects; a test process holds more than one at a time). Each entry
/// records the open `File` (the flock's open file description) and the nested
/// acquisition depth.
#[derive(Default)]
struct SpecLockState {
    held: HashMap<PathBuf, (File, usize)>,
}

/// A held acquisition of the extended write lock. Dropping the last live guard
/// for a lock file releases its flock (the `File` is removed, closing the fd);
/// nested acquisitions share the one fd, so a command that needs a second
/// acquisition (plan complete loading both plan and spec) never self-deadlocks.
#[must_use = "dropping the guard immediately releases the whole-durable-sequence lock"]
pub struct SpecLockGuard {
    lock_path: PathBuf,
}

impl Drop for SpecLockGuard {
    fn drop(&mut self) {
        let holder = SPEC_LOCK
            .get()
            .expect("a SpecLockGuard exists, so the state is initialized");
        let mut state = holder.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, depth)) = state.held.get_mut(&self.lock_path) {
            *depth -= 1;
            if *depth == 0 {
                // Dropping the File closes the fd, releasing the flock.
                state.held.remove(&self.lock_path);
            }
        }
    }
}

/// Acquires the exclusive cross-process lock that serializes a durable write
/// on the project: the **extended** spec/plan/review write lock.
///
/// The acquire is **blocking**: the exclusive `flock` waits until every other
/// holder has released it, so a concurrent writer queues behind this one
/// instead of failing with `EAGAIN`. That is what makes it the per-write
/// availability gate — `Session::open_for_write` takes it **before** opening
/// the database write-capable, and the `WriteGuard`'s drop releases it after
/// the caller closes the write-capable handle; the direct plan/review authoring
/// paths (and the JSONL funnel they write through) take the same lock for their
/// own sequence.
///
/// That single flock is what serializes the three contended locks a parallel
/// burst hits: the node-file read-modify-write, git's `.git/index.lock` (inside
/// `git::commit_files`), and the read-write `db.lbug` projection apply.
///
/// Reentrant within the process: a nested acquire returns a guard that shares
/// the already-held fd (incrementing the depth), so a command that acquires
/// twice does not deadlock; the flock is released only when the outermost guard
/// drops. The flock lives on `apg/.trans/specs.lock`.
pub fn acquire_spec_lock(apg_root: &Path) -> anyhow::Result<SpecLockGuard> {
    acquire_spec_lock_inner(apg_root, true)?
        .ok_or_else(|| anyhow::anyhow!("blocking spec lock acquire returned no guard"))
}

/// Non-blocking variant of [`acquire_spec_lock`]: attempts the same exclusive
/// cross-process `specs.lock` flock through the same process-wide reentrant
/// [`SPEC_LOCK`] map. Returns `Ok(Some(guard))` when acquired (reentrantly
/// shared when this process already holds the lock), `Ok(None)` on contention
/// (`EAGAIN`/`EWOULDBLOCK`) without waiting, and `Err` on any other failure.
pub fn try_acquire_spec_lock(apg_root: &Path) -> anyhow::Result<Option<SpecLockGuard>> {
    acquire_spec_lock_inner(apg_root, false)
}

/// Per-worktree probe for the extended write lock: `true` when this
/// process's [`SPEC_LOCK`] map holds `apg_root`'s `specs.lock` flock, `false`
/// otherwise (a missing `.trans` directory is not held). A local read of the
/// in-process map — no flock and no waiting.
pub fn spec_lock_held(apg_root: &Path) -> bool {
    let Some(holder) = SPEC_LOCK.get() else {
        return false;
    };
    let Ok(dir) = std::fs::canonicalize(apg_root.join(".trans")) else {
        return false;
    };
    let lock_path = dir.join("specs.lock");
    let state = holder.lock().unwrap_or_else(|e| e.into_inner());
    state.held.contains_key(&lock_path)
}

/// Shared reentrant-map acquisition path for [`acquire_spec_lock`] (blocking
/// `LOCK_EX`) and [`try_acquire_spec_lock`] (`LOCK_EX | LOCK_NB`). `Ok(None)`
/// is returned only for a contended non-blocking attempt.
fn acquire_spec_lock_inner(
    apg_root: &Path,
    blocking: bool,
) -> anyhow::Result<Option<SpecLockGuard>> {
    let holder = SPEC_LOCK.get_or_init(|| Mutex::new(SpecLockState::default()));
    let mut state = holder.lock().unwrap_or_else(|e| e.into_inner());
    let dir = apg_root.join(".trans");
    std::fs::create_dir_all(&dir)?;
    // Canonicalize the parent so two spellings of the same lock file share one
    // `held` entry (and one fd) instead of deadlocking on a second `flock`.
    let lock_path = std::fs::canonicalize(&dir)?.join("specs.lock");
    if let Some((_, depth)) = state.held.get_mut(&lock_path) {
        // Reentrant: share the existing fd, just add a nesting level.
        *depth += 1;
        return Ok(Some(SpecLockGuard { lock_path }));
    }
    let f = File::create(&lock_path)?;
    #[cfg(unix)]
    {
        let op = if blocking {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        // SAFETY: `f` is a just-created live file whose fd is valid for the call and kept in
        // `state.held` for its lifetime.
        let rc = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&f), op) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if !blocking
                && matches!(err.raw_os_error(), Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK)
            {
                return Ok(None);
            }
            anyhow::bail!("could not acquire write lock {}", lock_path.display());
        }
    }
    #[cfg(not(unix))]
    let _ = blocking;
    state.held.insert(lock_path.clone(), (f, 1));
    Ok(Some(SpecLockGuard { lock_path }))
}

/// Writes `records` to `path` and re-ingests the project into the live DB by
/// sending the worktree session's `transient` operation carrying the path, the
/// project and the records, and returns the server's ok/error.
///
/// This is the **central mutation funnel** for the project's transient
/// bookkeeping — the per-worktree plan store's bucket files
/// (`.trans/plan/phase-<n>.jsonl`, `tasks-<n>.jsonl`, `planned.jsonl`,
/// `progress.jsonl`) and its plans-tier companion
/// (`.trans/plans/<project>.jsonl`), one call per changed file — and the five
/// feedback tier mirrors, plus the shared `_invariants.jsonl` ledger. Durable
/// `apg node` / `apg edge` mutations do NOT route through here: they are
/// node-file writes owned by
/// [`layers::write_project`](crate::layers::write_project).
///
/// The session server runs the membership and refuse-on-stale gates, the
/// before/after delta computation, the atomic JSONL write (or empty-set file
/// removal), the held-handle projection and the `PlanPhase` completion
/// reprojection on its single connection under `specs.lock`. The client opens
/// no database handle and takes no client-side spec lock.
pub fn write_jsonl_and_reingest(
    apg_root: &Path,
    path: &Path,
    project: &str,
    records: &[Record],
) -> anyhow::Result<()> {
    write_jsonl_and_reingest_with_durable(apg_root, path, project, records, false)
}

/// Like [`write_jsonl_and_reingest`], but sets `Request.durable = durable` on
/// the session's `transient` request: when `durable` is true the reply waits
/// behind every earlier pending write's durable step.
///
/// Refuses a missing branch `db.lbug` up front with a named refusal carrying
/// the project and database path (run `apg scan` first), so every caller
/// requires the worktree database. A DB-less plan-store write is handled by
/// `FsStoreIo.write` before this funnel and never reaches here.
pub fn write_jsonl_and_reingest_with_durable(
    apg_root: &Path,
    path: &Path,
    project: &str,
    records: &[Record],
    durable: bool,
) -> anyhow::Result<()> {
    let db_path = apg_root.join(specs::TRANS).join("db.lbug");
    if !db_path.exists() {
        anyhow::bail!(
            "refused: project `{project}` has no branch database `{}` — run `apg scan` first",
            db_path.display()
        );
    }
    let request = session::protocol::Request {
        operation: "transient".to_string(),
        args: serde_json::json!({
            "path": path,
            "project": project,
            "records": records,
        }),
        caller: serde_json::Value::Null,
        durable,
    };
    for response in session::request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "transient mirror write failed".to_string())
            );
        }
    }
    Ok(())
}

/// Re-projects each `PlanPhase` node's derived `completion` column from the
/// assembled transient record set by sending the worktree session's `reproject`
/// operation carrying the records, and returns the server's ok/error.
///
/// The session server runs the reprojection on its held handle under
/// `specs.lock`; the client opens no database handle.
pub(crate) fn reproject_plan_completion(apg_root: &Path, records: &[Record]) -> anyhow::Result<()> {
    reproject_plan_completion_with_durable(apg_root, records, false)
}

/// Like [`reproject_plan_completion`], but sets `Request.durable = durable` on
/// the session's `reproject` request: when `durable` is true the reply waits
/// behind every earlier pending write's durable step.
pub(crate) fn reproject_plan_completion_with_durable(
    apg_root: &Path,
    records: &[Record],
    durable: bool,
) -> anyhow::Result<()> {
    let request = session::protocol::Request {
        operation: "reproject".to_string(),
        args: serde_json::json!({ "records": records }),
        caller: serde_json::Value::Null,
        durable,
    };
    for response in session::request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "plan-completion reprojection failed".to_string())
            );
        }
    }
    Ok(())
}

/// Records one identity on the worktree session's pending-removal ledger by
/// sending the session's `pending-removal` operation carrying the `fqn`, and
/// returns the server's ok/error.
///
/// The session server runs the `MERGE` on its held handle under `specs.lock`;
/// the client opens no database handle.
pub fn record_pending_removal(apg_root: &Path, fqn: &str) -> anyhow::Result<()> {
    let request = session::protocol::Request {
        operation: "pending-removal".to_string(),
        args: serde_json::json!({ "fqn": fqn }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    for response in session::request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "pending-removal record failed".to_string())
            );
        }
    }
    Ok(())
}

pub struct ArtifactDb {
    pub db: Database,
}

/// One **removed durable identity** on the pending-removal ledger: the daemon-era
/// record of a removed `apg/layers/**` node. The table is retained so a database
/// left pending by the retired save model is detected rather than trusted; a
/// per-invocation write never inserts here. The DB table is `PendingRemoval`,
/// keyed on `fqn` alone; it is a node table but deliberately NOT a node label
/// (`load::tables::node_labels` omits it), so a detach delete never drops a
/// pending identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRemoval {
    pub fqn: String,
}

/// True when `fqn` resolves to a node in the live graph (any kind). Used by
/// the test suite and the tool surface; the shipping CLI paths test existence
/// via label queries.
fn node_exists(db: &Database, fqn: &str) -> bool {
    count(
        db,
        &format!("MATCH (n {{fqn: {}}}) RETURN count(*)", lit(fqn)),
    ) > 0
}

/// Runs `RETURN count(*)` and returns the number. Public so the e2e
/// integration crate (`tests/artifacts_e2e.rs`) reaches it as
/// `apg::artifacts::count`.
pub fn count(db: &Database, q: &str) -> i64 {
    Connection::new(db)
        .and_then(|c| c.query(q))
        .map(|r| {
            r.to_string()
                .lines()
                .last()
                .and_then(|l| l.trim().parse().ok())
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Single-quotes a value for a Cypher string literal (escapes `\`, `'`).
pub fn lit(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The floor a `max_db_size` override must clear: 8 MiB. Below it the engine's
/// buffer manager cannot map a working database, so the override is refused
/// rather than silently clamped.
const MIN_MAX_DB_SIZE: u64 = 8 * 1024 * 1024;

/// Parse a byte-size override: a plain integer (`8388608`) or an integer with a
/// binary `K`/`M`/`G` suffix in either case (`64K`, `128M`, `1G`), which
/// multiplies by 1024, 1024² and 1024³ respectively.
fn parse_db_size(raw: &str) -> anyhow::Result<u64> {
    let s = raw.trim();
    let (digits, multiplier) = match s.chars().last() {
        Some('k' | 'K') => (&s[..s.len() - 1], 1024),
        Some('m' | 'M') => (&s[..s.len() - 1], 1024 * 1024),
        Some('g' | 'G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n: u64 = digits.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "database max size `{raw}`: expected a byte size — a plain integer \
             (e.g. 8388608) or a binary K/M/G suffix (e.g. 8M, 1G)"
        )
    })?;
    n.checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("database max size `{raw}` overflows a byte count"))
}

/// Fold the optional `APG_DB_*` override inputs over an engine [`SystemConfig`],
/// purely: the inputs arrive as values, so this reads no environment, touches no
/// file and holds no global state.
///
/// `max_size` is a byte size (see [`parse_db_size`]) that must be **a power of
/// two** and **at least 8 MiB** (`8388608` B) — a value that is neither is
/// refused with an error naming the input, never clamped or dropped. `pool` sets
/// the buffer-pool byte size and `threads` the engine thread count as given.
/// With every input absent the base config is returned **unchanged**, including
/// `read_only` and every other field the caller set.
pub fn apply_db_overrides(
    base: SystemConfig,
    max_size: Option<&str>,
    pool: Option<u64>,
    threads: Option<u64>,
) -> anyhow::Result<SystemConfig> {
    if max_size.is_none() && pool.is_none() && threads.is_none() {
        return Ok(base);
    }
    let mut config = base;
    if let Some(raw) = max_size {
        let bytes = parse_db_size(raw)?;
        if bytes < MIN_MAX_DB_SIZE {
            anyhow::bail!(
                "database max size `{raw}` = {bytes} B is below the 8 MiB (8388608 B) floor"
            );
        }
        if !bytes.is_power_of_two() {
            anyhow::bail!("database max size `{raw}` = {bytes} B is not a power of two");
        }
        config = config.max_db_size(bytes);
    }
    if let Some(pool) = pool {
        config = config.buffer_pool_size(pool);
    }
    if let Some(threads) = threads {
        config = config.max_num_threads(threads);
    }
    Ok(config)
}

/// Read one `APG_DB_*` numeric override: absent is `None`, a plain unsigned
/// integer is the value, and anything else — a non-UTF-8 value included — is an
/// error naming the variable, never silently ignored.
fn env_u64(name: &str) -> anyhow::Result<Option<u64>> {
    match std::env::var(name) {
        Ok(raw) => raw.trim().parse().map(Some).map_err(|_| {
            anyhow::anyhow!("{name} `{raw}`: expected a plain unsigned integer (bytes)")
        }),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(err) => anyhow::bail!("{name}: {err}"),
    }
}

/// The engine [`SystemConfig`] one database open uses, in precedence order:
///
/// 1. the fixture config installed process-wide by
///    [`crate::testutil::install_fixture_db_config`] (test-only), returned with
///    the caller's `read_only` flag applied and without reading any `APG_DB_*`
///    variable — the installed fixture config wins over the environment;
/// 2. otherwise [`SystemConfig::default`] with the site's `read_only` flag, then
///    the fixture-sized `APG_DB_MAX_SIZE` (byte size), `APG_DB_BUFFER_POOL`
///    (bytes) and `APG_DB_THREADS` (count) test overrides folded in through
///    [`apply_db_overrides`];
/// 3. with nothing installed and all three unset the base config is returned
///    unchanged.
///
/// The installer is only ever called by tests, so production behaviour is
/// exactly the engine default — byte-identical to before the installed-config
/// step existed.
///
/// These three variables are read **here and nowhere else** — no caller mutates
/// the process environment. They are test-only: an override that does not parse,
/// or a `max_size` below the 8 MiB floor or not a power of two, is a hard error
/// naming the input, never silently ignored or clamped.
pub fn system_config(read_only: bool) -> anyhow::Result<SystemConfig> {
    if let Some(installed) = crate::testutil::INSTALLED_FIXTURE_DB_CONFIG.get() {
        return Ok(installed.clone().read_only(read_only));
    }
    let max_size = match std::env::var("APG_DB_MAX_SIZE") {
        Ok(raw) => Some(raw),
        Err(std::env::VarError::NotPresent) => None,
        Err(err) => anyhow::bail!("APG_DB_MAX_SIZE: {err}"),
    };
    apply_db_overrides(
        SystemConfig::default().read_only(read_only),
        max_size.as_deref(),
        env_u64("APG_DB_BUFFER_POOL")?,
        env_u64("APG_DB_THREADS")?,
    )
}

/// Opens the database of the registered project `project` at `worktree` — the
/// only open path a project-bound caller may use. A missing database is that
/// project's problem (refused, naming the project, its worktree and the
/// database path), never a reason to read another checkout's database.
pub fn open_project_db(
    project: &str,
    worktree: &Path,
    read_only: bool,
) -> anyhow::Result<Database> {
    crate::spec_conflict::refuse_if_unmerged(worktree)?;
    let db_path = worktree
        .join(specs::LAYOUT)
        .join(specs::TRANS)
        .join("db.lbug");
    if !db_path.exists() {
        anyhow::bail!(
            "refused: project `{project}` at worktree `{}` has no database `{}`. Fix: run `apg scan` inside `{}`.",
            worktree.display(),
            db_path.display(),
            worktree.display()
        );
    }
    Database::new(&db_path, system_config(read_only)?).map_err(|err| {
        anyhow::anyhow!(
            "project `{project}` at worktree `{}`: opening `{}`: {err}",
            worktree.display(),
            db_path.display()
        )
    })
}

/// Whether an open failure names the transient checkpoint-recovery class a
/// read-only open hits while a concurrent writer finishes its checkpoint — the
/// only failures [`ArtifactDb::open_read_only`] retries. Pure: it scans only the
/// error's whole message chain (`{err:#}`), so no I/O, clock or global state.
fn is_checkpoint_recovery_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_lowercase();
    text.contains("checkpoint recovery is pending")
        || text.contains("cannot recover checkpoint wal")
        || (text.contains("checkpoint") && text.contains("shadow file"))
        || (text.contains("wal.checkpoint") && text.contains("past the end"))
}

impl ArtifactDb {
    pub fn open(apg_root: &Path) -> anyhow::Result<ArtifactDb> {
        crate::spec_conflict::refuse_if_unmerged(apg_root)?;
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        if !db_path.exists() {
            anyhow::bail!(
                "{} does not exist — run `apg scan` first",
                db_path.display()
            );
        }
        let db = Database::new(&db_path, system_config(false)?)?;
        Ok(ArtifactDb { db })
    }

    /// Opens the branch database in the **read-only** class — the constructor
    /// verdict paths use so a read takes no exclusive read-write class a
    /// concurrent reader or writer needs. The exclusive read-write class is
    /// reserved for writers; otherwise identical to [`open`](Self::open),
    /// including the missing-database refusal.
    ///
    /// A concurrent writer's checkpoint recovery makes the engine refuse a
    /// read-only open for the moment it runs, so the open is retried in small
    /// steps for a bounded ~5 s. Only that transient recovery class is retried;
    /// any other failure is returned at once, and the last recovery error is
    /// returned after the bound.
    pub fn open_read_only(apg_root: &Path) -> anyhow::Result<ArtifactDb> {
        crate::spec_conflict::refuse_if_unmerged(apg_root)?;
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        if !db_path.exists() {
            anyhow::bail!(
                "{} does not exist — run `apg scan` first",
                db_path.display()
            );
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match Database::new(&db_path, system_config(true)?) {
                Ok(db) => return Ok(ArtifactDb { db }),
                Err(err) => {
                    let err = anyhow::Error::from(err);
                    if !is_checkpoint_recovery_error(&err) || std::time::Instant::now() >= deadline
                    {
                        return Err(err);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    /// A fresh connection to the owned database (borrows `self`, so any
    /// returned rows must be consumed before the next call).
    pub fn conn(&self) -> anyhow::Result<Connection<'_>> {
        Ok(Connection::new(&self.db)?)
    }

    /// Runs a query and returns its formatted output. Used by the test suite
    /// (the e2e integration crates reach it as `apg::artifacts::ArtifactDb::q`);
    /// the shipping CLI paths use label-typed queries via
    /// [`count`](Self::count) or the query subcommand.
    pub fn q(&self, query: &str) -> anyhow::Result<String> {
        Ok(self.conn()?.query(query)?.to_string())
    }

    /// Existence of any node at `fqn` in the live graph. Used by the test suite
    /// and the tool surface; the shipping CLI paths test existence via label
    /// queries.
    pub fn has_node(&self, fqn: &str) -> bool {
        node_exists(&self.db, fqn)
    }

    /// The code-graph label of `fqn` (Function/Struct/File/Module/
    /// UnresolvedTarget), or `None` when it is not a code node.
    pub fn code_label(&self, fqn: &str) -> Option<&'static str> {
        for l in ["Function", "Struct", "File", "Module", "UnresolvedTarget"] {
            if count(
                &self.db,
                &format!("MATCH (n:{l} {{fqn: {}}}) RETURN count(*)", lit(fqn)),
            ) > 0
            {
                return Some(l);
            }
        }
        None
    }

    /// The **Implementation** label of `fqn` — one of the four Implementation
    /// tier labels (Module/File/Struct/Function), or `None`. Unlike
    /// [`code_label`](Self::code_label) this deliberately EXCLUDES
    /// `UnresolvedTarget`: an unresolved reference is not real code. Used by
    /// the apply gate's planned-node realization check — a planned node is
    /// realized only when a scanned Implementation node occupies its FQN
    /// (PlanCompletion-SPEC.md; a planned FQN that happens to match an
    /// UnresolvedTarget is not code).
    pub fn impl_label(&self, fqn: &str) -> Option<&'static str> {
        for l in ["Function", "Struct", "File", "Module"] {
            if count(
                &self.db,
                &format!("MATCH (n:{l} {{fqn: {}}}) RETURN count(*)", lit(fqn)),
            ) > 0
            {
                return Some(l);
            }
        }
        None
    }

    /// The DB label of any node — code or spec/plan — or `None` when `fqn`
    /// does not resolve. Unlike [`code_label`](Self::code_label) (code tables
    /// only), this covers every node table; `add_note` uses it to decide
    /// whether a `--on` target is an allowable `Details` target (R2).
    pub fn node_label(&self, fqn: &str) -> Option<&'static str> {
        load::node_labels().iter().copied().find(|l| {
            count(
                &self.db,
                &format!("MATCH (n:{l} {{fqn: {}}}) RETURN count(*)", lit(fqn)),
            ) > 0
        })
    }

    /// True when `fqn` is a `planned` Implementation node (a plan-writer-authored
    /// placeholder awaiting realization — GraphModel-SPEC.md). Pending anchors
    /// are detected by `status: planned`, never a separate kind.
    /// The label of a `planned` Implementation node at `fqn`, or `None`.
    pub fn is_planned(&self, fqn: &str) -> bool {
        for l in ["Struct", "Function", "File", "Module"] {
            if count(
                &self.db,
                &format!(
                    "MATCH (n:{l} {{fqn: {}}}) WHERE n.status = 'planned' RETURN count(*)",
                    lit(fqn)
                ),
            ) > 0
            {
                return true;
            }
        }
        false
    }

    /// The two code-reference universes `layers::validate_change_over` (and the
    /// direct `validate_change`) validate `implemented-by` targets against, read
    /// from the **live database this handle already holds** — the borrowed-handle
    /// twin of [`crate::artifacts::code_universes`], so the write-through never
    /// opens a second `db.lbug` handle nor reads `apg/.trans/graph.jsonl`:
    ///
    /// - `scanned` — the real code FQNs of the four Implementation labels
    ///   (`Module`/`File`/`Struct`/`Function`) whose `status` is not `planned`.
    /// - `planned` — the FQNs of those labels carrying `status = 'planned'` (a
    ///   plan-writer placeholder awaiting realization). The plan store's
    ///   `Record::PlannedNode` declarations are projected into exactly these rows
    ///   by the authoring paths, so the held DB reproduces
    ///   [`crate::artifacts::code_universes`]'s union without touching the
    ///   transient plan files.
    ///
    /// Unlike the free [`crate::artifacts::code_universes`] (which reads over the
    /// handle-free [`crate::session::request`] to the worktree's live session
    /// and opens no database handle itself), this borrows the caller's held
    /// handle, so the write-through reuses ONE open. `UnresolvedTarget` is
    /// deliberately excluded — an unresolved reference is not code.
    pub fn code_universes_from_db(&self) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
        let conn = self.conn()?;
        let mut scanned = BTreeSet::new();
        let mut planned = BTreeSet::new();
        let labels = PLANNED_CODE_LABELS.join("|");
        let result = conn.query(&format!("MATCH (n:{labels}) RETURN n.fqn, n.status"))?;
        for row in result {
            let fqn = row.first().map(|v| v.to_string()).unwrap_or_default();
            let status = row.get(1).map(|v| v.to_string()).unwrap_or_default();
            if status == "planned" {
                planned.insert(fqn);
            } else {
                scanned.insert(fqn);
            }
        }
        Ok((scanned, planned))
    }

    /// DELETE-then-CREATE the single `Scan` row (fqn [`crate::schema::SCAN_HEAD`],
    /// `scan/HEAD`) on the **already-open** database, setting it to the same git
    /// state the caller just re-anchored the database's own `Scan` row to.
    ///
    /// This primitive is the write half of every durability point's
    /// reconciliation: a durable commit re-anchors the database's own `Scan` row
    /// through this primitive (`git::reanchor_scan_meta`, which opens the DB and
    /// writes the row), and this primitive brings that row to the identical
    /// state — the row it DELETE-then-CREATEs is the row
    /// [`crate::git::db_recorded_scan`] reads, so the database's account of
    /// itself can never disagree with the row written for it.
    ///
    /// The columns mirror the two existing writers exactly — the splice's step 9
    /// ([`crate::splice::apply`]) and [`crate::load::tables::build_load_files`]'s
    /// `Scan` table: `git_sha`/`content_key` are empty strings when `None`,
    /// `git_clean` renders `"true"`/`"false"` (empty when `None`), and
    /// `scanned_at` is **preserved** from the row being replaced — a metadata
    /// mutation re-anchors, it never re-scans, so the scan's own timestamp must
    /// survive.
    ///
    /// Runs on a fresh connection over the caller's handle, so the caller never
    /// reopens `db.lbug`.
    pub fn refresh_scan_row(
        &self,
        git_sha: Option<&str>,
        git_clean: Option<bool>,
        content_key: Option<&str>,
    ) -> anyhow::Result<()> {
        let conn = self.conn()?;
        let (_, rows) = query_rows(&conn, "MATCH (s:Scan) RETURN s.scanned_at AS scanned_at")?;
        let scanned_at = rows
            .first()
            .map(|row| cell(row, 0))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(crate::git::now_iso8601);
        conn.query("MATCH (s:Scan) DELETE s")?;
        conn.query(&format!(
            "CREATE (s:Scan {{fqn: {}, git_sha: {}, git_clean: {}, content_key: {}, scanned_at: {}}})",
            lit(crate::schema::SCAN_HEAD),
            lit(git_sha.unwrap_or("")),
            lit(&git_clean.map(|c| c.to_string()).unwrap_or_default()),
            lit(content_key.unwrap_or("")),
            lit(&scanned_at),
        ))?;
        Ok(())
    }

    /// Reads the single `Scan` row on the **already-open** database — the
    /// held-handle twin of [`crate::git::state::db_recorded_scan_result`]:
    /// the same query and the same field parsing (an empty `git_sha` is
    /// `Ok(None)`, `git_clean` is `"true"`/`"false"`, an empty `content_key`
    /// parses to `content_key: None`), with a read error propagating as `Err`.
    ///
    /// Runs on the caller's held handle through [`conn`](Self::conn), so the
    /// session server reads its own `Scan` row with no second
    /// `ArtifactDb::open` and no `crate::session::request`.
    pub fn recorded_scan_from_db(&self) -> anyhow::Result<Option<crate::git::RecordedScan>> {
        let conn = self.conn()?;
        let (_, rows) = query_rows(
            &conn,
            "MATCH (s:Scan) RETURN s.git_sha AS git_sha, s.git_clean AS git_clean, s.content_key AS content_key",
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let sha = cell(row, 0);
        if sha.is_empty() {
            return Ok(None);
        }
        let clean = match cell(row, 1).as_str() {
            "true" => true,
            "false" => false,
            _ => return Ok(None),
        };
        let key = cell(row, 2);
        Ok(Some(crate::git::RecordedScan {
            sha,
            clean,
            content_key: (!key.is_empty()).then_some(key),
        }))
    }

    /// Re-projects each `PlanPhase` node's derived `completion` column from the
    /// assembled transient record set the funnel has just merged, on this
    /// handle's own connection (`self.conn()`, no `ArtifactDb::open`).
    ///
    /// The verdict derives exactly as the scan's ingest derives it: every task's
    /// status is folded last-wins through the store's own `fold_progress` /
    /// `task_status_or_planned` pair (the store serialises each task twice — its
    /// status-less definition line and its status-bearing `progress.jsonl` line,
    /// which `specs::plan_files` orders last), then `plan_blocking_feedback` and
    /// `phase_completion` judge every phase over the phase→task `Contains` records
    /// and the valid implementation-phase stamp evidence
    /// ([`crate::artifacts::stamp::gate::implementation_phase_stamps`], read here
    /// for this same `apg_root`'s own stamp log), so a funnel invocation publishes
    /// exactly the verdict the scan projection publishes for this worktree — no
    /// rescan.
    ///
    /// One transaction writes every phase's cell. A database built before the
    /// column existed carries no `completion` property and must still take the
    /// write, so a `table_info('PlanPhase')` probe skips the projection only when
    /// the column is genuinely absent.
    pub(crate) fn reproject_plan_completion_on(
        &self,
        apg_root: &Path,
        records: &[Record],
    ) -> anyhow::Result<()> {
        let statuses = crate::plan_cmd::store::fold_progress(
            records
                .iter()
                .filter_map(|r| match r {
                    Record::Task { fqn, status, .. } => {
                        Some(crate::plan_cmd::store::ProgressRecord {
                            fqn: fqn.clone(),
                            status: status.clone(),
                        })
                    }
                    _ => None,
                })
                .collect(),
        );
        let mut plan_records: Vec<Record> = records.to_vec();
        for record in &mut plan_records {
            if let Record::Task { fqn, status, .. } = record {
                *status = crate::plan_cmd::store::task_status_or_planned(
                    statuses.get(fqn).map(String::as_str).unwrap_or(""),
                )
                .to_string();
            }
        }

        let blocking = crate::plan_cmd::status::plan_blocking_feedback(&plan_records);
        let phases: BTreeMap<u32, String> = plan_records
            .iter()
            .filter_map(|r| match r {
                Record::PlanPhase { fqn, number, .. } => Some((*number, fqn.clone())),
                _ => None,
            })
            .collect();
        if phases.is_empty() {
            return Ok(());
        }

        let conn = self.conn()?;
        let (_, columns) = query_rows(&conn, "CALL table_info('PlanPhase') RETURN name")?;
        if !columns.iter().any(|row| cell(row, 0) == "completion") {
            return Ok(());
        }

        let stamps = crate::artifacts::stamp::gate::implementation_phase_stamps(apg_root)?;

        conn.query("BEGIN TRANSACTION")?;
        let result = (|| -> anyhow::Result<()> {
            for (number, fqn) in &phases {
                let complete = crate::plan_cmd::status::phase_completion(
                    &plan_records,
                    &blocking,
                    &stamps,
                    *number,
                )
                .is_ok();
                conn.query(&format!(
                    "MATCH (n:PlanPhase {{fqn: {}}}) SET n.completion = {}",
                    lit(fqn),
                    lit(if complete { "true" } else { "false" })
                ))?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.query("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Insert-or-replace one identity on the **held handle**'s pending-removal
    /// ledger: `MERGE (n:PendingRemoval {fqn})`, keyed on the
    /// table's primary key, so recording the same identity twice is idempotent
    /// and never duplicates a row. Retained with the ledger for the retired save
    /// model — a per-invocation write never records here — and a database left
    /// pending by it is detected rather than trusted.
    ///
    /// Runs on a fresh connection over the caller's handle and touches no
    /// `apg/layers/**` file.
    pub fn record_pending_removal(&self, fqn: &str) -> anyhow::Result<()> {
        self.conn()?
            .query(&format!("MERGE (n:PendingRemoval {{fqn: {}}})", lit(fqn)))?;
        Ok(())
    }

    pub fn has_pending_state(&self) -> bool {
        let conn = match self.conn() {
            Ok(conn) => conn,
            Err(_) => return true,
        };
        let ledger: Vec<PendingRemoval> = match query_rows(
            &conn,
            "MATCH (n:PendingRemoval) RETURN n.fqn ORDER BY n.fqn",
        ) {
            Ok((_, rows)) => rows
                .into_iter()
                .map(|row| PendingRemoval { fqn: cell(&row, 0) })
                .collect(),
            Err(_) => return true,
        };
        pending_state_present(
            |table| {
                query_rows(
                    &conn,
                    &format!("MATCH (n:{table}) WHERE n.updated = 1 RETURN count(*)"),
                )
                .map(|(_, rows)| rows.first().is_none_or(|row| cell(row, 0) != "0"))
                .unwrap_or(true)
            },
            &ledger,
        )
    }

    /// Answer whether the **held handle** carries pending state — the
    /// held-handle twin of [`db_has_pending_state_result`], reading the
    /// `PendingRemoval` ledger and each durable node table's `updated = 1` row
    /// count over `self.conn()` through [`query_rows`] and folding the answers
    /// through [`pending_state_present`]. It opens no second database handle
    /// and makes no session request.
    ///
    /// An unreadable connection or ledger query is an `Err`, never a silent
    /// pending; a per-table probe error stays pending, matching the free twin
    /// (that table's shape differs — e.g. no `updated` column — which
    /// `validate_compatible` labels).
    pub fn pending_state_result_from_db(&self) -> anyhow::Result<bool> {
        let conn = self.conn()?;
        let (_, ledger_rows) = query_rows(
            &conn,
            "MATCH (n:PendingRemoval) RETURN n.fqn ORDER BY n.fqn",
        )?;
        let ledger: Vec<PendingRemoval> = ledger_rows
            .into_iter()
            .map(|row| PendingRemoval { fqn: cell(&row, 0) })
            .collect();
        Ok(pending_state_present(
            |table| {
                query_rows(
                    &conn,
                    &format!("MATCH (n:{table}) WHERE n.updated = 1 RETURN count(*)"),
                )
                .map(|(_, rows)| rows.first().is_none_or(|row| cell(row, 0) != "0"))
                .unwrap_or(true)
            },
            &ledger,
        ))
    }

    /// The held-handle twin of [`PreviousScan::capture`]: reads the previous
    /// scan's snapshot (pending-state ledger and dirty counts, code universes
    /// and kinds, `Agent` rows, `Scan` content key) over `self.conn()` through
    /// [`query_rows`] and delegates to [`PreviousScan::capture_with`], failing
    /// closed to `None` on any read error or pending state. Opens no second
    /// database handle and makes no session request.
    pub fn capture_previous_scan_from_db(&self) -> Option<PreviousScan> {
        let conn = self.conn().ok()?;
        PreviousScan::capture_with(|cypher| {
            let (names, rows) = query_rows(&conn, cypher).ok()?;
            Some(
                rows.into_iter()
                    .map(|row| {
                        let mut object = serde_json::Map::new();
                        for (index, name) in names.iter().enumerate() {
                            object
                                .insert(name.clone(), serde_json::Value::String(cell(&row, index)));
                        }
                        object
                    })
                    .collect(),
            )
        })
    }
}

/// The **previous scan's database**, read once and carried forward by a rebuild:
/// the two code universes, the recorded Implementation kind of every code FQN,
/// and the `Agent` records the scan must re-emit. It owns **no** database
/// handle — [`PreviousScan::capture`] opens no handle of its own, reading the
/// rows over the handle-free live session request — so the next scan is free to
/// replace `db.lbug`.
///
/// Every field mirrors the previous database's rows:
#[derive(Debug, Clone, PartialEq)]
pub struct PreviousScan {
    /// The real code FQNs: the four Implementation labels whose `status` is not
    /// `planned` (see [`PLANNED_CODE_LABELS`]).
    pub scanned: BTreeSet<String>,
    /// The FQNs of those labels carrying `status = 'planned'` — declared code
    /// the previous scan had not yet seen realized.
    pub planned: BTreeSet<String>,
    /// Every code FQN's recorded kind, lowercased — `module`, `file`, `struct`
    /// or `function`, taken from the row's label (a planned row's kind is its
    /// declared label's kind too). The rebuild carries these so a realized
    /// planned node keeps its identity.
    pub kinds: BTreeMap<String, String>,
    /// The previous database's `Agent` rows as export records (`name` is the
    /// FQN with its `agent.` prefix stripped, matching
    /// [`crate::splice::seed`]'s record identity), the roster the rebuild must
    /// re-emit.
    pub agents: Vec<Record>,
    /// The content-identity key of the previous database's single `Scan` row —
    /// the tree the local `db.lbug` was built from — or `None` when the
    /// database carries no `Scan` row or an empty key (the shape
    /// [`crate::splice::seed::recorded_content_key`] reads).
    pub content_key: Option<String>,
}

impl PreviousScan {
    /// Capture the previous database's snapshot over handle-free `query`
    /// operations through the live session ([`crate::session::request`]) on
    /// `apg/.trans/db.lbug` — no `Database::new`, no database handle of its
    /// own: the scanned and planned code universes, every code row's label as
    /// its kind, and every `Agent` row. This is the scan's snapshot of the
    /// database it is about to replace — the source for the previous-database
    /// read, splice eligibility, the kind map a rebuild carries for planned
    /// nodes, and the Agent records it re-emits.
    ///
    /// **Fails closed.** An absent database, an unreadable one, a database
    /// carrying pending state (a dirty row or a pending-removal identity — a
    /// database left that way by the retired save model never seeds a rebuild),
    /// or any failed read yields `None`: never a partial snapshot and never a
    /// hard error, so the incremental/splice path cannot seed from an
    /// untrustworthy previous database.
    ///
    /// The returned struct holds no `Database`, and the read opens no handle of
    /// its own, so the caller's scan is free to replace the file.
    ///
    /// Delegates to [`PreviousScan::capture_result`] and folds its error
    /// (including a session [`crate::session::LockOrderRefusal`]) to `None`;
    /// callers that must distinguish the refusal use `capture_result`.
    pub fn capture(apg_root: &Path) -> Option<PreviousScan> {
        Self::capture_result(apg_root).ok().flatten()
    }

    /// The fallible twin of [`PreviousScan::capture`]: the same capture over
    /// the handle-free session request, except that a session
    /// [`crate::session::LockOrderRefusal`] — matched by downcast anywhere in
    /// the request error's chain — is returned unwrapped as the outermost
    /// error instead of being folded to `None`, so the caller can release
    /// `specs.lock`, re-ensure the session and retry. Every other outcome —
    /// an absent database, a non-`ok` response, a malformed row, pending
    /// state, or any other session error — keeps the fail-closed `Ok(None)`.
    pub fn capture_result(apg_root: &Path) -> anyhow::Result<Option<PreviousScan>> {
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        if !db_path.exists() {
            return Ok(None);
        }
        let refusal: RefCell<Option<session::LockOrderRefusal>> = RefCell::new(None);
        let snapshot = Self::capture_with(|cypher| {
            let request = crate::session::protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({ "cypher": cypher }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            let responses = match crate::session::request(apg_root, &request) {
                Ok(responses) => responses,
                Err(err) => {
                    if let Some(found) = err
                        .chain()
                        .find_map(|source| source.downcast_ref::<session::LockOrderRefusal>())
                    {
                        *refusal.borrow_mut() = Some(found.clone());
                    }
                    return None;
                }
            };
            let mut rows = Vec::new();
            for response in responses {
                if response.status == "error" {
                    return None;
                }
                for row in response.rows {
                    rows.push(row.as_object()?.clone());
                }
            }
            Some(rows)
        });
        match refusal.into_inner() {
            Some(refusal) => Err(refusal.into()),
            None => Ok(snapshot),
        }
    }

    /// The query-transport-independent capture core: performs the ledger,
    /// pending-state, code-universe, per-label kind, `Agent` and `Scan` reads
    /// through `run` (the row-map shape the session's `query_rows` seam
    /// produces), failing closed to `None` on any read failure or pending
    /// state.
    pub(crate) fn capture_with(
        run: impl Fn(&str) -> Option<Vec<serde_json::Map<String, serde_json::Value>>>,
    ) -> Option<PreviousScan> {
        let ledger_rows = run("MATCH (n:PendingRemoval) RETURN n.fqn AS fqn ORDER BY n.fqn")?;
        let ledger: Vec<PendingRemoval> = ledger_rows
            .iter()
            .map(|row| PendingRemoval {
                fqn: row
                    .get("fqn")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            })
            .collect();
        let pending = pending_state_present(
            |table| {
                run(&format!(
                    "MATCH (n:{table}) WHERE n.updated = 1 RETURN count(*) AS n"
                ))
                .map(|rows| {
                    rows.first().is_none_or(|row| {
                        row.get("n").and_then(|v| v.as_str()).unwrap_or_default() != "0"
                    })
                })
                .unwrap_or(true)
            },
            &ledger,
        );
        if pending {
            return None;
        }
        let labels = PLANNED_CODE_LABELS.join("|");
        let rows = run(&format!(
            "MATCH (n:{labels}) RETURN n.fqn AS fqn, n.status AS status"
        ))?;
        let mut scanned = BTreeSet::new();
        let mut planned = BTreeSet::new();
        for row in rows {
            let fqn = row
                .get("fqn")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let status = row
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if status == "planned" {
                planned.insert(fqn);
            } else {
                scanned.insert(fqn);
            }
        }
        let mut kinds = BTreeMap::new();
        for label in PLANNED_CODE_LABELS {
            let rows = run(&format!("MATCH (n:{label}) RETURN n.fqn AS fqn"))?;
            for row in rows {
                let fqn = row.get("fqn").and_then(|v| v.as_str()).unwrap_or_default();
                if !fqn.is_empty() {
                    kinds.insert(fqn.to_string(), label.to_ascii_lowercase());
                }
            }
        }
        let rows = run(
            "MATCH (n:Agent) RETURN n.fqn AS fqn, n.path AS path, n.start_line AS start_line, n.end_line AS end_line ORDER BY n.fqn",
        )?;
        let mut agents = Vec::with_capacity(rows.len());
        for row in rows {
            let fqn = row.get("fqn").and_then(|v| v.as_str()).unwrap_or_default();
            let Some(name) = fqn.strip_prefix("agent.") else {
                continue;
            };
            agents.push(Record::Agent {
                name: name.to_string(),
                path: row
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                start_line: row
                    .get("start_line")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or(0),
                end_line: row
                    .get("end_line")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or(0),
            });
        }
        let rows = run("MATCH (s:Scan) RETURN s.content_key AS content_key")?;
        let content_key = rows
            .first()
            .and_then(|row| row.get("content_key"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(PreviousScan {
            scanned,
            planned,
            kinds,
            agents,
            content_key,
        })
    }
}

/// Build the durable-authored edge [`Record`] for one `(a)-[r:TABLE]->(b)` row,
/// keyed by its rel table. The inverse of
/// [`edge_merge`](crate::artifacts::merge::edge_merge)'s table arm — every
/// `table` here is a durable authored edge kind, so the fallback is
/// unreachable.
#[cfg(test)]
pub(crate) fn durable_edge_record(
    table: &str,
    from: String,
    to: String,
    properties: NodeProperties,
) -> Record {
    match table {
        "Contains" => Record::Contains {
            from,
            to,
            properties,
        },
        "DrivenBy" => Record::DrivenBy {
            from,
            to,
            properties,
        },
        "SpecImplementedBy" => Record::SpecImplementedBy {
            from,
            to,
            properties,
        },
        "Calls" => Record::Calls {
            from,
            to,
            properties,
        },
        "Publishes" => Record::Publishes {
            from,
            to,
            properties,
        },
        "Subscribes" => Record::Subscribes {
            from,
            to,
            properties,
        },
        "Requires" => Record::Requires {
            from,
            to,
            properties,
        },
        "Reads" => Record::Reads {
            from,
            to,
            properties,
        },
        "Writes" => Record::Writes {
            from,
            to,
            properties,
        },
        "IsRole" => Record::IsRole {
            from,
            to,
            properties,
        },
        "Realises" => Record::Realises {
            from,
            to,
            properties,
        },
        "Uses" => Record::Uses {
            from,
            to,
            properties,
        },
        "Represents" => Record::Represents {
            from,
            to,
            properties,
        },
        "Details" => Record::Details {
            from,
            to,
            properties,
        },
        "AppliesTo" => Record::AppliesTo {
            from,
            to,
            properties,
        },
        other => unreachable!("no durable authored edge table `{other}`"),
    }
}

/// One durable node table's reconstruction shape: `(DB table label, non-FQN
/// columns in `create_schema` order, the body column, the metadata columns and
/// the node-file `properties` key each feeds)`.
///
/// `columns` includes the trailing `properties` serialized-properties column
/// (`properties_from_json` decodes it into the node file's full map); the
/// metadata columns are merged back over the decoded map so a table that
/// predates the column still reconstructs its typed keys.
type DurableNodeTable = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// Every durable node table — the `apg/layers/**` node-file layers
/// (requirements, domain, solution, implementation, global) — with the metadata
/// columns a node file's `properties` map carries and the serialized-properties
/// column that carries the full map (including arbitrary keys and an `Entity`'s
/// `kind`). The transient `.trans` tables (`Feedback`, `PlanPhase`, `Task`) are
/// not node files and are absent.
const DURABLE_NODE_TABLES: &[DurableNodeTable] = &[
    (
        "Requirement",
        &["id", "title", "body", "feature", "properties"],
        "body",
        &[("id", "id"), ("feature", "feature")],
    ),
    ("Stakeholder", &["name", "body", "properties"], "body", &[]),
    ("User", &["name", "body", "properties"], "body", &[]),
    (
        "Note",
        &["body", "kind", "properties"],
        "body",
        &[("kind", "kind")],
    ),
    ("Constraint", &["name", "body", "properties"], "body", &[]),
    (
        "DomainGroup",
        &["name", "attribute", "root", "body", "properties"],
        "body",
        &[("attribute", "attribute"), ("root", "root")],
    ),
    ("Entity", &["name", "body", "properties"], "body", &[]),
    ("Value", &["name", "body", "properties"], "body", &[]),
    ("Service", &["name", "body", "properties"], "body", &[]),
    ("System", &["name", "body", "properties"], "body", &[]),
    (
        "Container",
        &["name", "kind", "body", "properties"],
        "body",
        &[("kind", "kind")],
    ),
    ("Component", &["name", "body", "properties"], "body", &[]),
    ("Person", &["name", "body", "properties"], "body", &[]),
    ("Actor", &["name", "body", "properties"], "body", &[]),
    ("Role", &["name", "body", "properties"], "body", &[]),
];

/// Decide whether a database carries **pending state** from pure inputs: one
/// per-table row answer over the durable node tables ([`DURABLE_NODE_TABLES`],
/// the `apg/layers/**` roster the retired save model marks `updated = 1`, walked
/// in its declared order so a table added to that roster is governed here by
/// construction) plus the pending-removal ledger.
///
/// Pending state is present iff the ledger holds at least one identity or at
/// least one durable node table reports a dirty row — the shape a database left
/// by the retired save model has exactly when it still owes a write or delete.
/// A per-invocation write never produces this state, so a current database is
/// always clean. The ledger is consulted
/// first: a pending deletion is pending state even when every durable row is
/// clean, and an empty ledger leaves the decision to the roster alone.
///
/// `row_present` is the caller's **per-table row answer** — the live query
/// decides what "a dirty row is present" means for one table label, and a fake
/// row source drives the same rule in tests — so the walk visits one label per
/// call, stopping at the first `true`. The rule itself opens no database,
/// touches no file and spawns no process; the handle-backed
/// `ArtifactDb::has_pending_state` and the path-level `db_has_pending_state`
/// both fold their row answers through it, so the two predicates agree by
/// construction.
pub fn pending_state_present<F>(mut row_present: F, pending_removals: &[PendingRemoval]) -> bool
where
    F: FnMut(&str) -> bool,
{
    if !pending_removals.is_empty() {
        return true;
    }
    DURABLE_NODE_TABLES
        .iter()
        .any(|&(table, _, _, _)| row_present(table))
}

/// Answer whether the database under an `apg/` layout root carries **pending
/// state** — the same question [`ArtifactDb::has_pending_state`] answers from a
/// held handle — with an **unreadable database reported as a read failure**
/// rather than as pending state. It reads the pending-removal ledger and the
/// per-table dirty counts over the handle-free live session request
/// ([`crate::session::request`] `query` operations) — no `Database::new`, no
/// `Connection::new`, no direct lbug handle. Three outcomes:
///
/// - `Ok(false)` — an **absent** `db.lbug`: there is nothing to discard, so
///   this is not an error and not a reason to refuse a scan;
/// - `Err` — the database cannot be read at all: a failed session request or an
///   `error` response on the pending-removal ledger read;
/// - `Ok(decision)` — the database is readable, and the ledger plus the
///   per-table row answers fold through the shared pure rule
///   [`pending_state_present`] — the same roster walk that rule drives for the
///   handle-backed sibling, never a second independent probe.
///
/// A **per-table probe error stays pending** (the `unwrap_or(true)` below): a
/// probe that errors means that table's *shape* differs (e.g. no `updated`
/// column), which the separate `validate_compatible` check labels. It does not
/// mean the database is unreadable, so only the failed session request or the
/// `error` response on the ledger read above are read failures. Dirty means
/// exactly `updated = 1`; a row whose `updated` is NULL is not pending. Opens
/// no write handle and touches no `apg/layers/**` file.
pub fn db_has_pending_state_result(apg_root: &Path) -> anyhow::Result<bool> {
    let db_path = apg_root.join(specs::TRANS).join("db.lbug");
    if !db_path.exists() {
        return Ok(false);
    }
    let run = |cypher: &str| -> anyhow::Result<Vec<serde_json::Value>> {
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": cypher }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        let mut rows = Vec::new();
        for response in crate::session::request(apg_root, &request)? {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response.error.unwrap_or_else(|| "query failed".to_string())
                );
            }
            rows.extend(response.rows);
        }
        Ok(rows)
    };
    let rows = run("MATCH (n:PendingRemoval) RETURN n.fqn AS fqn ORDER BY n.fqn")?;
    let ledger: Vec<PendingRemoval> = rows
        .into_iter()
        .map(|row| PendingRemoval {
            fqn: row
                .get("fqn")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        })
        .collect();
    Ok(pending_state_present(
        |table| {
            run(&format!(
                "MATCH (n:{table}) WHERE n.updated = 1 RETURN count(*) AS n"
            ))
            .map(|rows| {
                rows.first().is_none_or(|row| {
                    row.get("n").and_then(|v| v.as_str()).unwrap_or_default() != "0"
                })
            })
            .unwrap_or(true)
        },
        &ledger,
    ))
}

/// The fail-closed legacy projection of [`db_has_pending_state_result`]:
/// `true` for a pending database **and** for an unreadable one (`Err`), `false`
/// only for an absent one. Every reader that must never treat an unreadable
/// database as clean — `is_fresh`'s freshness evaluation, the scan and the
/// pipeline — keeps this answer; a caller that must
/// distinguish "unreadable now" from "pending" uses
/// [`db_has_pending_state_result`].
pub fn db_has_pending_state(apg_root: &Path) -> bool {
    db_has_pending_state_result(apg_root).unwrap_or(true)
}
