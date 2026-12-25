//! e2e tier -- real I/O: both tests spawn the candidate `apg` binary, create
//! scratch repos and inspect `apg/layers/**` and `db.lbug` on disk. Each is
//! `#[ignore]`d, so a plain `cargo test` never runs one; the only entry point is
//! the named guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
//! apg.testutil's own non-`#[test]` items (Repo, ApgCommand, spawn_apg,
//! scan_checkout, payload helpers) are the E2E HARNESS and live at module
//! level, never inside a tier. PIN: testutil's I/O harness (the git/process/db
//! fixtures) is e2e-only — it must not be used by a unit/int test; the pure
//! graph-fixture builder `located` performs no I/O and may be shared by any
//! tier.

mod common;

use apg::layers::{self, Layer};
use apg::testutil::*;
use std::path::Path;

/// Spawns one write invocation and SIGKILLs it while it waits for the
/// worktree's blocking startup lock (`apg/.trans/session.lock`) this process
/// holds through a rebuild guard (which closes any live session first). With no
/// live session the lock keeps the writer out of session discovery/spawn, so
/// this is the pre-request half of a live-session write, deterministically: the
/// invocation queued on the startup lock, and the kill lands before its request
/// reaches any session. `while_blocked` runs while the writer is still queued
/// (an independent observation of the committed state); a write that completes
/// while the lock is held is a real failure — a writer with no live session
/// must take the blocking startup lock.
fn kill_write_blocked_on_the_worktree_lock(
    wt: &Path,
    wt_apg: &Path,
    home: &Path,
    args: &[&str],
    while_blocked: impl FnOnce(),
) {
    let held = apg::session::RebuildGuard::acquire(wt_apg).unwrap();
    let mut child = ApgCommand::new(args)
        .cwd(wt)
        .env("HOME", home.to_str().unwrap())
        .spawn();
    let started = std::time::Instant::now();
    loop {
        match child.try_wait().unwrap() {
            Some(status) => panic!(
                "the write completed while the worktree startup lock was held ({status}) — a \
                 writer with no live session must take the blocking startup lock"
            ),
            None if started.elapsed() >= std::time::Duration::from_millis(500) => break,
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    while_blocked();
    let pid = child.id() as i32;
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "the writer was killed, not completed"
    );
    drop(held);
}

/// Whether the worktree's live session is discoverable (its `/tmp` socket
/// exists and accepts a connection). A connection is opened and dropped
/// immediately; the server ends that empty stream at EOF.
fn live_session_attached(apg_root: &Path) -> bool {
    let identity = apg::git::repo_identity(apg_root).unwrap();
    let project_id = apg::session::project_id(&identity).unwrap();
    apg::session::socket::discover(&identity.main_root, &project_id).is_some()
}

/// Registers the fixture checkout's built-in `main` row and its `foo` worktree
/// row — the entries `apg project start` writes, which the raw git2
/// [`Repo::start_project`] never writes and [`issue_plan_stamps`]'s `load_store`
/// → `project_apg_root` resolution refuses without.
fn register_fixture_projects(repo: &Repo, project: &str) {
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut main = apg::registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
    main.branch = Some("main".to_string());
    registry.put(&main).unwrap();
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).unwrap();
}

mod e2e {
    use super::*;

    /// The live-session read/write contract at the testutil level.
    ///
    /// Every database access goes through the worktree's one lazily-started,
    /// long-lived session process (`apg session serve --worktree <path>`): the
    /// session holds the worktree `db.lbug` connection and its `/tmp` socket
    /// exists while it is live. A `--durable` `apg node add` sends one `write`
    /// request to that session: the session applies the change to its held
    /// connection at once (immediately queryable) and its durable step writes
    /// the node file, makes exactly one commit and refreshes the Scan row before
    /// the reply. There is no save step or pending set for the caller, so a
    /// SIGKILL can only ever lose an uncommitted attempt:
    ///
    /// (1) A COMPLETED durable write loses nothing. The command that returns has
    ///     its node file on disk, exactly one commit and the session's held
    ///     connection serving it; a later `apg query` attaches to the same live
    ///     session, sees it and lands no commit of its own.
    /// (2) A WRITE KILLED BEFORE ITS REQUEST REACHES THE SESSION loses nothing
    ///     committed. While this test holds the blocking startup lock
    ///     (`session.lock`, through a rebuild guard after closing any live
    ///     session), a writer invocation with no live session queues on the
    ///     startup lock; killing it there leaves no node file, no commit and no
    ///     phantom projection — an unattached writer never reaches the session's
    ///     held database. The committed state stays readable through a lock-free
    ///     read-only open, and the next query lazily starts a session that
    ///     serves exactly the last committed state.
    /// (3) The killed attempt leaves `apg/layers/**`, commits and HEAD at their
    ///     last committed state and the store pairing-consistent. The next
    ///     `--durable` write then proceeds normally, landing exactly one commit:
    ///     the atomic-write guarantee replaces the daemon's stale-socket
    ///     reclaim, which has no live-session counterpart.
    #[test]
    #[ignore = "e2e tier: real I/O (spawned apg/scratch repo/db.lbug); run via cargo test-e2e"]
    fn killed_write_loses_nothing_committed_and_leaves_no_phantom_projection() {
        let (repo, wt, wt_apg) = project_with_db("session-crash");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let head_sha = |dir: &std::path::Path| {
            git2::Repository::open(dir)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string()
        };

        // --- (1) COMPLETED WRITE: durable on return. -------------------------
        let before_commits = commit_count(&wt);
        let saved_add =
            ApgCommand::new(&["node", "add", "global", "constraint", "saved", "--durable"])
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
        assert!(
            saved_add.status.success(),
            "{}",
            String::from_utf8_lossy(&saved_add.stderr)
        );
        // The `--durable` session write completed its durable step: the node
        // file is on disk, its one commit landed and the session's held
        // connection serves it.
        let saved_file = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "saved");
        assert!(
            saved_file.exists(),
            "the durable session write must write its node file"
        );
        let saved_commits = commit_count(&wt);
        let saved_head = head_sha(&wt);
        assert_eq!(
            saved_commits,
            before_commits + 1,
            "the durable session write must land exactly one commit"
        );
        let saved_bytes = std::fs::read(&saved_file).unwrap();

        // A SEPARATE `apg query` invocation attaches to the live session and
        // sees the projection as soon as its command returns; commits/HEAD/node
        // file stay put: a query has no durability point of its own and leaves
        // no state behind.
        let q_saved = spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.saved'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            q_saved.status.success(),
            "{}",
            String::from_utf8_lossy(&q_saved.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&q_saved.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the durable session write must be queryable as soon as its command returns"
        );
        assert_eq!(
            commit_count(&wt),
            saved_commits,
            "a query invocation must make no commit"
        );
        assert_eq!(
            head_sha(&wt),
            saved_head,
            "a query invocation must not move HEAD"
        );
        assert_eq!(
            std::fs::read(&saved_file).unwrap(),
            saved_bytes,
            "a query invocation must leave the node file byte-identical"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        // --- (2) WRITE KILLED BEFORE ITS REQUEST REACHES THE SESSION: loses
        // nothing committed. ---------------------------------------------------
        // Baseline for the durable-state assertions: commits, HEAD, and the
        // whole on-disk node-file store (exactly the COMPLETED run above).
        let before_commits = commit_count(&wt);
        let before_head = head_sha(&wt);
        let before_store = layers::read_existing_nodes(&wt_apg).unwrap();

        // The helper's rebuild guard closes the live session and holds the
        // blocking startup lock (`session.lock`), so the spawned writer queues
        // on the lock with no session to reach. While it waits, a lock-free
        // read-only open already serves the last committed state; the SIGKILL
        // then lands before its request reaches any session, so there is no
        // buffer whose phantom projection could survive it.
        kill_write_blocked_on_the_worktree_lock(
            &wt,
            &wt_apg,
            &home,
            &["node", "add", "global", "constraint", "survivor"],
            || {
                let db = apg::artifacts::ArtifactDb::open_read_only(&wt_apg).unwrap();
                assert!(
                    db.has_node("global.constraint.saved"),
                    "the committed state must be readable while the writer waits"
                );
                assert!(
                    !db.has_node("global.constraint.survivor"),
                    "a read while the writer waits must see only the committed state"
                );
                assert_eq!(
                    commit_count(&wt),
                    before_commits,
                    "the waiting writer must not have created a commit"
                );
            },
        );

        // Nothing partial: no node file, no commit, HEAD put, store untouched
        // and still pairing cleanly.
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Global, "constraint", "survivor").exists(),
            "a killed pre-commit write must not write a node file"
        );
        layers::check_edge_pairing(&layers::read_existing_nodes(&wt_apg).unwrap()).unwrap();
        assert_eq!(
            layers::read_existing_nodes(&wt_apg).unwrap(),
            before_store,
            "the killed write must leave apg/layers/** at its last committed state"
        );
        assert_eq!(
            commit_count(&wt),
            before_commits,
            "a killed write must not create a commit"
        );
        assert_eq!(
            head_sha(&wt),
            before_head,
            "a killed write must not move HEAD"
        );

        // The next read opens exactly the last committed state, never a phantom.
        let q = spawn_apg(
            &["query", "MATCH (n:Constraint) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q.status.success(),
            "the next read failed: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        let stdout = String::from_utf8_lossy(&q.stdout);
        let rows: Vec<&str> = stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            rows,
            vec!["n.fqn", "global.constraint.saved"],
            "the next read must open the last committed state"
        );
        assert!(
            !stdout.contains("survivor"),
            "the next read must never serve a phantom projection"
        );

        // The live session's held connection (read through a lock-free
        // read-only open) carries only the committed node — the killed writer
        // never reached it, so there is no phantom projection.
        {
            let db = apg::artifacts::ArtifactDb::open_read_only(&wt_apg).unwrap();
            assert!(
                db.has_node("global.constraint.saved"),
                "the index must carry the last committed node"
            );
            assert!(
                !db.has_node("global.constraint.survivor"),
                "the index must not carry the killed write's phantom projection"
            );
        }

        // --- (3) ATOMIC WRITE AFTER THE CRASH: one commit, one projection. ---
        let after = ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "after-crash",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            after.status.success(),
            "{}",
            String::from_utf8_lossy(&after.stderr)
        );
        assert!(
            layers::node_file_path(&wt_apg, Layer::Global, "constraint", "after-crash").exists(),
            "the next write must write its node file"
        );
        assert_eq!(
            commit_count(&wt),
            before_commits + 1,
            "the next write must land exactly one commit"
        );
        assert_ne!(
            head_sha(&wt),
            before_head,
            "the next write must create a commit"
        );

        let q_after = spawn_apg(
            &["query", "MATCH (n:Constraint) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q_after.status.success(),
            "{}",
            String::from_utf8_lossy(&q_after.stderr)
        );
        let stdout = String::from_utf8_lossy(&q_after.stdout);
        let rows: Vec<&str> = stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            rows,
            vec![
                "n.fqn",
                "global.constraint.after-crash",
                "global.constraint.saved"
            ],
            "the next write must project onto the committed state"
        );
        assert!(
            !stdout.contains("survivor"),
            "the killed write must never resurface"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        remove(&repo);
    }

    /// Every write in the burst is a `--durable` session write: the session
    /// applies the validated change to its held database at once (immediately
    /// queryable) and its durable step writes the node file(s), lands exactly
    /// ONE commit and refreshes the Scan row before the command returns; the
    /// durable store is never a half-written intermediate between mutations, and
    /// a writer killed before its request reaches the session loses nothing
    /// committed:
    ///
    /// (a) two node adds and five edge adds each land exactly ONE commit, with
    ///     their node files written: there is no buffer, so the daemon's "no
    ///     partial file and no commit BEFORE save" case cannot exist;
    /// (b) every committed node file parses with its identity, the store still
    ///     pairs, and BOTH halves of the routed edge are present — the burst
    ///     deliberately writes a node AND an edge (both endpoint files), so a
    ///     crash between the two halves of the edge would be caught here;
    /// (c) a writer killed while queued on the blocking startup lock (no live
    ///     session) leaves no partial file, no commit and no HEAD move — the
    ///     store is exactly its last committed state;
    /// (d) the committed state is readable through a lock-free read-only open,
    ///     and the live session's held connection carries the committed nodes,
    ///     never the killed write's phantom projection;
    /// (e) the next query opens the last committed state through the live
    ///     session, and the next `--durable` write then lands exactly one
    ///     commit: the atomic-write guarantee replaces the daemon's
    ///     stale-socket reclaim, which has no live-session counterpart.
    #[test]
    #[ignore = "e2e tier: real I/O (spawned apg/scratch repo/db.lbug); run via cargo test-e2e"]
    fn acceptance_crash_durability_no_partial_files_no_db_holder_and_last_committed_state() {
        let (repo, wt, wt_apg) = project_with_db("accept-crash");
        // The predecessor issuance resolves its project through the main
        // checkout's registry, which this raw git2 fixture never writes.
        register_fixture_projects(&repo, "foo");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let head_sha = |dir: &std::path::Path| {
            git2::Repository::open(dir)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string()
        };

        // Every mutation in this scenario is a durable session write: the session
        // applies it to its held connection and its durable step (node files +
        // exactly one commit) completes before the command returns.
        let run = |args: &[&str]| -> std::process::Output {
            let mut durable: Vec<&str> = args.to_vec();
            durable.push("--durable");
            ApgCommand::new(&durable)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // --- (a) One durable session write per mutation: exactly one commit
        // each. Two node adds and the edge between them, plus the minimal
        // whole-model-valid spine (SPEC §8.1/§3.4): a Stakeholder `requires` a
        // Requirement that a leaf Group's Service is `driven-by`, and that
        // Service is `realises`'d by a Component that `is-role`s a Role.
        let mut expected_commits = commit_count(&wt);
        for node in [
            &["node", "add", "requirements", "stakeholder", "crash-a"][..],
            &["node", "add", "requirements", "requirement", "crash-b"][..],
            &["node", "add", "domain", "group", "g"][..],
            &["node", "add", "domain", "service", "svc"][..],
            &["node", "add", "solution", "component", "cmp"][..],
            &[
                "node",
                "add",
                "solution",
                "role",
                "r",
                "--property",
                "applies-to=component",
            ][..],
        ] {
            // The write gate needs the touched layer's predecessor review
            // current; every earlier write in this burst stales the name the
            // next one needs, so the issuance runs immediately ahead of each
            // gated write. It appends to the transient `apg/.trans/stamp.redb`
            // alone, so the write still lands exactly one commit.
            issue_plan_stamps(&wt_apg, "foo").unwrap();
            let out = run(node);
            assert!(
                out.status.success(),
                "{node:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            expected_commits += 1;
            assert_eq!(
                commit_count(&wt),
                expected_commits,
                "{node:?} must land exactly one commit"
            );
        }
        for edge in [
            &[
                "edge",
                "add",
                "requires",
                "requirements.stakeholder.crash-a",
                "requirements.requirement.crash-b",
            ][..],
            &[
                "edge",
                "add",
                "contains",
                "domain.group.g",
                "domain.service.svc",
            ][..],
            &[
                "edge",
                "add",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.crash-b",
            ][..],
            &[
                "edge",
                "add",
                "realises",
                "solution.component.cmp",
                "domain.service.svc",
            ][..],
            &[
                "edge",
                "add",
                "is-role",
                "solution.component.cmp",
                "solution.role.r",
            ][..],
        ] {
            // Each edge add writes both endpoint files, so its touched layers'
            // predecessors must be current too — re-issued immediately ahead of
            // every add, since the previous one staled a name.
            issue_plan_stamps(&wt_apg, "foo").unwrap();
            let out = run(edge);
            assert!(
                out.status.success(),
                "{edge:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            expected_commits += 1;
            assert_eq!(
                commit_count(&wt),
                expected_commits,
                "{edge:?} must land exactly one commit"
            );
        }

        // --- (b) The whole burst is durable and complete. --------------------
        for (node_type, name) in [("stakeholder", "crash-a"), ("requirement", "crash-b")] {
            let nf = layers::read_node_file(&wt_apg, Layer::Requirements, node_type, name).unwrap();
            assert_eq!(nf.name, name, "node file {name} must be complete");
        }
        let all = layers::read_existing_nodes(&wt_apg).unwrap();
        layers::check_edge_pairing(&all).unwrap();
        let a =
            layers::read_node_file(&wt_apg, Layer::Requirements, "stakeholder", "crash-a").unwrap();
        assert!(
            a.out
                .iter()
                .any(|oe| oe.kind == "requires" && oe.target == "requirements.requirement.crash-b"),
            "the source out-half must be present and complete"
        );
        let b =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "crash-b").unwrap();
        assert!(
            b.in_edges
                .iter()
                .any(|ie| ie.kind == "requires" && ie.source == "requirements.stakeholder.crash-a"),
            "the target in-half must be present and match the out-half"
        );

        // --- (c) A writer killed before its request reaches the session loses
        // nothing committed. ---------------------------------------------------
        let before_commits = commit_count(&wt);
        let before_head = head_sha(&wt);
        let before_store = layers::read_existing_nodes(&wt_apg).unwrap();

        kill_write_blocked_on_the_worktree_lock(
            &wt,
            &wt_apg,
            &home,
            &["node", "add", "global", "constraint", "crash-killed"],
            || {},
        );

        // No half-written node file, no commit, no HEAD move: the durable store
        // is exactly its last committed state and still pairs.
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Global, "constraint", "crash-killed").exists(),
            "the killed writer left a durable node file it should not have"
        );
        assert_eq!(
            layers::read_existing_nodes(&wt_apg).unwrap(),
            before_store,
            "the killed write must leave apg/layers/** at its last committed state"
        );
        layers::check_edge_pairing(&layers::read_existing_nodes(&wt_apg).unwrap()).unwrap();
        assert_eq!(
            commit_count(&wt),
            before_commits,
            "a killed write must not create a commit"
        );
        assert_eq!(
            head_sha(&wt),
            before_head,
            "a killed write must not move HEAD"
        );

        // --- (d) The committed state is readable through a lock-free read-only
        // open; no phantom projection. ----------------------------------------
        {
            let db = apg::artifacts::ArtifactDb::open_read_only(&wt_apg).unwrap();
            assert!(db.has_node("requirements.stakeholder.crash-a"));
            assert!(db.has_node("requirements.requirement.crash-b"));
            assert!(db.has_node("domain.service.svc"));
            assert!(
                !db.has_node("global.constraint.crash-killed"),
                "the killed write must leave no phantom projection"
            );
        }

        // --- (e) The next query opens the last committed state through the live
        // session; the next durable write is atomic on its own. ---------------
        let q = spawn_apg(
            &["query", "MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q.status.success(),
            "the next read failed: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        let stdout = String::from_utf8_lossy(&q.stdout);
        let rows: Vec<&str> = stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            rows,
            vec!["n.fqn", "requirements.requirement.crash-b"],
            "the next read must open the last committed state"
        );
        assert!(
            !stdout.contains("crash-killed"),
            "the killed write must never be served"
        );

        let next = run(&["node", "add", "global", "constraint", "crash-next"]);
        assert!(
            next.status.success(),
            "{}",
            String::from_utf8_lossy(&next.stderr)
        );
        assert!(
            layers::node_file_path(&wt_apg, Layer::Global, "constraint", "crash-next").exists(),
            "the next write must write its node file"
        );
        assert_eq!(
            commit_count(&wt),
            before_commits + 1,
            "the next write must land exactly one commit"
        );
        assert_ne!(
            head_sha(&wt),
            before_head,
            "the next write must create a commit"
        );

        // The worktree's live session stays live and discoverable.
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        remove(&repo);
    }

    /// The runtime checkout resolver answers with the invoking checkout's own
    /// root, not a root derived from the test binary's location: a test binary
    /// reused from a shared target dir still resolves the checkout its test
    /// process runs in, so every e2e gate scenario reads its own checkout's
    /// manifest, sources and guides.
    ///
    /// The child branch re-runs this same test binary from a scratch root
    /// carrying `Cargo.toml` + `src/testutil.rs`, so a compile-time-root
    /// regression fails even when the binary lives inside the invoking checkout.
    #[test]
    #[ignore = "e2e tier: real I/O (filesystem walk of the invoking checkout); run via cargo test-e2e"]
    fn invoking_checkout_root_resolves_the_running_checkout() {
        if std::env::var("APG_INVOKING_ROOT_CHILD").as_deref() == Ok("1") {
            println!("RESOLVED_ROOT={}", invoking_checkout_root().display());
            return;
        }
        let root = invoking_checkout_root();
        let cwd = std::env::current_dir()
            .expect("current_dir")
            .canonicalize()
            .unwrap();
        let root_canon = root.canonicalize().unwrap();
        assert_eq!(
            root_canon,
            cwd.ancestors()
                .find(|d| d.join("Cargo.toml").is_file() && d.join("src/testutil.rs").is_file())
                .expect("the invoking checkout has a root crate"),
            "the resolver must return the root crate the invoking working directory walks up to"
        );
        assert!(
            root.join("src/testutil.rs").is_file(),
            "the resolved root {} must be the crate's own checkout",
            root.display()
        );
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(
            manifest.contains("[package]") && manifest.contains("name = \"apg\""),
            "the resolved root's Cargo.toml must be the apg package manifest"
        );
        // The resolver follows the invoking working directory, never the
        // binary: a test binary reused from another checkout's target dir has
        // its own walk-up root, and it must not be the one returned.
        let exe = std::env::current_exe().unwrap();
        if !exe.starts_with(&root_canon) {
            let exe_root = exe
                .ancestors()
                .find(|d| d.join("Cargo.toml").is_file() && d.join("src/testutil.rs").is_file())
                .map(|d| d.canonicalize().unwrap());
            assert_ne!(
                exe_root.as_deref(),
                Some(root_canon.as_path()),
                "the resolver must not derive the root from the test binary's location"
            );
        }
        // Exercise the resolver from a cwd that is not the checkout: spawn this
        // test binary itself in a scratch root, so the answer must follow cwd
        // even when the binary lives inside the invoking checkout's target dir.
        let scratch = std::env::temp_dir().join(format!(
            "apg-invoking-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join("src")).unwrap();
        std::fs::write(
            scratch.join("Cargo.toml"),
            "[package]\nname = \"scratch\"\n",
        )
        .unwrap();
        std::fs::write(scratch.join("src/testutil.rs"), "// scratch-root marker\n").unwrap();
        let scratch_root = scratch.canonicalize().unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(&exe)
            .args([
                "e2e::invoking_checkout_root_resolves_the_running_checkout",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .current_dir(&scratch_root)
            .env("APG_INVOKING_ROOT_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child resolver run from scratch root failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let resolved = stdout
            .lines()
            .find_map(|line| line.strip_prefix("RESOLVED_ROOT="))
            .unwrap_or_else(|| panic!("child printed no RESOLVED_ROOT line:\n{stdout}"))
            .to_string();
        let resolved_canon = Path::new(&resolved).canonicalize().unwrap_or_else(|e| {
            panic!("child resolved {resolved}, which cannot be canonicalized: {e}")
        });
        let _ = std::fs::remove_dir_all(&scratch);
        assert_eq!(
            resolved_canon, scratch_root,
            "the resolver must follow the invoking working directory, not a compile-time or binary-derived root"
        );
        assert_ne!(
            resolved_canon, root_canon,
            "a scratch-root invocation must not resolve to the checkout root"
        );
    }
}
