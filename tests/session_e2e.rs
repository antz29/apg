//! E2E harness for the per-worktree live session: scratch git repos, the
//! candidate binary's session process, `/tmp` socket discovery, idle-close
//! waits and kill/cleanup. The `mod e2e` scenarios below use these helpers;
//! real I/O only, every test `#[ignore]`d and run through `cargo test-e2e`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use apg::schema::Record;
use apg::testutil::{ApgCommand, Repo};

/// A scratch git repo with a linked project worktree `foo` — the standard
/// [`Repo`] fixture — plus the worktree's layout root the session helpers
/// address. Returns `(wt_apg_root, repo, wt_root)`.
fn session_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("session-{tag}"));
    let wt = repo.start_project("foo");
    let wt_apg = wt.join(apg::specs::LAYOUT);
    (wt_apg, repo, wt)
}

/// The socket-addressing identity of a worktree's layout root:
/// `(main_root, project_id)`, the two inputs the `/tmp` session prefix hashes.
fn socket_identity(apg_root: &Path) -> (PathBuf, String) {
    let identity = apg::git::repo_identity(apg_root)
        .unwrap_or_else(|e| panic!("repo identity for {}: {e:#}", apg_root.display()));
    let project_id = apg::session::project_id(&identity)
        .unwrap_or_else(|e| panic!("project id for {}: {e:#}", apg_root.display()));
    (identity.main_root, project_id)
}

/// Whether the worktree's live session is discoverable (its `/tmp` socket
/// exists and accepts a connection). A connection is opened and dropped
/// immediately; the server ends that empty stream at EOF.
fn live_session_attached(apg_root: &Path) -> bool {
    let (main_root, project_id) = socket_identity(apg_root);
    apg::session::socket::discover(&main_root, &project_id).is_some()
}

/// Polls `cond` until it holds or `timeout` elapses, panicking with `what` on
/// expiry.
fn wait_until(timeout: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until the worktree's live session socket is discoverable.
fn wait_for_session(apg_root: &Path, timeout: Duration) {
    wait_until(
        timeout,
        &format!("live session for {}", apg_root.display()),
        || live_session_attached(apg_root),
    );
}

/// Waits until the worktree's live session has closed and its socket is no
/// longer discoverable (its idle timeout fired or it was sent a close).
fn wait_for_idle_close(apg_root: &Path, timeout: Duration) {
    wait_until(
        timeout,
        &format!("session close for {}", apg_root.display()),
        || !live_session_attached(apg_root),
    );
}

/// The layout root `serve_worktree` addresses for `worktree`: the path itself
/// when it already holds `.trans`, else its `apg/` child.
fn layout_root(worktree: &Path) -> PathBuf {
    if worktree.join(apg::specs::TRANS).is_dir() {
        worktree.to_path_buf()
    } else {
        worktree.join(apg::specs::LAYOUT)
    }
}

/// A live session process the test spawned itself, so it holds the child
/// handle: teardown is a deterministic kill rather than a socket handshake.
struct SessionProcess {
    child: Child,
    apg_root: PathBuf,
    main_root: PathBuf,
    project_id: String,
}

/// Spawns the candidate binary's hidden `apg session serve --worktree
/// <worktree>` as a child we own, with `idle_timeout_secs` as its
/// `APG_SESSION_IDLE_TIMEOUT_SECS`. Its stdin and stdout are discarded and
/// stderr inherited so a start failure is visible in the test output; drop
/// kills it and sweeps any socket it left behind.
fn spawn_session(worktree: &Path, idle_timeout_secs: u64) -> SessionProcess {
    let worktree_arg = worktree.to_string_lossy().into_owned();
    let mut cmd = ApgCommand::new(&["session", "serve", "--worktree", &worktree_arg])
        .cwd(worktree)
        .env(
            "APG_SESSION_IDLE_TIMEOUT_SECS",
            &idle_timeout_secs.to_string(),
        )
        .command();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("spawn session serve for {}: {e}", worktree.display()));
    let apg_root = layout_root(worktree);
    let (main_root, project_id) = socket_identity(&apg_root);
    SessionProcess {
        child,
        apg_root,
        main_root,
        project_id,
    }
}

impl SessionProcess {
    /// Waits until the spawned session's `/tmp` socket accepts connections.
    fn wait_ready(&self, timeout: Duration) {
        wait_for_session(&self.apg_root, timeout);
    }

    /// Kills the session process (SIGKILL — an abrupt crash that drains
    /// nothing), reaps it and sweeps the stale socket it leaves behind.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        apg::session::socket::sweep_stale(&self.main_root, &self.project_id);
    }
}

impl Drop for SessionProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Closes a live session the test did not spawn itself (a lazily-started
/// detached one) through its own `close` protocol request, then waits for its
/// socket to disappear.
fn close_live_session(apg_root: &Path, timeout: Duration) {
    if !live_session_attached(apg_root) {
        return;
    }
    let request = apg::session::protocol::Request {
        operation: "close".to_string(),
        args: serde_json::Value::Null,
        caller: serde_json::Value::Null,
        durable: false,
    };
    let responses = apg::session::request(apg_root, &request)
        .unwrap_or_else(|e| panic!("close live session for {}: {e:#}", apg_root.display()));
    assert!(
        responses.iter().any(|r| r.status == "ok"),
        "close live session for {} did not return ok: {responses:?}",
        apg_root.display()
    );
    wait_for_idle_close(apg_root, timeout);
}

/// The live session socket paths for one `(main_root, project_id)` socket
/// identity: every `/tmp/apg_<root-hash>_<project-hash>_<seed>.sock` entry.
fn sockets_for(main_root: &Path, project_id: &str) -> Vec<PathBuf> {
    let prefix = apg::session::socket::socket_prefix(main_root, project_id);
    let mut found: Vec<PathBuf> = std::fs::read_dir("/tmp")
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.to_string_lossy().starts_with(&prefix))
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

/// [`sockets_for`] for a layout root, deriving its `(main_root, project_id)`
/// socket identity.
fn session_sockets(apg_root: &Path) -> Vec<PathBuf> {
    let (main_root, project_id) = socket_identity(apg_root);
    sockets_for(&main_root, &project_id)
}

/// A scanned scratch worktree (a hermetic payload scanned into `wt_apg`) and
/// its repo — the basic fixture for the session scenarios (no project row, no
/// session yet).
fn scanned_session_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let (wt_apg, repo, wt) = session_fixture(tag);
    std::fs::create_dir_all(wt.join("code")).unwrap();
    std::fs::write(
        wt.join("code/seed.scan.jsonl"),
        apg::testutil::code_payload("fixture.mod", "code/seed.go", &["Store"]),
    )
    .unwrap();
    apg::testutil::wt_commit(&wt, &["code/seed.scan.jsonl"], "seed code");
    apg::testutil::scan_checkout(&wt).unwrap();
    (wt_apg, repo, wt)
}

/// Runs the candidate binary in `cwd` with `args`, asserting success and
/// returning its captured output.
fn apg_ok(cwd: &Path, args: &[&str]) -> std::process::Output {
    let out = ApgCommand::new(args).cwd(cwd).output();
    assert!(
        out.status.success(),
        "apg {args:?} in {} failed: {}{}",
        cwd.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The last stdout line of a successful `apg query <cypher>` — a scalar
/// query's CSV value.
fn query_value(cwd: &Path, cypher: &str) -> String {
    let out = apg_ok(cwd, &["query", cypher]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .map(|line| line.trim().to_string())
        .unwrap_or_default()
}

/// The node-file path of a global constraint under `apg/layers/**`.
fn global_constraint_file(wt_apg: &Path, name: &str) -> PathBuf {
    apg::layers::node_file_path(wt_apg, apg::layers::Layer::Global, "constraint", name)
}

/// Drains every pending write on the worktree's live session through the
/// session-wire durable barrier (a `durable: true` read): the session commits
/// every earlier pending write in apply order before replying.
fn drain_session_durable(apg_root: &Path) {
    let request = apg::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
        caller: serde_json::Value::Null,
        durable: true,
    };
    let responses = apg::session::request(apg_root, &request)
        .unwrap_or_else(|e| panic!("durable session barrier for {}: {e:#}", apg_root.display()));
    assert!(
        responses.iter().all(|r| r.status != "error") && responses.iter().any(|r| r.status == "ok"),
        "durable session barrier for {} failed: {responses:?}",
        apg_root.display()
    );
}

/// A main-checkout scratch repo seeded with the fixture's hermetic code
/// payload (`fixture.mod.Store`), the default backlog kinds and one `now`
/// backlog item per id, committed and hermetically scanned.
fn seeded_repo(tag: &str, items: &[&str]) -> Repo {
    let repo = Repo::new(&format!("session-{tag}"));
    repo.write(
        "code/seed.scan.jsonl",
        &apg::testutil::code_payload("fixture.mod", "code/seed.go", &["Store"]),
    );
    apg::backlog::types::seed_default_types(&repo.root).unwrap();
    for (index, item) in items.iter().enumerate() {
        repo.write(
            &format!("apg/backlog/{item}.md"),
            &format!(
                "---\nstate: now\nrank: {}0\nkind: feature\n---\n{item} body\n",
                index + 1
            ),
        );
    }
    repo.commit_all("seed scan payload and backlog items");
    apg::testutil::scan_checkout(&repo.root).unwrap();
    repo
}

/// Writes a minimal verify-passing plan for `project` into `apg_root`'s
/// transient plan store: one phase with one target-less task (no operation
/// edge, so no code path enters the plan-boundary stamp content), its
/// implementation-phase stamps issued, then saved again so the phase
/// completion latch re-derives.
fn write_minimal_plan(apg_root: &Path, project: &str) {
    let records = vec![
        Record::PlanPhase {
            fqn: format!("{project}/plan.phase-01"),
            number: 1,
            title: "P1".to_string(),
            deliverable: "the session e2e change-set".to_string(),
            status: "pending".to_string(),
            completion: None,
        },
        Record::Task {
            fqn: format!("{project}/plan.phase-01.task-1"),
            title: "session lifecycle check".to_string(),
            status: "pending".to_string(),
        },
        Record::Contains {
            from: format!("{project}/plan.phase-01"),
            to: format!("{project}/plan.phase-01.task-1"),
            properties: apg::layers::NodeProperties::default(),
        },
    ];
    apg::plan_cmd::store::save_store(apg_root, project, &records).unwrap();
    apg::testutil::issue_implementation_phase_stamps(apg_root, project).unwrap();
    apg::plan_cmd::store::save_store(apg_root, project, &records).unwrap();
}

mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs locks); run via cargo test-e2e"]
    fn lazy_start_and_idle_close_drain_the_pending_durable_write() {
        let (wt_apg, repo, wt) = scanned_session_fixture("idle");
        let file = global_constraint_file(&wt_apg, "lazy");
        let before = apg::testutil::commit_count(&wt);
        assert!(
            !live_session_attached(&wt_apg),
            "no session starts ahead of the first request"
        );

        // First request lazily starts the worktree's session (the detached
        // session inherits the idle timeout from this child), applies the bare
        // write and returns before its durable step.
        let out = ApgCommand::new(&["node", "add", "global", "constraint", "lazy"])
            .cwd(&wt)
            .env("APG_SESSION_IDLE_TIMEOUT_SECS", "2")
            .output();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            live_session_attached(&wt_apg),
            "the first request lazily starts the worktree session"
        );
        assert!(
            !file.exists(),
            "a bare write has not serialised its node file yet"
        );
        assert_eq!(
            apg::testutil::commit_count(&wt),
            before,
            "a bare write has not committed yet"
        );
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.lazy'}) RETURN count(n)"
            ),
            "1",
            "the bare write is immediately queryable on the held database"
        );

        // Idle close: the session closes when its idle timeout expires and
        // drains the pending durable write before it exits.
        wait_for_idle_close(&wt_apg, Duration::from_secs(20));
        wait_until(
            Duration::from_secs(20),
            "the idle-closed session to unlink its socket",
            || session_sockets(&wt_apg).is_empty(),
        );
        wait_until(
            Duration::from_secs(20),
            "the idle-close durable drain to commit the pending write",
            || apg::testutil::commit_count(&wt) == before + 1,
        );
        assert!(
            file.exists(),
            "the idle close must drain the pending write's node file before it closes"
        );

        // The next database call lazily starts a fresh session, which reads the
        // drained node.
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.lazy'}) RETURN count(n)"
            ),
            "1"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the next request lazily starts a fresh session"
        );
        close_live_session(&wt_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs locks); run via cargo test-e2e"]
    fn write_then_durable_commits_one_node_file_set_and_exact_commit_count() {
        let (wt_apg, repo, wt) = scanned_session_fixture("write-then-durable");
        let commits = || apg::testutil::commit_count(&wt);
        let file = |name: &str| global_constraint_file(&wt_apg, name);

        // write-then-durable: a bare write applies to the session's held
        // database at once (immediately queryable) and returns BEFORE its
        // durable step — no node file on disk and no commit yet.
        assert!(!live_session_attached(&wt_apg));
        let before = commits();
        apg_ok(&wt, &["node", "add", "global", "constraint", "a"]);
        assert!(
            !file("a").exists(),
            "a bare write must not serialise its node file before the durable step"
        );
        assert_eq!(
            commits(),
            before,
            "a bare write must not commit before the durable step"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the bare write lazily started the session"
        );
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.a'}) RETURN count(n)"
            ),
            "1",
            "the bare write is applied to the held database at once"
        );

        // A durable READ barrier waits behind every earlier pending write's
        // durable step before replying: on return the node file has landed and
        // exactly one commit landed.
        drain_session_durable(&wt_apg);
        assert!(
            file("a").exists(),
            "the durable read barrier must have landed a's node file"
        );
        assert_eq!(
            commits(),
            before + 1,
            "the durable read barrier commits the pending write exactly once"
        );

        // A bare write `b` is pending, then a protocol-level durable write `c`
        // blocks until every earlier pending write's durable step AND its own
        // have completed: on return both node files exist, exactly one commit
        // per write landed (in apply order: b then c), and the reply waited for
        // both.
        let before = commits();
        apg_ok(&wt, &["node", "add", "global", "constraint", "b"]);
        assert!(!file("b").exists());
        assert_eq!(commits(), before);
        let c = apg::testutil::node("global", "constraint", "c");
        let request = apg::session::protocol::Request {
            operation: "write".to_string(),
            args: serde_json::json!({ "writes": [c], "deletes": [] }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        let responses = apg::session::request(&wt_apg, &request).unwrap();
        assert!(
            responses.iter().all(|r| r.status != "error")
                && responses.iter().any(|r| r.status == "ok"),
            "the durable write must succeed: {responses:?}"
        );
        assert!(
            file("b").exists(),
            "the durable write's barrier landed the earlier pending write's node file"
        );
        assert!(
            file("c").exists(),
            "the durable write returned only after its own node file landed"
        );
        assert_eq!(
            commits(),
            before + 2,
            "the durable write committed the pending write and itself — one commit each"
        );
        let git = git2::Repository::open(&wt).unwrap();
        let head = git.head().unwrap().peel_to_commit().unwrap();
        let parent = head.parent(0).unwrap();
        assert!(
            parent
                .tree()
                .unwrap()
                .get_path(Path::new("apg/layers/global/constraint/b.json"))
                .is_ok(),
            "the first commit is the earlier pending write `b`"
        );
        assert!(
            head.tree()
                .unwrap()
                .get_path(Path::new("apg/layers/global/constraint/c.json"))
                .is_ok(),
            "the second commit is the durable write `c`"
        );
        assert!(
            parent
                .tree()
                .unwrap()
                .get_path(Path::new("apg/layers/global/constraint/c.json"))
                .is_err(),
            "`c` lands in its own commit, after `b`"
        );

        // The `--durable` CLI write blocks until its own durable step completes:
        // its node file exists and exactly one commit landed the moment the
        // command returns.
        let before = commits();
        apg_ok(
            &wt,
            &["node", "add", "global", "constraint", "e", "--durable"],
        );
        assert!(
            file("e").exists(),
            "a --durable write returns only after its node file lands"
        );
        assert_eq!(
            commits(),
            before + 1,
            "a --durable write returns only after exactly one commit"
        );

        // A durable removal is the same write-then-durable step for a delete:
        // on return the node file is removed and exactly one commit landed.
        let before = commits();
        apg_ok(
            &wt,
            &["node", "rm", "global", "constraint", "a", "--durable"],
        );
        assert!(
            !file("a").exists(),
            "a --durable rm returns only after the node file is removed"
        );
        assert_eq!(
            commits(),
            before + 1,
            "a --durable rm returns only after exactly one commit"
        );
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.a'}) RETURN count(n)"
            ),
            "0",
            "the durable removal's row is removed at once"
        );

        // `--durable=false` opts out: the write returns once applied, before its
        // durable step; the durable barrier then commits exactly that one write.
        let before = commits();
        apg_ok(
            &wt,
            &[
                "node",
                "add",
                "global",
                "constraint",
                "d",
                "--durable=false",
            ],
        );
        assert!(
            !file("d").exists(),
            "--durable=false opts out of the durable barrier"
        );
        assert_eq!(commits(), before);
        drain_session_durable(&wt_apg);
        assert!(file("d").exists());
        assert_eq!(commits(), before + 1);

        close_live_session(&wt_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs locks); run via cargo test-e2e"]
    fn crash_loss_discards_an_applied_write_whose_durable_step_never_ran() {
        let (wt_apg, repo, wt) = scanned_session_fixture("crash");
        let file = global_constraint_file(&wt_apg, "lost");
        let before = apg::testutil::commit_count(&wt);
        // A session process we own, with a long idle timeout, so the crash is
        // a deterministic SIGKILL of the process holding the pending write.
        let mut session = spawn_session(&wt, 300);
        session.wait_ready(Duration::from_secs(20));

        // A bare write applies to the session's held database and returns
        // before its durable step; the pending durable step lives only in the
        // session.
        apg_ok(&wt, &["node", "add", "global", "constraint", "lost"]);
        assert!(!file.exists());
        assert_eq!(apg::testutil::commit_count(&wt), before);
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.lost'}) RETURN count(n)"
            ),
            "1",
            "the write applied to the held database before the crash"
        );

        // SIGKILL the session: the pending durable step dies with the process —
        // the node file never lands and no commit is made (the durable store
        // lost the write the caller never made durable).
        session.kill();
        assert!(
            !live_session_attached(&wt_apg),
            "the killed session is gone"
        );
        assert!(
            !file.exists(),
            "the crashed session's pending durable step never writes the node file"
        );
        assert_eq!(
            apg::testutil::commit_count(&wt),
            before,
            "the crashed session's pending durable step never commits"
        );

        // The next request lazily starts a fresh session over the same graph.
        assert_eq!(query_value(&wt, "RETURN 1 AS ok"), "1");
        assert!(live_session_attached(&wt_apg));
        close_live_session(&wt_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs locks); run via cargo test-e2e"]
    fn concurrent_clients_share_one_session_and_serialise_their_writes() {
        let (wt_apg, repo, wt) = scanned_session_fixture("concurrent");
        const N: usize = 6;
        assert!(!live_session_attached(&wt_apg));
        let before = apg::testutil::commit_count(&wt);

        // N concurrent first callers contend on the startup lock: one elected
        // session is spawned and every caller attaches to it instead of
        // spawning its own.
        let mut kids = Vec::with_capacity(N);
        for i in 0..N {
            let name = format!("c{i}");
            let child = ApgCommand::new(&[
                "node",
                "add",
                "global",
                "constraint",
                name.as_str(),
                "--durable",
            ])
            .cwd(&wt)
            .spawn();
            kids.push((i, child));
        }
        for (i, child) in kids {
            // The multi-request client freshness snapshot can conservatively
            // refuse `graph is stale` when another client's durable commit lands
            // between probes — retry only that refusal, never a lock error.
            let name = format!("c{i}");
            let args = [
                "node",
                "add",
                "global",
                "constraint",
                name.as_str(),
                "--durable",
            ];
            let mut out = child.wait_with_output().unwrap();
            let mut stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let mut stale_retries = 0;
            while !out.status.success() && stderr.contains("graph is stale") && stale_retries < 10 {
                stale_retries += 1;
                out = ApgCommand::new(&args).cwd(&wt).output();
                stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            }
            assert!(
                out.status.success(),
                "concurrent client {i} failed after {stale_retries} stale retries: {stderr}"
            );
            assert!(
                !stderr.contains("Could not set lock on file"),
                "concurrent client {i} hit the lbug lock: {stderr}"
            );
            assert!(
                !stderr.contains("index.lock"),
                "concurrent client {i} hit the git index lock: {stderr}"
            );
            assert!(
                !stderr.contains("specs.lock"),
                "concurrent client {i} hit the specs.lock flock: {stderr}"
            );
        }

        // One elected session served every client: one `/tmp` socket, every
        // node file landed, and exactly one commit per write.
        assert_eq!(
            session_sockets(&wt_apg).len(),
            1,
            "concurrent first callers must share one elected session"
        );
        assert!(live_session_attached(&wt_apg));
        for i in 0..N {
            let name = format!("c{i}");
            assert!(
                global_constraint_file(&wt_apg, &name).exists(),
                "concurrent client {i}'s durable write must land its node file"
            );
            assert_eq!(
                query_value(
                    &wt,
                    &format!(
                        "MATCH (n:Constraint {{fqn: 'global.constraint.{name}'}}) RETURN count(n)"
                    )
                ),
                "1",
                "concurrent client {i}'s write is queryable through the shared session"
            );
        }
        assert_eq!(
            apg::testutil::commit_count(&wt),
            before + N,
            "each concurrent durable write lands exactly one commit"
        );

        close_live_session(&wt_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs locks); run via cargo test-e2e"]
    fn forced_scan_closes_the_live_session_and_drains_the_pending_write_first() {
        let (wt_apg, repo, wt) = scanned_session_fixture("force-scan");
        let file = global_constraint_file(&wt_apg, "force");
        let before = apg::testutil::commit_count(&wt);
        apg_ok(&wt, &["node", "add", "global", "constraint", "force"]);
        assert!(live_session_attached(&wt_apg));
        assert!(!file.exists());
        assert_eq!(apg::testutil::commit_count(&wt), before);

        // scan --force closes the worktree's live session under session.lock,
        // draining its pending durable write, then rebuilds; the scan leaves
        // no session running afterwards.
        apg_ok(&wt, &["scan", "--force", "."]);
        assert!(
            !live_session_attached(&wt_apg),
            "scan --force must close the live session and leave none running"
        );
        assert!(
            session_sockets(&wt_apg).is_empty(),
            "the closed session's socket is gone"
        );
        assert!(
            file.exists(),
            "the close before the force rebuild drained the pending write's node file"
        );
        assert_eq!(
            apg::testutil::commit_count(&wt),
            before + 1,
            "the close before the force rebuild committed the pending write once"
        );

        // The first database call after the scan lazily starts a fresh session
        // and reads the rebuilt graph.
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.force'}) RETURN count(n)"
            ),
            "1"
        );
        assert!(live_session_attached(&wt_apg));
        close_live_session(&wt_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/spawned apg/db.lbug); run via cargo test-e2e"]
    fn project_merge_closes_main_session_before_rebuild_and_branch_session_before_removal() {
        let repo = seeded_repo("merge", &["foo"]);
        let main_apg = repo.apg_root();
        let wt = apg::project_cmd::project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(apg::specs::LAYOUT);

        // The branch's change-set: a durable node write that keeps the branch
        // graph fresh for its head, and the live session that serves it.
        apg_ok(
            &wt,
            &[
                "node",
                "add",
                "global",
                "constraint",
                "merge-delta",
                "--durable",
            ],
        );
        assert!(
            live_session_attached(&wt_apg),
            "the durable branch write lazily started the branch session"
        );
        write_minimal_plan(&wt_apg, "foo");
        apg::testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        // A live main session the merge must close before its main rebuild.
        apg_ok(&repo.root, &["query", "RETURN 1 AS ok"]);
        assert!(
            live_session_attached(&main_apg),
            "the main session is live before the merge"
        );

        let (branch_main_root, branch_project_id) = socket_identity(&wt_apg);
        let seam_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seam_main = main_apg.clone();
        let seam_counter = std::sync::Arc::clone(&seam_calls);
        let seam = move |dir: &Path| -> anyhow::Result<()> {
            assert!(
                !live_session_attached(&seam_main),
                "project merge must close main's live session before the main rebuild"
            );
            seam_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            apg::testutil::scan_checkout_locked(dir)
        };
        let seam_ref: &dyn Fn(&Path) -> anyhow::Result<()> = &seam;
        // Hold the process-wide cwd lock across the in-process merge, whose
        // hermetic rebuild seam runs `scan_checkout_locked`.
        let _cwd = apg::testutil::CWD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        apg::project_cmd::project_merge_at(&main_apg, "foo", Some(seam_ref)).unwrap();

        assert_eq!(
            seam_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the main rebuild ran once"
        );
        // The branch worktree (and with it the branch session) is removed.
        assert!(!wt.exists(), "the merged project's worktree is removed");
        assert!(
            apg::session::socket::discover(&branch_main_root, &branch_project_id).is_none(),
            "project merge must close the branch session before removing its worktree"
        );
        assert!(
            sockets_for(&branch_main_root, &branch_project_id).is_empty(),
            "the closed branch session's socket is gone"
        );
        // The merged spec node reached main's rebuilt graph (the post-rebuild
        // validation span leaves a fresh main session serving it).
        assert_eq!(
            query_value(
                &repo.root,
                "MATCH (n:Constraint {fqn: 'global.constraint.merge-delta'}) RETURN count(n)"
            ),
            "1"
        );
        // Close the live main session through the session wire and require
        // its `ok` reply to reach the client: the closing session delivers
        // the response before EOF, never exhausting the client retry with
        // `session closed before the response completed`.
        assert!(
            live_session_attached(&main_apg),
            "the post-rebuild validation span leaves a live main session to close"
        );
        let close = apg::session::protocol::Request {
            operation: "close".to_string(),
            args: serde_json::Value::Null,
            caller: serde_json::Value::Null,
            durable: false,
        };
        let responses = apg::session::request(&main_apg, &close).unwrap_or_else(|e| {
            let message = format!("{e:#}");
            assert!(
                !message.contains("session closed before the response completed"),
                "the closing main session must deliver its close `ok` before EOF, never exhaust the client retry: {message}"
            );
            panic!("close request to the closing main session failed: {message}");
        });
        assert!(
            responses.iter().any(|r| r.status == "ok"),
            "the closing main session must answer the close request with `ok`: {responses:?}"
        );
        wait_for_idle_close(&main_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/rebuild/spawned apg); run via cargo test-e2e"]
    fn project_sync_closes_the_branch_session_before_rebuilding() {
        let repo = seeded_repo("sync", &["foo"]);
        let main_apg = repo.apg_root();
        let wt = apg::project_cmd::project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(apg::specs::LAYOUT);
        write_minimal_plan(&wt_apg, "foo");
        apg::testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        // Branch ahead by one commit, main ahead by one commit: the branch is
        // behind, so the sync rebases it, rebuilds and re-verifies it.
        std::fs::write(wt.join("branch-only.txt"), "branch change\n").unwrap();
        apg::testutil::wt_commit(&wt, &["branch-only.txt"], "branch-only change");
        std::fs::write(repo.root.join("main-only.txt"), "main change\n").unwrap();
        apg::testutil::wt_commit(&repo.root, &["main-only.txt"], "main-only change");
        let main_head = repo.head_sha();

        // A live branch session before the sync.
        apg_ok(&wt, &["query", "RETURN 1 AS ok"]);
        let before = session_sockets(&wt_apg);
        assert_eq!(
            before.len(),
            1,
            "the branch session is live before the sync"
        );

        let out = apg_ok(&repo.root, &["project", "sync", "foo"]);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("synced with the default branch"),
            "sync must report the rebased branch: {}",
            String::from_utf8_lossy(&out.stdout)
        );

        // The pre-sync session is closed before the branch rebuild; the verify
        // span lazily starts a fresh branch session afterwards, so the live
        // socket is a new one (never the pre-sync session).
        let after = session_sockets(&wt_apg);
        assert!(
            !after.is_empty(),
            "the sync's verify span leaves a fresh branch session"
        );
        assert!(
            after.iter().all(|path| !before.contains(path)),
            "the pre-sync branch session must be closed before the rebuild (before {before:?}, after {after:?})"
        );
        assert!(
            !apg::git::is_stale(&wt_apg),
            "the sync must leave the branch graph fresh for the rebased head"
        );
        assert_eq!(
            repo.head_sha(),
            main_head,
            "sync must never move the default branch"
        );

        close_live_session(&wt_apg, Duration::from_secs(10));
        close_live_session(&main_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/spawned apg/db.lbug); run via cargo test-e2e"]
    fn project_delete_closes_the_live_session_while_project_start_leaves_the_new_worktree_session_free()
     {
        let repo = seeded_repo("lifecycle", &["foo", "bar"]);
        let main_apg = repo.apg_root();

        // `apg project start` seeds the new worktree's db with no session: the
        // new worktree stays session-free until its first database call.
        let wt = apg::project_cmd::project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(apg::specs::LAYOUT);
        assert!(
            !live_session_attached(&wt_apg),
            "project start leaves the new worktree session-free"
        );
        assert!(
            session_sockets(&wt_apg).is_empty(),
            "no session socket is bound for the fresh worktree"
        );

        // The first database call lazily starts the worktree's session.
        apg_ok(&wt, &["query", "RETURN 1 AS ok"]);
        assert!(
            live_session_attached(&wt_apg),
            "the first database call lazily starts the worktree session"
        );
        let (foo_main_root, foo_project_id) = socket_identity(&wt_apg);
        assert_eq!(sockets_for(&foo_main_root, &foo_project_id).len(), 1);

        // project delete closes the worktree's live session before removing it.
        apg_ok(&repo.root, &["project", "delete", "foo"]);
        assert!(!wt.exists(), "project delete removes the worktree");
        assert!(
            sockets_for(&foo_main_root, &foo_project_id).is_empty(),
            "project delete closes the worktree's live session"
        );
        assert!(
            apg::session::socket::discover(&foo_main_root, &foo_project_id).is_none(),
            "the deleted project's session is not discoverable"
        );

        // Refresh main's hermetic graph for the self-heal commits the first
        // start made on the default branch, then start the next project.
        apg::testutil::scan_checkout(&repo.root).unwrap();
        let bar = apg::project_cmd::project_start_at(&repo.apg_root(), "bar").unwrap();
        let bar_apg = bar.join(apg::specs::LAYOUT);
        assert!(bar.is_dir());
        assert!(
            !live_session_attached(&bar_apg),
            "project start leaves the new worktree session-free"
        );
        assert!(
            session_sockets(&bar_apg).is_empty(),
            "no session socket is bound for the fresh worktree"
        );
        assert!(
            sockets_for(&foo_main_root, &foo_project_id).is_empty(),
            "the deleted project's session stays closed"
        );

        close_live_session(&main_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/fs locks); run via cargo test-e2e"]
    fn delete_succeeds_through_a_symlinked_layout_root() {
        let (wt_apg, repo, wt) = scanned_session_fixture("symlink-delete");
        let file = global_constraint_file(&wt_apg, "doomed");
        let before = apg::testutil::commit_count(&wt);

        // Seed a node through the canonical layout root and drain its durable
        // step so the node file and graph row exist before the delete.
        apg_ok(
            &wt,
            &["node", "add", "global", "constraint", "doomed", "--durable"],
        );
        assert!(
            file.exists(),
            "the seeded node file lands under the canonical layout root"
        );
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.doomed'}) RETURN count(n)"
            ),
            "1"
        );

        // An alias spelling of the layout root: a symlink under the ignored
        // `.worktrees/` directory that a caller computes its delete path
        // under, while the session's root stays canonical.
        let alias_root = repo.root.join("apg/.worktrees/alias-layout");
        std::os::unix::fs::symlink(&wt_apg, &alias_root).unwrap();
        let alias_delete = apg::layers::node_file_path(
            &alias_root,
            apg::layers::Layer::Global,
            "constraint",
            "doomed",
        );

        // A session-routed durable delete under the alias spelling: the
        // session normalises the client delete path against its canonical
        // layout root, accepts the change, removes the node file durably and
        // drops the graph row.
        let request = apg::session::protocol::Request {
            operation: "write".to_string(),
            args: serde_json::json!({ "writes": [], "deletes": [alias_delete] }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        let responses = apg::session::request(&wt_apg, &request).unwrap();
        assert!(
            responses.iter().all(|r| r.status != "error")
                && responses.iter().any(|r| r.status == "ok"),
            "the alias-spelled delete must be accepted: {responses:?}"
        );
        assert!(
            !file.exists(),
            "the durable delete under the alias spelling removes the node file"
        );
        assert_eq!(
            apg::testutil::commit_count(&wt),
            before + 2,
            "the seeded add and the alias-spelled delete each land one commit"
        );
        assert_eq!(
            query_value(
                &wt,
                "MATCH (n:Constraint {fqn: 'global.constraint.doomed'}) RETURN count(n)"
            ),
            "0",
            "the alias-spelled delete drops the node's graph row"
        );

        close_live_session(&wt_apg, Duration::from_secs(10));
        apg::testutil::remove(&repo);
    }
}
