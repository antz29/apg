//! Per-invocation client attach to a worktree's live session.
//!
//! Every production command opens a [`Session`] for the length of its
//! invocation: a handle-free attach holding only the layout root, sending its
//! requests over the session channel — the worktree's live session is
//! discovered or started lazily on the first [`Session::request`], with no
//! database handle opened in the client process.
//!
//! The module also declares the session wire [`protocol`], the [`server`]
//! module (the lifecycle of the worktree's live session process), the
//! [`socket`] module (socket addressing, discovery, stale-socket sweep and
//! detached spawn) and the [`durable`] module (write-then-durable: apply a
//! validated change to lbug first and queue its durable step).

pub mod durable;
pub mod protocol;
pub mod server;
pub mod socket;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// A per-invocation client attach to a worktree's live session, holding no
/// database handle.
///
/// Every production command holds one for the length of its invocation; the
/// worktree's live session is discovered or started lazily on the session
/// channel when [`Session::request`] sends a request.
pub struct Session {
    /// The layout root whose live session [`Session::request`] addresses.
    apg_root: PathBuf,
}

/// The distinguished refusal [`request`] returns when this process holds this
/// worktree's `specs.lock` and no live session socket is discovered: the
/// request stays attach-only instead of acquiring the worktree's `session.lock`
/// (`socket::StartupLock`) under `specs.lock`. A `specs.lock` held for another
/// worktree refuses nothing. The caller must release `specs.lock`, re-ensure
/// the session, then re-take `specs.lock` and re-validate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOrderRefusal {
    pub(crate) apg_root: PathBuf,
}

impl LockOrderRefusal {
    /// Creates the refusal naming the layout root `apg_root` whose session
    /// could not be discovered.
    pub fn new(apg_root: &Path) -> Self {
        Self {
            apg_root: apg_root.to_path_buf(),
        }
    }
}

impl std::fmt::Display for LockOrderRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lock-order refusal: this process holds specs.lock and no live session was found for {} — release specs.lock, re-ensure the session, then re-take specs.lock and re-validate",
            self.apg_root.display()
        )
    }
}

impl std::error::Error for LockOrderRefusal {}

/// Process-wide reentrant rebuild session guards: one blocking `session.lock`
/// flock per canonical layout root, shared by every nested guard for that root
/// and released (the map entry removed, closing the fd) when the outermost
/// guard drops.
static REBUILD_GUARDS: OnceLock<Mutex<HashMap<PathBuf, (socket::StartupLock, usize)>>> =
    OnceLock::new();

/// A held rebuild session guard: the worktree's blocking `session.lock` flock
/// with the worktree's live session drained and closed.
///
/// The guard is always acquired outside the session fence (a `specs.lock`
/// holder refuses it) and held across the rebuild, so `session.lock` is taken
/// before and released after `specs.lock`.
#[must_use = "dropping the guard immediately releases session.lock"]
pub struct RebuildGuard {
    key: PathBuf,
}

impl Drop for RebuildGuard {
    fn drop(&mut self) {
        let Some(holder) = REBUILD_GUARDS.get() else {
            return;
        };
        let mut state = holder.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, depth)) = state.get_mut(&self.key) {
            *depth -= 1;
            if *depth == 0 {
                // Dropping the StartupLock releases the flock and closes the fd.
                state.remove(&self.key);
            }
        }
    }
}

impl RebuildGuard {
    /// Takes the rebuild session guard for `apg_root`: refuses while this
    /// process holds `apg_root`'s `specs.lock` (the per-root probe judges that
    /// worktree alone — a `specs.lock` held for another worktree refuses
    /// nothing), otherwise takes the blocking `session.lock` through the
    /// process-wide per-worktree reentrant map keyed by the canonical
    /// `apg_root`, then drains and closes the worktree's live session while
    /// holding `session.lock`.
    ///
    /// A nested acquire for the same canonical root returns a guard at depth+1
    /// sharing the held `session.lock` open file description, with no second
    /// blocking flock and no second drain/close; a distinct worktree root takes
    /// its own `session.lock`.
    ///
    /// The live session is discovered directly via `repo_identity` +
    /// [`project_id`] + [`socket::discover`] (never [`request`], which could try
    /// to start a session while `session.lock` is held), sent one protocol
    /// `close` request, and required to answer one terminal `ok` line; the
    /// guard then waits (bounded) until discovery returns `None`. A stream-end
    /// (EOF, broken pipe or reset) during the handshake means the session is
    /// already closing on its idle timeout, so the guard only waits (bounded)
    /// until discovery returns `None`. No live socket is a no-op.
    pub fn acquire(apg_root: &Path) -> anyhow::Result<RebuildGuard> {
        use std::io::{BufRead, BufReader, ErrorKind, Write};

        let key = crate::git::state::canonical(apg_root);
        let holder = REBUILD_GUARDS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut state = holder.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, depth)) = state.get_mut(&key) {
            *depth += 1;
            return Ok(RebuildGuard { key });
        }
        // Never take this worktree's session.lock while this process holds its
        // specs.lock: session.lock is always taken before specs.lock.
        if crate::artifacts::db::spec_lock_held(apg_root) {
            anyhow::bail!(
                "lock-order refusal: cannot take session.lock for {} while this process holds specs.lock — release specs.lock first",
                apg_root.display()
            );
        }
        let lock = socket::StartupLock::acquire(apg_root)?;
        state.insert(key.clone(), (lock, 1));
        let closed = (|| -> anyhow::Result<()> {
            let identity = crate::git::repo_identity(apg_root)?;
            let project_id = project_id(&identity)?;
            let Some(stream) = socket::discover(&identity.main_root, &project_id) else {
                return Ok(());
            };
            let close = protocol::Request {
                operation: "close".to_string(),
                args: serde_json::Value::Null,
                caller: serde_json::Value::Null,
                durable: false,
            };
            let encoded = protocol::encode_request(&close)?;
            // A session already entering Closing (its idle timeout fired while
            // this guard took `session.lock`) accepts and drops the connection,
            // so a stream-end here means the session is already closing.
            let stream_ended = |err: &std::io::Error| {
                matches!(
                    err.kind(),
                    ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::UnexpectedEof
                        | ErrorKind::NotConnected
                )
            };
            let mut stream = stream;
            let acknowledged = match stream.write_all(encoded.as_bytes()) {
                Ok(()) => {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) => break false,
                            Ok(_) => {}
                            Err(err) if stream_ended(&err) => break false,
                            Err(err) => return Err(err.into()),
                        }
                        let response = protocol::decode_response(&line)?;
                        if response.status == "ok" {
                            break true;
                        }
                        if response.status == "error" {
                            anyhow::bail!(
                                "session for {} refused the close request: {}",
                                apg_root.display(),
                                response.error.unwrap_or_default()
                            );
                        }
                    }
                }
                Err(err) if stream_ended(&err) => false,
                Err(err) => return Err(err.into()),
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if socket::discover(&identity.main_root, &project_id).is_none() {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "session socket for {} remained live after {}",
                        apg_root.display(),
                        if acknowledged {
                            "the close acknowledgement"
                        } else {
                            "the close handshake ended"
                        }
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        })();
        if let Err(err) = closed {
            state.remove(&key);
            return Err(err);
        }
        Ok(RebuildGuard { key })
    }
}

/// Reports whether this process holds a rebuild session guard for `apg_root`
/// (keyed by the canonical layout root, shared with [`RebuildGuard::acquire`]).
///
/// A local read of the process-wide guard map: no flock is taken and nothing
/// waits.
pub fn rebuild_guard_held(apg_root: &Path) -> bool {
    let Some(holder) = REBUILD_GUARDS.get() else {
        return false;
    };
    let key = crate::git::state::canonical(apg_root);
    let state = holder.lock().unwrap_or_else(|e| e.into_inner());
    state.contains_key(&key)
}

/// Derives the project id of the checkout `identity` describes.
///
/// The main checkout is always `main`. A linked worktree is named by its
/// registered project name (the read-only registry entry whose canonical
/// worktree equals `identity.checkout_root`), else its branch, else its
/// checkout directory name; an unresolvable worktree is an error.
pub fn project_id(identity: &crate::git::identity::RepoIdentity) -> anyhow::Result<String> {
    if !identity.is_worktree {
        return Ok("main".to_string());
    }
    let registered = crate::registry::Registry::open_read_only(&crate::registry::registry_path(
        &identity.main_root,
    ))
    .ok()
    .and_then(|registry| registry.entries().ok())
    .and_then(|entries| {
        entries
            .into_iter()
            .find(|entry| crate::git::state::canonical(&entry.worktree) == identity.checkout_root)
            .map(|entry| entry.name)
    });
    registered
        .or_else(|| identity.branch.clone())
        .or_else(|| {
            identity
                .checkout_root
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not resolve the project id of worktree {}",
                identity.checkout_root.display()
            )
        })
}

/// Sends one protocol [`Request`](protocol::Request) to the worktree's live
/// session at `apg_root`, starting that session lazily when none is running,
/// and returns the decoded response lines. Opens no database handle: the
/// caller needs no [`Session`].
///
/// Discovery runs first: the live session's socket is found by matching the
/// main checkout's and project's socket prefix and connecting to it. On a
/// failed connect, when this process holds no `specs.lock` for `apg_root`, the
/// blocking startup lock is taken and discovery is re-run inside it, so a
/// caller that lost the spawn election attaches to the elected session; only
/// when discovery still finds none does the lock holder sweep stale sockets and
/// spawn the detached `apg session serve --worktree <path>` process. The
/// spawner keeps the lock while it waits for the spawned session's socket to
/// be discovered (the spawned process is told the lock is held and does not
/// re-acquire it), releasing it only once discovery succeeds or on
/// timeout/error, so concurrent first callers blocked on the lock acquire it
/// after the socket is bound, re-discover it and attach instead of spawning a
/// second session.
///
/// While this process holds `apg_root`'s `specs.lock` (the per-root probe
/// [`crate::artifacts::db::spec_lock_held`] — a `specs.lock` held for another
/// worktree refuses nothing) or a rebuild session guard for `apg_root`
/// ([`rebuild_guard_held`], whose `session.lock` a fresh `StartupLock` would
/// self-deadlock on), the path is attach-only: a discovered live session is
/// attached and sent to as usual, but a discovery miss never acquires the
/// startup lock (nor sweeps/starts a session) and returns the distinguished
/// [`LockOrderRefusal`] instead, on the initial attempt and on a stream-end
/// retry alike.
///
/// A missing `apg_root/.trans/db.lbug` consults those same two probes first
/// (returning [`LockOrderRefusal`] when either holds), else takes the blocking
/// startup lock and re-checks the database under it: a caller arriving while a
/// rebuild holds `session.lock` and has transiently discarded `db.lbug`
/// therefore waits, and only a database still absent once the lock is free (an
/// un-scanned worktree) is refused with *does not exist — run `apg scan`
/// first*.
///
/// The request is written as one JSONL line and its response lines are read
/// until a terminal `ok` or `error` response. If the attached stream ends
/// before a terminal response — EOF, or the stream-end I/O errors a caller
/// racing the session's idle close can see (`BrokenPipe` or `ConnectionReset`
/// on the write, `ConnectionReset` on the read) — discovery and startup are
/// re-run — re-attaching to a live session or spawning a fresh one — and the
/// same request is re-sent, up to three attempts; the last attempt surfaces
/// the closed-session error. The request's `durable` flag is carried unchanged
/// on every operation — read or write alike — so a read operation can request
/// the durable barrier too.
pub fn request(
    apg_root: &Path,
    request: &protocol::Request,
) -> anyhow::Result<Vec<protocol::Response>> {
    use std::io::{BufRead, BufReader, Write};

    crate::spec_conflict::refuse_if_unmerged(apg_root)?;
    let db_path = apg_root.join(crate::specs::TRANS).join("db.lbug");
    if !db_path.exists() {
        // A rebuild holding session.lock may have discarded db.lbug
        // transiently (scan --force): wait on session.lock for it, unless
        // taking session.lock now would invert the lock order or self-deadlock.
        if crate::artifacts::db::spec_lock_held(apg_root) || rebuild_guard_held(apg_root) {
            return Err(LockOrderRefusal::new(apg_root).into());
        }
        let lock = socket::StartupLock::acquire(apg_root)?;
        if !db_path.exists() {
            anyhow::bail!(
                "{} does not exist — run `apg scan` first",
                db_path.display()
            );
        }
        drop(lock);
    }

    let identity = crate::git::repo_identity(apg_root)?;
    let project_id = project_id(&identity)?;

    // A connect can land in the idle-close race: the session accepts the
    // stream and then ends it before a terminal response, which surfaces
    // as EOF or as a stream-end I/O error (EPIPE/ECONNRESET). Re-run
    // discovery (re-attaching or spawning a fresh session) and re-send up
    // to a small attempt bound; other errors are never retried.
    const MAX_ATTEMPTS: usize = 3;
    let encoded = protocol::encode_request(request)?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut stream = match socket::discover(&identity.main_root, &project_id) {
            Some(stream) => stream,
            None => {
                // Never take session.lock (StartupLock) while this process
                // holds this apg_root's specs.lock or a rebuild guard for this
                // apg_root: stay attach-only and refuse by name.
                if crate::artifacts::db::spec_lock_held(apg_root) || rebuild_guard_held(apg_root) {
                    return Err(LockOrderRefusal::new(apg_root).into());
                }
                let lock = socket::StartupLock::acquire(apg_root)?;
                if let Some(stream) = socket::discover(&identity.main_root, &project_id) {
                    drop(lock);
                    stream
                } else {
                    socket::sweep_stale(&identity.main_root, &project_id);
                    socket::spawn_detached(&lock, apg_root)?;
                    // Keep the startup lock held until the spawned session's
                    // socket is bound, so concurrent first callers blocked in
                    // StartupLock::acquire win it only after that point,
                    // re-discover the socket and attach instead of sweeping
                    // and spawning a second session.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    let stream = loop {
                        if let Some(stream) = socket::discover(&identity.main_root, &project_id) {
                            break stream;
                        }
                        if std::time::Instant::now() >= deadline {
                            let stderr = std::fs::read_to_string(
                                apg_root
                                    .join(crate::specs::TRANS)
                                    .join("session-stderr.log"),
                            )
                            .map(|text| text.trim().to_string())
                            .unwrap_or_default();
                            let detail = if stderr.is_empty() {
                                String::new()
                            } else {
                                format!("; session stderr:\n{stderr}")
                            };
                            anyhow::bail!(
                                "session process for {} did not start within 10 s{}",
                                apg_root.display(),
                                detail
                            );
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    };
                    drop(lock);
                    stream
                }
            }
        };

        if let Err(err) = stream.write_all(encoded.as_bytes()) {
            if matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) {
                if attempt >= MAX_ATTEMPTS {
                    anyhow::bail!("session closed before the response completed");
                }
                continue;
            }
            return Err(err.into());
        }
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut reader = BufReader::new(stream);
        let mut responses = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            let ended = match reader.read_line(&mut line) {
                Ok(n) => n == 0,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => true,
                Err(err) => return Err(err.into()),
            };
            if ended {
                if attempt >= MAX_ATTEMPTS {
                    anyhow::bail!("session closed before the response completed");
                }
                break;
            }
            let response = protocol::decode_response(&line)?;
            let terminal = response.status == "ok" || response.status == "error";
            responses.push(response);
            if terminal {
                return Ok(responses);
            }
        }
    }
}

/// Ensures the worktree's live session before taking `specs.lock`, then holds
/// `specs.lock` across `f`, the fenced body.
///
/// While this process holds no rebuild session guard for `apg_root` (see
/// [`rebuild_guard_held`]), the worktree's live session is ensured through the
/// session channel — a cheap `query` request via [`request`], which discovers
/// or lazily starts the session (taking and dropping `session.lock`) — when
/// `apg_root/.trans/db.lbug` exists. While a rebuild guard is held for
/// `apg_root`, the ensure ping is skipped: the session is intentionally closed
/// and this process holds `session.lock`, so no request or `StartupLock` runs.
/// The exclusive `specs.lock` is then acquired and held across the call of
/// `f`, and dropped when `f` returns.
///
/// When `f` returns the distinguished [`LockOrderRefusal`] directly (matched
/// by downcast, never by message), the guard is dropped and the per-root
/// [`crate::artifacts::db::spec_lock_held`] probe for `apg_root` is checked:
/// while a rebuild guard is held for `apg_root`, or while this process still
/// holds `apg_root`'s `specs.lock` (the call is nested inside an outer holder;
/// a `specs.lock` held for another worktree refuses nothing), the refusal is
/// returned.
/// Otherwise the fence's own worktree session (when `db.lbug` exists) and the
/// refusing worktree's session named by the refusal's `apg_root` (when
/// distinct and its `db.lbug` exists) are re-ensured, `specs.lock` re-taken
/// and `f` re-run from the top. Any other result — including a refusal wrapped
/// in outer error context — is returned unchanged, so `f` is never re-run for
/// it.
pub fn with_session_before_spec_lock<T>(
    apg_root: &Path,
    mut f: impl FnMut() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let guard_held = rebuild_guard_held(apg_root);
    loop {
        if !guard_held && apg_root.join(crate::specs::TRANS).join("db.lbug").exists() {
            let ping = protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            request(apg_root, &ping)?;
        }
        let guard = crate::artifacts::acquire_spec_lock(apg_root)?;
        let result = f();
        drop(guard);
        match result {
            Ok(value) => return Ok(value),
            Err(err) => {
                // Only the distinguished refusal itself — the outermost error
                // object, not one wrapped in outer context — re-runs `f`.
                let refusal_root = err
                    .chain()
                    .next()
                    .and_then(|source| source.downcast_ref::<LockOrderRefusal>())
                    .map(|refusal| refusal.apg_root.clone());
                let Some(refusal_root) = refusal_root else {
                    return Err(err);
                };
                if guard_held || crate::artifacts::db::spec_lock_held(apg_root) {
                    return Err(err);
                }
                if refusal_root != apg_root
                    && refusal_root
                        .join(crate::specs::TRANS)
                        .join("db.lbug")
                        .exists()
                {
                    let ping = protocol::Request {
                        operation: "query".to_string(),
                        args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
                        caller: serde_json::Value::Null,
                        durable: false,
                    };
                    request(&refusal_root, &ping)?;
                }
                continue;
            }
        }
    }
}

impl Session {
    /// Attaches to the worktree's live session at the layout root `apg_root`
    /// without opening a database handle. Discovery and lazy startup happen on
    /// the session channel when [`Session::request`] sends a request.
    pub fn open(apg_root: &Path) -> anyhow::Result<Session> {
        Ok(Session {
            apg_root: apg_root.to_path_buf(),
        })
    }

    /// Sends one protocol [`Request`](protocol::Request) to the worktree's
    /// live session at this attach's layout root. Delegates to the free
    /// [`request`] function.
    ///
    /// The `rebuild-scan` operation is the non-force rebuilding scan's
    /// exclusive database-work request on the session's single connection
    /// queue. Its `args` is the mode object the server validates —
    /// `{"mode": "splice", "delta": <SpliceDeltaWire JSON>}` or
    /// `{"mode": "full", "load_dir": "<absolute path>"}` — and it is always
    /// sent with `durable: false`. Its reply is exactly one terminal line:
    /// `ok` (`status: "ok"`, no rows or columns) once the session's held
    /// handle serves the rebuilt graph, returned as the one-line `Ok` — the
    /// `splice` mode carries the serialized [`crate::splice::SpliceReport`]
    /// counts in `result`, `full` leaves `result` null; or an `error` line
    /// carrying the failure message, returned as `Err` with that message — a
    /// splice error is the caller's signal to fall back to the `full` request,
    /// while a `full` error fails the scan. No `rows` lines are accepted from
    /// either mode; the bounded stream-end retry of [`request`] applies
    /// unchanged.
    pub fn request(&self, request: &protocol::Request) -> anyhow::Result<Vec<protocol::Response>> {
        if request.operation != "rebuild-scan" {
            return self::request(&self.apg_root, request);
        }
        let mut rebuild = request.clone();
        rebuild.durable = false;
        let responses = self::request(&self.apg_root, &rebuild)?;
        if responses.len() != 1 {
            anyhow::bail!(
                "rebuild-scan `{}` must answer exactly one terminal response line (got {} lines)",
                request
                    .args
                    .get("mode")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown"),
                responses.len()
            );
        }
        let response = responses.into_iter().next().expect("one response line");
        match response.status.as_str() {
            "ok" => {
                if !response.rows.is_empty() || !response.columns.is_empty() {
                    anyhow::bail!("rebuild-scan `ok` response must carry no rows or columns");
                }
                Ok(vec![response])
            }
            "error" => {
                let message = response
                    .error
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "rebuild-scan failed".to_string());
                anyhow::bail!("{message}");
            }
            status => anyhow::bail!("rebuild-scan answered unexpected response status `{status}`"),
        }
    }
}

/// Discards a `.trans` directory's derived database: `db.lbug` **and its
/// `.wal`/`.shm` sidecars** (the suffixes [`crate::splice::publish`] asserts
/// on), and nothing else. Best-effort — an absent artifact is not an error.
///
/// Removing only `db.lbug` is not enough: a `db.lbug.wal` left behind by an
/// unclean exit makes the next `Database::new("db.lbug")` panic with a
/// database-id mismatch, so the sidecars must go too. This is the ONE discard
/// used by every forced-rebuild path: `apg scan --force`, the scan pipeline's
/// pending-state discard and its full-load branch, and the merge path's
/// unlanded-rebuild recovery. No caller keeps a second deletion list.
///
/// There is no `graph.jsonl` export to discard: the derived index is
/// `db.lbug` and its sidecars alone. The node files under `apg/layers/**` and
/// every source file are never touched here; the caller rebuilds the database
/// from them.
pub(crate) fn discard_derived_index(trans_dir: &Path) {
    for name in ["db.lbug", "db.lbug.wal", "db.lbug.shm"] {
        let _ = std::fs::remove_file(trans_dir.join(name));
    }
}

#[cfg(test)]
mod tests;
