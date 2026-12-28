mod common;

use apg::artifacts::ArtifactDb;
use apg::layers::{self, Layer, NodeFile, OutEdge, fqn};
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo, spawn_apg};
use common::wt_commit;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MOD: &str = "fixture.mod";
const FILE: &str = "/abs/store.go";

/// Writes `content` to `<wt>/<rel>`, creating parent dirs.
fn wt_write(wt: &Path, rel: &str, content: &str) {
    let p = wt.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// A project context for node-file-only tests: a real git repo whose
/// worktree `foo` on branch `foo` hosts the durable `apg/layers` store, but
/// with NO seed code and NO scan — so no `db.lbug`/code graph and no
/// process-wide `CWD_LOCK` hold. The session write path requires the
/// database (it refuses without one), so this fixture deliberately creates
/// none: a caller that needs the validated `write_project` writer must seed a
/// database first (e.g. [`testutil::touch_db`]). Returns
/// `(wt_apg_root, repo, wt_root)`.
fn node_store_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("nodecmd-{tag}"));
    let wt = repo.start_project("foo");
    let wt_apg = wt.join(specs::LAYOUT);
    register_fixture_project(&repo);
    (wt_apg, repo, wt)
}

/// A real project context (R3/R4): a git repo whose worktree `foo` on
/// branch `foo` carries a real `apg/.trans/db.lbug` code graph built by
/// the hermetic scan fixture — the context every `apg node`/`apg edge`
/// mutation runs in. Returns `(wt_apg_root, repo, wt_root)`.
fn mutation_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let (wt_apg, repo, wt) = node_store_fixture(tag);
    wt_write(
        &wt,
        "code/seed.scan.jsonl",
        &testutil::code_payload(MOD, FILE, &["Store"]),
    );
    wt_commit(&wt, &["code/seed.scan.jsonl"], "seed code");
    testutil::scan_checkout(&wt).unwrap();
    (wt_apg, repo, wt)
}

/// Registers the fixture checkout's built-in `main` row and its `foo` worktree
/// row — the entries `apg project start` writes, which the raw git2
/// [`Repo::start_project`] never writes and [`testutil::issue_plan_stamps`]'s
/// `load_store` → `project_apg_root` resolution refuses without.
fn register_fixture_project(repo: &Repo) {
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut main = apg::registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
    main.branch = Some("main".to_string());
    registry.put(&main).unwrap();
    let worktree = repo.project_worktree_dir("foo");
    let mut entry = apg::registry::RegistryEntry::new("foo", worktree);
    entry.branch = Some("foo".to_string());
    registry.put(&entry).unwrap();
}

/// A bare node file with no edges — the exact shape `apg node add`
/// builds.
fn node(layer: &str, node_type: &str, name: &str) -> NodeFile {
    NodeFile {
        layer: layer.to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: String::new(),
        properties: BTreeMap::new(),
        out: Vec::new(),
        in_edges: Vec::new(),
    }
}

/// Creates `hub` + `leaf-0..n` requirement nodes in a single durable
/// mutation. Setup only establishes the target nodes; the burst under test
/// is the edge/node work, so the N+1 endpoint writes happen once here while
/// the burst's N `apg edge add` invocations queue on the live session.
///
/// A `requirements.stakeholder.owner` requiring `hub` roots the hub, and (via
/// the burst's `contains hub -> leaf-i` edges) every leaf — so the seeded store
/// is whole-model-valid (SPEC §8.1).
fn setup_hub_and_leaves(wt: &Path, n: usize) {
    let mut owner = node("requirements", "stakeholder", "owner");
    owner.out = vec![testutil::out_edge(
        "requires",
        "requirements.requirement.hub",
    )];
    let mut hub = node("requirements", "requirement", "hub");
    hub.in_edges = vec![
        testutil::in_edge("requires", "requirements.stakeholder.owner"),
        testutil::in_edge("driven-by", "domain.service.svc"),
    ];

    // Whole-model completion (SPEC §8.1/§3.4): one Service driven-by the hub and
    // every leaf, contained by a leaf Group and realised by a Component that
    // is-role's a Role (applies-to=component) — so the seeded store is
    // whole-model-valid at the save boundary.
    let mut svc = node("domain", "service", "svc");
    svc.out.push(testutil::out_edge(
        "driven-by",
        "requirements.requirement.hub",
    ));
    svc.in_edges
        .push(testutil::in_edge("contains", "domain.group.grp"));
    svc.in_edges
        .push(testutil::in_edge("realises", "solution.component.cmp"));

    let mut grp = node("domain", "group", "grp");
    grp.out
        .push(testutil::out_edge("contains", "domain.service.svc"));

    let mut cmp = node("solution", "component", "cmp");
    cmp.out
        .push(testutil::out_edge("realises", "domain.service.svc"));
    cmp.out
        .push(testutil::out_edge("is-role", "solution.role.rl"));

    let mut rl = node("solution", "role", "rl");
    rl.properties
        .insert("applies-to".to_string(), "component".to_string());
    rl.in_edges
        .push(testutil::in_edge("is-role", "solution.component.cmp"));

    let mut nodes = vec![owner, hub, grp, cmp, rl];
    for i in 0..n {
        let leaf_fqn = format!("requirements.requirement.leaf-{i}");
        let mut leaf = node("requirements", "requirement", &format!("leaf-{i}"));
        leaf.in_edges
            .push(testutil::in_edge("driven-by", "domain.service.svc"));
        svc.out.push(testutil::out_edge("driven-by", &leaf_fqn));
        nodes.push(leaf);
    }
    nodes.push(svc);
    // The fixture's base tree carries no parseable durable spec, so the delta is
    // fail-safe true and this requirements+domain+solution write needs all three
    // predecessors current.
    let wt_apg = wt.join(specs::LAYOUT);
    testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
    layers::write_project(&wt_apg, &nodes, &[]).unwrap();
    drain_session_durable(&wt_apg);
}

/// Starts N separate `apg edge add --durable hub -> leaf-i` processes
/// back-to-back, waits for all, and returns the `(child-index, stderr)` of
/// every failure.
///
/// Each child sends one `write` request with `durable: true` to the worktree's
/// live session; the session applies it to its held connection and runs its
/// durable step (node-file serialisation and exactly one commit) in queue
/// order before replying. A non-empty result therefore means a writer failed
/// to queue — the contract-violating case the burst tests assert against.
///
/// The client-side read-modify-write and the pre-write freshness snapshot are
/// not atomic with the session's write queue: a concurrent writer landing
/// between a child's `nodes` read and its `write` request can conservatively
/// refuse `graph is stale` or the superseded-base pairing check (`has no
/// matching out edge`). Each child retries only those conservative refusals
/// over the fresh applied base (never a lock error); the final state must
/// still carry every edge in exactly N commits.
fn run_edge_burst(wt: &Path, home: &Path, n: usize) -> Vec<(usize, String)> {
    std::fs::create_dir_all(home).unwrap();
    let mut children = Vec::with_capacity(n);
    for i in 0..n {
        let to = format!("requirements.requirement.leaf-{i}");
        let child = testutil::ApgCommand::new(&[
            "edge",
            "add",
            "contains",
            "requirements.requirement.hub",
            to.as_str(),
            "--durable",
        ])
        .cwd(wt)
        .env("HOME", home.to_str().unwrap())
        .spawn();
        children.push((i, child));
    }
    let mut failures = Vec::new();
    for (i, child) in children {
        let mut out = child.wait_with_output().unwrap();
        let mut stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let mut retries = 0;
        while !out.status.success()
            && (stderr.contains("graph is stale") || stderr.contains("has no matching out edge"))
            && retries < 20
        {
            retries += 1;
            let to = format!("requirements.requirement.leaf-{i}");
            out = testutil::ApgCommand::new(&[
                "edge",
                "add",
                "contains",
                "requirements.requirement.hub",
                to.as_str(),
                "--durable",
            ])
            .cwd(wt)
            .env("HOME", home.to_str().unwrap())
            .output();
            stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        }
        if !out.status.success() {
            eprintln!("burst[{i}] FAILED: {stderr}");
            failures.push((i, stderr));
        }
    }
    failures
}

/// The shared hub's out-edge count in the durable node-file store.
fn hub_out_edges(wt_apg: &Path) -> usize {
    layers::read_node_file(wt_apg, Layer::Requirements, "requirement", "hub")
        .unwrap()
        .out
        .len()
}

/// The complete `Constraint` FQN set, in a deterministic order, read through a
/// **real** `apg query` child with an isolated HOME — a handle-free query
/// request to the worktree's live session.
///
/// Asserts the query exits 0 and printed its CSV header. Returns the observed
/// identities from the session's held connection (never a partial row set).
fn read_constraints(wt: &Path, home: &Path) -> Vec<String> {
    let out =
        testutil::ApgCommand::new(&["query", "MATCH (n:Constraint) RETURN n.fqn ORDER BY n.fqn"])
            .cwd(wt)
            .env("HOME", home.to_str().unwrap())
            .output();
    assert!(
        out.status.success(),
        "a read-only query must complete during a durable write: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("n.fqn"),
        "the read must print its CSV header only after opening the database: {text}"
    );
    lines.map(str::to_string).collect()
}

/// Whether the worktree's live session is discoverable (its `/tmp` socket
/// exists and accepts a connection). A connection is opened and dropped
/// immediately; the server ends that empty stream at EOF.
fn live_session_attached(apg_root: &Path) -> bool {
    let identity = apg::git::repo_identity(apg_root).unwrap();
    let project_id = apg::session::project_id(&identity).unwrap();
    apg::session::socket::discover(&identity.main_root, &project_id).is_some()
}

/// Drains every pending write on the worktree's live session through the
/// session-wire durable barrier (a `durable: true` query): the session commits
/// every earlier pending write in apply order before replying.
fn drain_session_durable(apg_root: &Path) {
    let request = apg::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
        caller: serde_json::Value::Null,
        durable: true,
    };
    for response in apg::session::request(apg_root, &request)
        .unwrap_or_else(|e| panic!("durable session barrier for {}: {e:#}", apg_root.display()))
    {
        assert_ne!(
            response.status, "error",
            "durable session barrier failed: {:?}",
            response.error
        );
    }
}

/// e2e tier -- real I/O: every test here drives real git repos, node-file
/// writes, `db.lbug` reads or spawned `apg` processes. Each is `#[ignore]`d,
/// so a plain `cargo test` never runs one; the only entry point is the named
/// guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// A durable `node`/`edge` mutation runs against the worktree's live
    /// session with no lifecycle to run: each `apg node add --durable` /
    /// `apg edge add --durable` sends one session `write` request; the session
    /// applies it to its held database and its durable step writes the node
    /// file(s), makes exactly one git commit and refreshes the Scan row before
    /// the command returns. There is no `apg session start`/`save`/`end` to
    /// run, and no unsaved buffer a later process could be asked to flush.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn durable_mutations_need_no_started_session_and_land_atomically() {
        let (wt_apg, repo, wt) = mutation_fixture("no-started-session");
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&wt);

        let run = |args: &[&str], expected: &str| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            let out = testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected,
                "apg {args:?}"
            );
        };

        run(
            &["node", "add", "requirements", "stakeholder", "owner"],
            "Added node requirements.stakeholder.owner",
        );
        run(
            &["node", "add", "requirements", "requirement", "r1"],
            "Added node requirements.requirement.r1",
        );
        run(
            &[
                "edge",
                "add",
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.r1",
            ],
            "Added edge requires requirements.stakeholder.owner -> requirements.requirement.r1",
        );

        // Each `--durable` session write completed its durable step: the node
        // files are on disk and every write made exactly one commit.
        let owner_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "stakeholder", "owner");
        let r1_path = layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "r1");
        assert!(owner_path.exists(), "{} must exist", owner_path.display());
        assert!(r1_path.exists(), "{} must exist", r1_path.display());
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 3,
            "each of the three invocations must land exactly one commit"
        );

        // Both halves of the edge are durable and the store pairs cleanly.
        let src =
            layers::read_node_file(&wt_apg, Layer::Requirements, "stakeholder", "owner").unwrap();
        let dst =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(src.out.len(), 1);
        assert_eq!(src.out[0].kind, "requires");
        assert_eq!(src.out[0].target, "requirements.requirement.r1");
        assert!(
            dst.in_edges
                .iter()
                .any(|e| e.kind == "requires" && e.source == "requirements.stakeholder.owner"),
            "r1's requires in-half must be durable"
        );
        layers::check_edge_pairing(&layers::read_existing_nodes(&wt_apg).unwrap()).unwrap();

        // The branch DB reflects the writes on the live session's held handle.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        assert!(db.has_node("requirements.stakeholder.owner"));
        assert!(db.has_node("requirements.requirement.r1"));
        let out = db
            .q("MATCH (a:Stakeholder {fqn: 'requirements.stakeholder.owner'})-[:Requires]->(b:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(*)")
            .unwrap();
        assert_eq!(
            out.lines().last().map(str::trim),
            Some("1"),
            "the Requires edge must be in the branch DB: {out}"
        );
        drop(db);
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// A `--durable` `apg node add` lands ONE file per node at
    /// `<layer>/<type>/<name>.json` — the file name IS the
    /// identity, the FQN is derived `<layer>.<type>.<name>`, visible in the
    /// branch DB, committed on the project branch in exactly one commit, and
    /// never creating the legacy `apg/specs/`/`apg/notes/` paths. The session
    /// applies the write to its held connection and its durable step completes
    /// before the command returns: there is no save step to flush a buffer.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_add_lands_one_file_per_node_with_identity_and_branch_db_visibility() {
        let (wt_apg, repo, wt) = mutation_fixture("node-add");
        let home = repo.root.join("home");
        let before_commits = testutil::commit_count(&wt);

        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "timer",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&add.stdout).trim(),
            "Added node global.constraint.timer"
        );

        // The file name is the identity, and it is durable at once.
        let path = wt_apg
            .join(layers::LAYERS_DIR)
            .join("global")
            .join("constraint")
            .join("timer.json");
        assert!(path.exists(), "{} must exist", path.display());
        let back = layers::read_node_file(&wt_apg, Layer::Global, "constraint", "timer").unwrap();
        assert_eq!(back.name, "timer");
        assert_eq!(
            fqn(Layer::Global, "constraint", "timer"),
            "global.constraint.timer"
        );

        // Visible in the branch DB: the write projected its own delta.
        let q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.timer'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            q.status.success(),
            "query: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the written node must be visible in the branch DB"
        );

        // Never touches the legacy durable paths.
        assert!(
            !wt_apg.join("specs").exists(),
            "apg/specs must not be created by a node add"
        );
        assert!(
            !wt_apg.join("notes").exists(),
            "apg/notes must not be created by a node add"
        );

        // The node file was committed on the project branch in exactly one
        // commit (R8).
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "one node add must land exactly one commit"
        );
        let wt_repo = git2::Repository::open(&wt).unwrap();
        let head = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert!(
            head.tree()
                .unwrap()
                .get_path(Path::new("apg/layers/global/constraint/timer.json"))
                .is_ok(),
            "the node file must be committed on the project branch"
        );

        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        assert!(db.has_node("global.constraint.timer"));
        drop(db);
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// A client that disconnects before reading its reply cannot corrupt the
    /// store: the `--durable` write request is applied and its durable step
    /// (node-file serialisation and one commit) completes in the worktree's
    /// live session before the reply is written, so every dropped client
    /// leaves a complete committed mutation behind and the next invocation
    /// still proceeds. The worktree's live session stays discoverable.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_client_that_disconnects_before_reading_its_reply_leaves_the_write_whole() {
        let (wt_apg, repo, wt) = mutation_fixture("client-disconnect");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&wt);

        for i in 0..3 {
            let name = format!("disconnected-{i}");
            let mut child = testutil::ApgCommand::new(&[
                "node",
                "add",
                "global",
                "constraint",
                name.as_str(),
                "--durable",
            ])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .spawn();
            // The client drops both reply streams without reading them: only
            // its stdout/stderr reply can fail — the session's durable write
            // already completed.
            drop(child.stdout.take());
            drop(child.stderr.take());
            let _ = child.wait();

            let path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", &name);
            assert!(
                path.exists(),
                "a disconnected client must still leave the `{name}` node file"
            );
        }

        // Every `--durable` write made exactly one commit, so all three writes
        // are durable and no lock was lost.
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 3,
            "every disconnected write must land exactly once"
        );

        // A fresh invocation opens the committed state: no orphaned lock, no
        // half-applied store.
        let q = testutil::spawn_apg(&["query", "MATCH (n:Constraint) RETURN count(n)"], &wt);
        assert!(
            q.status.success(),
            "a fresh read after the disconnects: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("3"),
            "all three disconnected writes must be visible"
        );
        // The worktree's live session stays live and discoverable.
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// The defect this pin exists for: `apg edge add calls <existing service>
    /// <absent authored service>` — a target that parses as an authored FQN but
    /// no node file supplies — is refused by the pre-write funnel's pairing
    /// check, never left for ingest to catch after the half has committed.
    /// Nothing is written, no commit lands (HEAD unmoved), the node-file store
    /// stays unchanged and its halves keep pairing cleanly, and the branch graph
    /// still reads fresh — so a following valid `apg edge add` between two
    /// existing authored nodes succeeds with NO scan in between.
    ///
    /// A dangling `contains` target is refused earlier by the acyclicity rule,
    /// so the reproducer is a `calls` pair: the pairing rule is the first
    /// refusal the change can meet. The backlog item's acceptance wording —
    /// `apg edge add requires <existing user> <nonexistent requirement>` — is
    /// held to the same refusal.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_add_to_an_absent_authored_target_refuses_and_the_next_write_needs_no_scan() {
        let (wt_apg, repo, wt) = mutation_fixture("edge-add-dangling");
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // The store both refusals resolve against: a User requiring a
        // Requirement (the acceptance wording's `<existing user>`) and the two
        // endpoint Services of the following valid mutation. One durable write,
        // committed and re-anchored, so the graph is fresh.
        let mut user = node("requirements", "user", "u");
        user.out.push(testutil::out_edge(
            "requires",
            "requirements.requirement.r1",
        ));
        let mut req = node("requirements", "requirement", "r1");
        req.in_edges
            .push(testutil::in_edge("requires", "requirements.user.u"));
        layers::write_project(
            &wt_apg,
            &[
                user,
                req,
                node("domain", "service", "svc-a"),
                node("domain", "service", "svc-b"),
            ],
            &[],
        )
        .unwrap();
        drain_session_durable(&wt_apg);
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the seeded store must leave the branch graph fresh"
        );

        let before_store = layers::read_existing_nodes(&wt_apg).unwrap();
        let before_commits = testutil::commit_count(&wt);
        let before_head = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .target();
        let run = |args: &[&str]| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let assert_pairing_refusal = |out: &std::process::Output, target: &str| {
            assert!(
                !out.status.success(),
                "an edge add to an absent authored target must refuse"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains(
                    "the target is an authored node but no node file supplies it (dangling authored reference)"
                ),
                "the refusal must be the pre-write pairing one: {err}"
            );
            assert!(err.contains(target), "{err}");
        };

        // The base write staled the names the refusals and the valid edge need;
        // re-issue so each reach its own cause and the final add lands.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        // The dangling `calls` half: `svc-a` exists, `ghost` does not.
        assert_pairing_refusal(
            &run(&[
                "edge",
                "add",
                "calls",
                "domain.service.svc-a",
                "domain.service.ghost",
            ]),
            "domain.service.ghost",
        );

        // The acceptance wording, same funnel: an existing User's `requires`
        // edge to a nonexistent Requirement refuses identically.
        assert_pairing_refusal(
            &run(&[
                "edge",
                "add",
                "requires",
                "requirements.user.u",
                "requirements.requirement.ghost",
            ]),
            "requirements.requirement.ghost",
        );

        // HEAD unmoved and the store unchanged: each refusal precedes the
        // durable write, its one commit and the projection.
        assert_eq!(
            git2::Repository::open(&wt)
                .unwrap()
                .head()
                .unwrap()
                .target(),
            before_head,
            "a refused edge add must leave HEAD unmoved"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "a refused edge add must not create a commit"
        );
        assert_eq!(
            layers::read_existing_nodes(&wt_apg).unwrap(),
            before_store,
            "a refused edge add must leave the node-file store unchanged"
        );
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Domain, "service", "ghost").exists()
                && !layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "ghost")
                    .exists(),
            "a refused edge add must not write the absent endpoint's file"
        );
        let svc_a = layers::read_node_file(&wt_apg, Layer::Domain, "service", "svc-a").unwrap();
        assert!(
            svc_a.out.is_empty(),
            "a refused edge add must not land the source's out half"
        );
        let user = layers::read_node_file(&wt_apg, Layer::Requirements, "user", "u").unwrap();
        assert_eq!(
            user.out.len(),
            1,
            "a refused edge add must not land the source's out half"
        );
        layers::check_edge_pairing(&layers::read_existing_nodes(&wt_apg).unwrap()).unwrap();

        // The refusals touched no derived state either: the branch graph still
        // reads fresh, not stale.
        assert!(
            apg::git::is_fresh(&wt_apg),
            "a refused edge add must leave the branch graph fresh"
        );

        // A following valid mutation — the same `calls` kind between two
        // existing authored nodes — lands with no scan in between.
        let added = run(&[
            "edge",
            "add",
            "calls",
            "domain.service.svc-a",
            "domain.service.svc-b",
        ]);
        assert!(
            added.status.success(),
            "the valid mutation must succeed: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&added.stdout).trim(),
            "Added edge calls domain.service.svc-a -> domain.service.svc-b"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the valid mutation must land exactly one commit"
        );

        // Both halves are durable, and the write's own projection reached the
        // branch DB — the edge is queryable without any scan.
        let svc_a = layers::read_node_file(&wt_apg, Layer::Domain, "service", "svc-a").unwrap();
        assert!(
            svc_a
                .out
                .iter()
                .any(|e| e.kind == "calls" && e.target == "domain.service.svc-b"),
            "the valid add's out half must be durable"
        );
        let svc_b = layers::read_node_file(&wt_apg, Layer::Domain, "service", "svc-b").unwrap();
        assert!(
            svc_b
                .in_edges
                .iter()
                .any(|e| e.kind == "calls" && e.source == "domain.service.svc-a"),
            "the valid add's matching in half must be durable"
        );
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let calls = db
        .q("MATCH (a:Service {fqn: 'domain.service.svc-a'})-[:Calls]->(b:Service {fqn: 'domain.service.svc-b'}) RETURN count(*)")
        .unwrap();
        assert_eq!(
            calls.lines().last().map(str::trim),
            Some("1"),
            "the projected Calls edge must be in the branch DB with no scan: {calls}"
        );
        drop(db);
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the valid mutation must re-anchor the scan so the graph stays fresh"
        );

        testutil::remove(&repo);
    }

    /// A failed multi-file mutation leaves NO partial state: the complete
    /// change is validated before anything is written, so an invalid second
    /// endpoint (allowlist-violating name, or a dangling authored edge) writes
    /// nothing — the pre-existing files stay byte-identical and no new file
    /// lands.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn failed_multi_file_mutation_leaves_no_partial_state() {
        let (wt_apg, repo, _wt) = mutation_fixture("atomicity");
        // Pre-existing state: one committed node file.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(
            &wt_apg,
            &[node("requirements", "requirement", "existing")],
            &[],
        )
        .unwrap();
        drain_session_durable(&wt_apg);
        let existing_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "existing");
        let before = std::fs::read_to_string(&existing_path).unwrap();

        // (a) An invalid second endpoint (allowlist-violating name) — neither
        // file lands, the pre-existing state is untouched.
        let bad = node("requirements", "requirement", "Bad Name");
        let err = layers::write_project(
            &wt_apg,
            &[node("requirements", "requirement", "fresh"), bad],
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("allowlist"), "{err}");
        let fresh_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "fresh");
        assert!(
            !fresh_path.exists(),
            "a failed mutation must not write the valid half"
        );
        assert_eq!(std::fs::read_to_string(&existing_path).unwrap(), before);

        // (b) A dangling authored edge endpoint — pairing fails validation,
        // nothing is written.
        let mut a = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "existing")
            .unwrap();
        a.out.push(OutEdge {
            kind: "contains".to_string(),
            target: "requirements.requirement.ghost".to_string(),
            properties: BTreeMap::new(),
        });
        let victim = node("requirements", "requirement", "victim");
        let err = layers::write_project(&wt_apg, &[a, victim], &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("requirements.requirement.ghost"), "{msg}");
        let victim_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "victim");
        assert!(!victim_path.exists());
        assert_eq!(std::fs::read_to_string(&existing_path).unwrap(), before);

        // (c) A tier-scoped constraint is prose-only and well-formed: a NEW
        // domain-tier constraint writes and re-merges (its layer declares its
        // scope; there is no attachment property). The requirements seed above
        // staled the `review:requirements` this domain write needs.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let c = node("domain", "constraint", "law");
        layers::write_project(&wt_apg, &[c], &[]).unwrap();
        drain_session_durable(&wt_apg);
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        assert!(db.has_node("domain.constraint.law"));
        drop(db);

        // The store still pairs cleanly throughout.
        layers::check_edge_pairing(&layers::read_existing_nodes(&wt_apg).unwrap()).unwrap();
        testutil::remove(&repo);
    }

    /// The live-session write is one session `write` request: a `--durable`
    /// `apg node add` attaches to the worktree's live session and returns only
    /// after its durable step writes the node file, makes exactly one commit
    /// and refreshes the Scan row. The live session's `/tmp` socket exists
    /// while the session is live, and a query invocation attaches to the same
    /// session and reads the committed state.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn per_invocation_write_takes_the_blocking_lock_and_commits_once() {
        let (wt_apg, repo, wt) = mutation_fixture("write-lock");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&wt);

        let out = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "locked",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "Added node global.constraint.locked"
        );

        // One node file, one commit, and the row applied to the session's
        // held database.
        assert!(
            layers::node_file_path(&wt_apg, Layer::Global, "constraint", "locked").exists(),
            "the durable session write must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the durable session write must land exactly one commit"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        // A query invocation attaches to the same live session and reads the
        // committed row; the session stays live and discoverable.
        let ro = spawn_apg(&["query", "MATCH (n:Constraint) RETURN count(n)"], &wt);
        assert!(
            ro.status.success(),
            "a query invocation must attach to the live session: {}",
            String::from_utf8_lossy(&ro.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&ro.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the query invocation must read the committed row through the session"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the live session must still serve after the query"
        );

        testutil::remove(&repo);
    }

    /// The live-session acceptance, end to end on a scratch `/tmp` git repo:
    /// the worktree's one live session is the only database access path, so no
    /// invocation can be told to `save` or `end` — and under it
    ///
    /// 1. concurrent `--durable` writes from separate invocations **queue** on
    ///    the session's single connection, so none reports a lock error;
    /// 2. every `--durable` write is **durable** — no lost update: the store
    ///    carries all N edges, each write landed exactly one commit, and the
    ///    branch database equals the serial store;
    /// 3. a `--durable` write lazily attaches to the live session and succeeds
    ///    with no started session record;
    /// 4. `apg scan` and `apg project merge` run **between** writes, after
    ///    which a further `--durable` write still lands.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn acceptance_model_c_concurrent_writers_queue_without_lock_error_or_lost_update() {
        const N: usize = 4;
        let (wt_apg, repo, wt) = mutation_fixture("model-c-acceptance");
        setup_hub_and_leaves(&wt, N);
        let home = repo.root.join("home");
        let before_commits = testutil::commit_count(&wt);

        // (1) A parallel burst of N separate `apg edge add --durable`
        // processes: the live session applies and commits them in queue order,
        // so a queue failure would surface as a failed child. Zero failures is
        // the no-lock-error evidence.
        let failures = run_edge_burst(&wt, &home, N);
        assert!(
            failures.is_empty(),
            "the burst lost {} of {N} mutations on the session queue: {failures:?}",
            failures.len()
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        // (2) Durable, no lost update: exactly N distinct hub -> leaf-i edges,
        // one commit per durable write, and the branch DB equals the serial
        // store.
        assert_eq!(hub_out_edges(&wt_apg), N, "the burst lost an edge");
        let hub =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "hub").unwrap();
        let mut targets: Vec<String> = hub
            .out
            .iter()
            .filter(|e| e.kind == "contains")
            .map(|e| e.target.clone())
            .collect();
        targets.sort();
        let mut expected: Vec<String> = (0..N)
            .map(|i| format!("requirements.requirement.leaf-{i}"))
            .collect();
        expected.sort();
        assert_eq!(
            targets, expected,
            "the burst must carry exactly one durable edge to each leaf"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + N,
            "each queued durable write must land exactly one commit"
        );
        {
            let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
            let q = db
                .q("MATCH (:Requirement {fqn: 'requirements.requirement.hub'})-[:Contains]->(b) RETURN count(*)")
                .unwrap();
            assert_eq!(q.lines().last().map(str::trim), Some("4"), "{q}");
        }

        // (3) A `--durable` write lazily attaches to the live session and
        // succeeds: nothing is started, saved or ended — the session is
        // long-lived and its durable step lands the node file, exactly one
        // commit and the projection before replying.
        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "model-c-no-session",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            add.status.success(),
            "a durable write with no started session must succeed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&add.stdout).trim(),
            "Added node global.constraint.model-c-no-session"
        );
        assert!(
            layers::node_file_path(&wt_apg, Layer::Global, "constraint", "model-c-no-session")
                .exists(),
            "the durable session write must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + N + 1,
            "the durable session write must land exactly one commit"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );
        let q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.model-c-no-session'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            q.status.success(),
            "read after the durable session write: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the durable session write must be projected into the branch DB"
        );

        // (4) `apg scan` and `apg project merge` run between writes — no save or
        // end is needed. The scan takes its freshness fast path and commits
        // nothing; the merge proceeds to the fixture's unrelated missing-plan
        // refusal.
        let scan = testutil::ApgCommand::new(&["scan", wt.to_str().unwrap()])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            scan.status.success(),
            "scan must run between writes: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + N + 1,
            "a scan between writes must not create a commit"
        );
        let merge = testutil::ApgCommand::new(&["project", "merge", "foo"])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .output();
        let merge_err = String::from_utf8_lossy(&merge.stderr);
        assert!(
            !merge_err.to_lowercase().contains("session"),
            "merge must not be blocked by a session gate: {merge_err}"
        );

        // A further `--durable` write after scan/merge still lands exactly one
        // commit, proving the between-write runs leave the write path usable.
        let after = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "model-c-after",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            after.status.success(),
            "a write after scan/merge must succeed: {}",
            String::from_utf8_lossy(&after.stderr)
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + N + 2,
            "the write after scan/merge must land exactly one commit"
        );
        let scan_after = testutil::ApgCommand::new(&["scan", wt.to_str().unwrap()])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            scan_after.status.success(),
            "scan must run after the between-write burst: {}",
            String::from_utf8_lossy(&scan_after.stderr)
        );

        testutil::remove(&repo);
    }

    /// A READ overlapping a live-session WRITE made deterministic: reads and
    /// writes share the worktree's one live session queue. `write_project`
    /// returns only after its durable step has landed (the post-durable
    /// contract): the session applies the change to its held connection,
    /// serialises the `during` node file, makes exactly one git commit and
    /// refreshes the `Scan` row before returning. On return the `during` node
    /// file exists, exactly one new commit landed, the refreshed `Scan` row
    /// names the post-write git state, and a live-session read observes the
    /// complete committed `during` + `prior` state — never a partial, mixed or
    /// empty result and never an error.
    ///
    /// A following `--durable` CLI write `after` is accepted over the fresh
    /// tree and completes its own durable step, serialising its own node file
    /// and its own commit. All durable points agree with `apg/layers` and git
    /// HEAD, and the live session stays discoverable.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn acceptance_model_c_read_during_write_observes_a_complete_committed_state() {
        let (wt_apg, repo, wt) = mutation_fixture("model-c-read-during-write");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let constraint = |name: &str| format!("global.constraint.{name}");

        // A durable prior state through the live session, so there is a
        // complete state for a read under test to observe.
        let prior = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "prior",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            prior.status.success(),
            "the prior state must land: {}",
            String::from_utf8_lossy(&prior.stderr)
        );
        let prior_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "prior");
        let during_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "during");
        let after_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "after");
        assert!(prior_path.exists(), "the prior node file must exist");
        assert_eq!(
            read_constraints(&wt, &home),
            vec![constraint("prior")],
            "the prior state must be the whole committed projection"
        );
        let commits_before_write = testutil::commit_count(&wt);

        // --- `write_project` is durable-synchronous: it returns only after its
        // durable step (node file, one commit, Scan-row refresh) has landed. ---
        layers::write_project(&wt_apg, &[node("global", "constraint", "during")], &[]).unwrap();
        assert!(
            during_path.exists(),
            "write_project must serialise the during node file before returning"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before_write + 1,
            "write_project must land exactly one commit before returning"
        );

        // The refreshed Scan row is current: it names the post-write git state,
        // read through the live session like any other graph read.
        let new_state = apg::git::git_state(&wt_apg);
        let new_head = new_state.sha.clone().expect("post-write HEAD");
        let row_query = "MATCH (s:Scan) RETURN s.git_sha, s.git_clean, s.content_key";
        let row_read = spawn_apg(&["query", row_query], &wt);
        assert!(
            row_read.status.success(),
            "Scan-row read: {}",
            String::from_utf8_lossy(&row_read.stderr)
        );
        let stdout = String::from_utf8_lossy(&row_read.stdout);
        let mut stdout_lines = stdout.lines();
        let _header = stdout_lines.next();
        let cells: Vec<&str> = stdout_lines
            .next()
            .expect("the single Scan row")
            .split(',')
            .map(str::trim)
            .collect();
        assert_eq!(
            cells[0], new_head,
            "the refreshed Scan row must name the post-write HEAD"
        );
        assert_eq!(
            cells[1],
            if new_state.clean { "true" } else { "false" },
            "the refreshed Scan row must re-anchor its cleanliness"
        );
        assert_eq!(
            cells[2],
            new_state.content_key.as_deref().unwrap_or(""),
            "the refreshed Scan row must re-anchor its content-identity key"
        );
        // A live-session read observes the complete committed state.
        assert_eq!(
            read_constraints(&wt, &home),
            vec![constraint("during"), constraint("prior")],
            "a live-session read after write_project returns must observe the complete committed state"
        );

        // A following `--durable` CLI write is accepted over the fresh tree,
        // completes its own durable step and serialises its own node file.
        let after = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "after",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            after.status.success(),
            "the durable write must complete: {}",
            String::from_utf8_lossy(&after.stderr)
        );
        assert!(
            after_path.exists(),
            "the durable write must serialise its own node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before_write + 2,
            "the following durable write must commit its own durable step"
        );
        assert_eq!(
            read_constraints(&wt, &home),
            vec![
                constraint("after"),
                constraint("during"),
                constraint("prior")
            ],
            "the read must observe the complete committed state after the durable write"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// A DURABLE node that is first updated and then removed: the update's
    /// `--durable` session write completes its durable step (one commit) before
    /// the remove reads the committed model, and the remove's `--durable` write
    /// then drops exactly that node file in its own commit while leaving the
    /// untouched neighbour byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn rm_of_a_saved_node_that_was_updated_leaves_no_file_and_one_commit() {
        // The untouched neighbour is a durable node file written BEFORE the
        // scan, so its bytes witness that the remove rewrites only its own
        // identity.
        let (wt_apg, repo, wt) = node_store_fixture("rm-marker");
        // The write path validates its code refs against the worktree
        // database and refuses an absent `db.lbug`, so seed a minimal current DB
        // (schema + a `Scan` row at the worktree HEAD) before the write.
        testutil::touch_db(&wt_apg);
        testutil::write_scan_meta(
            &wt_apg,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        layers::write_project(&wt_apg, &[node("global", "constraint", "keep")], &[]).unwrap();
        drain_session_durable(&wt_apg);
        testutil::scan_checkout(&wt).unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        let run = |args: &[&str], expected: &str| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            let out = testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected,
                "apg {args:?}"
            );
        };
        // Reads the branch DB through a fresh read-only invocation and returns
        // the single scalar the query projects.
        let routed_count = |query: &str| -> String {
            let out = testutil::spawn_apg(&["query", query], &wt);
            assert!(
                out.status.success(),
                "query `{query}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .to_string()
        };

        // A durable baseline: a node to remove, beside the untouched neighbour
        // the fixture already wrote (both `global.constraint`s, so the baseline
        // is whole-model-valid — SPEC §8.1 carries no cardinality minimums).
        run(
            &[
                "node",
                "add",
                "global",
                "constraint",
                "doomed",
                "--body",
                "first",
            ],
            "Added node global.constraint.doomed",
        );
        let doomed_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "doomed");
        let keep_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "keep");
        assert!(
            doomed_path.exists(),
            "the add must have written the `doomed` node file"
        );
        let keep_bytes = std::fs::read(&keep_path).unwrap();
        let commits_before = testutil::commit_count(&wt);

        // The update lands in its own invocation (one commit); the remove reads
        // that committed state in its own invocation and lands one more.
        run(
            &[
                "node",
                "update",
                "global",
                "constraint",
                "doomed",
                "--body",
                "second",
            ],
            "Updated node global.constraint.doomed",
        );
        assert_eq!(
            routed_count("MATCH (n:Constraint {fqn: 'global.constraint.doomed'}) RETURN n.body"),
            "second",
            "the update must be projected into the branch DB"
        );
        run(
            &["node", "rm", "global", "constraint", "doomed"],
            "Removed node global.constraint.doomed (deleted 0 feedback record(s))",
        );

        assert!(
            !doomed_path.exists(),
            "the remove must delete the durable `doomed` node file"
        );
        assert!(
            keep_path.exists(),
            "the remove must leave the untouched `keep` node file in place"
        );
        assert_eq!(
            std::fs::read(&keep_path).unwrap(),
            keep_bytes,
            "the remove must leave the untouched node file byte-identical"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 2,
            "the update and the remove must each land exactly one commit"
        );
        assert_eq!(
            routed_count("MATCH (n:Constraint {fqn: 'global.constraint.doomed'}) RETURN count(*)"),
            "0",
            "the removed node must be gone from the branch DB"
        );
        assert_eq!(
            routed_count("MATCH (n:Constraint {fqn: 'global.constraint.keep'}) RETURN count(*)"),
            "1",
            "the untouched neighbour must survive"
        );

        testutil::remove(&repo);
    }

    /// A `node rm`'s deleted-feedback selection is sourced from the
    /// worktree's `.trans/<project>` mirrors — the same source the direct-path
    /// builder reads — so the removal deletes each Feedback that reviews the
    /// node (with its `Reviews` edge) and reports the deleted count on stdout.
    ///
    /// A CORRUPT project mirror fails that read closed: the rm refuses BEFORE
    /// any durable change (node file, commit and DB untouched, the corrupt file
    /// byte-identical). With the mirror absent the rm proceeds and reports no
    /// deletion. A Feedback whose `Reviews` target survives stays projected in
    /// the branch DB.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn rm_warning_is_sourced_from_trans_and_a_corrupt_mirror_fails_closed() {
        const COUNT_A: &str = "MATCH (n:Requirement {fqn: 'requirements.requirement.reviewed-a'}) \
             RETURN count(n)";
        const COUNT_B: &str = "MATCH (n:Requirement {fqn: 'requirements.requirement.reviewed-b'}) \
             RETURN count(n)";
        const FEEDBACK_A: &str = "MATCH (f:Feedback {fqn: 'foo/feedback-1'}) \
             RETURN count(f)";
        const FEEDBACK_B: &str = "MATCH (f:Feedback {fqn: 'foo/feedback-2'}) \
             RETURN count(f)";
        const REVIEWS_A: &str = "MATCH (f:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n) \
             RETURN count(n)";
        const REVIEWS_B: &str = "MATCH (f:Feedback {fqn: 'foo/feedback-2'})-[:Reviews]->(n) \
             RETURN count(n)";
        const FEEDBACK_COUNT: &str = "MATCH (f:Feedback) RETURN count(*)";

        let (repo, wt, wt_apg) = testutil::project_with_db("rm-warning-trans");
        register_fixture_project(&repo);
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // Two committed durable requirements, scanned into the branch DB.
        for name in ["reviewed-a", "reviewed-b"] {
            let mut reviewed = node("requirements", "requirement", name);
            reviewed.body = format!("body of {name}");
            layers::write_node(&wt_apg, &reviewed).unwrap();
        }
        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable reviewed nodes");

        // Both Feedback + Reviews pairs in the requirements tier mirror,
        // written BEFORE the scan so the recorded authored digest matches.
        let mirror = specs::transient_feedback_path(&wt_apg, "foo", Layer::Requirements);
        specs::write_jsonl(
            &mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "review of reviewed-a".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "requirements.requirement.reviewed-a".to_string(),
                },
                Record::Feedback {
                    fqn: "foo/feedback-2".to_string(),
                    body: "review of reviewed-b".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-2".to_string(),
                    to: "requirements.requirement.reviewed-b".to_string(),
                },
            ],
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();

        let read = |q: &str| -> String {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "query `{q}` failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        let a_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "reviewed-a");
        let before_commits = testutil::commit_count(&wt);

        // (a) A CORRUPT project mirror fails the rm closed, before any durable
        // change.
        let corrupt_mirror: Vec<u8> = b"\x00not a jsonl record\x01\nfor sure not jsonl\n".to_vec();
        std::fs::write(&mirror, &corrupt_mirror).unwrap();
        let refused = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "reviewed-a",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            !refused.status.success(),
            "a corrupt project mirror must refuse the rm before any write"
        );
        let err = String::from_utf8_lossy(&refused.stderr);
        assert!(
            err.contains("foo.jsonl"),
            "the refusal must name the offending file: {err}"
        );
        assert!(
            a_path.exists(),
            "a refused rm must leave the reviewed-a node file in place"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "a refused rm must not create a commit"
        );
        assert_eq!(
            std::fs::read(&mirror).unwrap(),
            corrupt_mirror,
            "the refused rm must leave the corrupt mirror byte-identical"
        );
        assert_eq!(
            read(COUNT_A).lines().last().map(str::trim),
            Some("1"),
            "a refused rm must leave the branch DB row present"
        );

        // (b) A valid mirror makes the rm proceed, deleting the item that
        // reviews the removed target and reporting the deleted count.
        specs::write_jsonl(
            &mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "review of reviewed-a".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "requirements.requirement.reviewed-a".to_string(),
                },
                Record::Feedback {
                    fqn: "foo/feedback-2".to_string(),
                    body: "review of reviewed-b".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-2".to_string(),
                    to: "requirements.requirement.reviewed-b".to_string(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let rm_a = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "reviewed-a",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            rm_a.status.success(),
            "the rm with an intact mirror must admit: {}",
            String::from_utf8_lossy(&rm_a.stderr)
        );
        let stdout_a = String::from_utf8_lossy(&rm_a.stdout);
        assert_eq!(
            stdout_a.trim_end(),
            "Removed node requirements.requirement.reviewed-a (deleted 1 feedback record(s))",
            "the removal must report its one deleted Feedback record"
        );
        let stderr_a = String::from_utf8_lossy(&rm_a.stderr);
        assert!(
            !stderr_a.contains("apg: warning:"),
            "a removal must not warn about feedback any more: {stderr_a}"
        );
        assert_eq!(
            read(COUNT_A).lines().last().map(str::trim),
            Some("0"),
            "the rm must be projected into the branch DB"
        );
        // Feedback follows its target: feedback-1 and its Reviews edge go with
        // reviewed-a, while feedback-2 keeps reviewing the surviving reviewed-b
        // — so the reported count is 1, not 2.
        assert_eq!(
            read(FEEDBACK_A).lines().last().map(str::trim),
            Some("0"),
            "feedback-1 must be deleted with reviewed-a"
        );
        assert_eq!(
            read(REVIEWS_A).lines().last().map(str::trim),
            Some("0"),
            "feedback-1's Reviews edge must be deleted with reviewed-a"
        );
        assert_eq!(
            read(FEEDBACK_B).lines().last().map(str::trim),
            Some("1"),
            "feedback-2 must survive the removal of reviewed-a"
        );
        assert_eq!(
            read(REVIEWS_B).lines().last().map(str::trim),
            Some("1"),
            "feedback-2's Reviews edge to the surviving reviewed-b must stay projected"
        );
        assert_eq!(
            read(FEEDBACK_COUNT).lines().last().map(str::trim),
            Some("1"),
            "only the surviving Feedback record may remain after the removal"
        );

        // (c) With the mirror ABSENT the rm of the fresh reviewed-b proceeds
        // and warns on nothing. Removing the mirror changes the tree's authored
        // digest, so the scan re-anchors the database to the mirror-less tree.
        std::fs::remove_file(&mirror).unwrap();
        assert!(!mirror.exists());
        testutil::scan_checkout(&wt).unwrap();
        let rm_b = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "reviewed-b",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            rm_b.status.success(),
            "the rm with an absent mirror must admit: {}",
            String::from_utf8_lossy(&rm_b.stderr)
        );
        let stderr_b = String::from_utf8_lossy(&rm_b.stderr);
        assert!(
            !stderr_b.contains("apg: warning:"),
            "an absent mirror must warn on nothing: {stderr_b}"
        );
        assert_eq!(
            read(COUNT_B).lines().last().map(str::trim),
            Some("0"),
            "the rm must be projected into the branch DB"
        );
        assert!(
            !mirror.exists(),
            "the rm must not recreate the absent mirror"
        );

        testutil::remove(&repo);
    }

    /// A database carrying pending state from an unclean exit is never served
    /// to a durable write: the write's staleness gate refuses it, naming the
    /// pending state and the `apg scan` remedy, before any node file or commit.
    /// A scan discards the unclean database and rebuilds it from the durable
    /// `apg/layers/**` node files, so the phantom projection never becomes
    /// durable. Once the database is clean a write runs without a scan.
    ///
    /// Two injected unclean shapes are covered — a dirty durable row plus an
    /// unsaved row, and a lone pending-removal ledger identity — and the
    /// recovery touches only derived artifacts: `apg/layers/**` stays
    /// byte-identical and no commit lands.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn an_unclean_database_refuses_the_next_write_and_a_scan_repairs_it() {
        const UNSAVED: &str = "requirements.requirement.unsaved";
        const KEEP_A: &str = "requirements.requirement.keep-a";
        const KEEP_B: &str = "requirements.requirement.keep-b";

        let (wt_apg, repo, wt) = node_store_fixture("unclean-db-write");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // The write path validates its code refs against the worktree
        // database and refuses an absent `db.lbug`, so seed a minimal current DB
        // (schema + a `Scan` row at the worktree HEAD) before the write.
        testutil::touch_db(&wt_apg);
        testutil::write_scan_meta(
            &wt_apg,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );

        // The durable system of record: two committed node files, projected
        // into a genuinely fresh `db.lbug` — the rebuild's only source.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(
            &wt_apg,
            &[
                node("requirements", "requirement", "keep-a"),
                node("requirements", "requirement", "keep-b"),
            ],
            &[],
        )
        .unwrap();
        drain_session_durable(&wt_apg);
        testutil::scan_checkout(&wt).unwrap();

        let before_store = layers::read_existing_nodes(&wt_apg).unwrap();
        let before_commits = testutil::commit_count(&wt);
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the baseline DB must be fresh before anything is injected"
        );
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "the baseline DB must carry no pending state"
        );

        let last = |out: &str| {
            out.lines()
                .last()
                .map(str::trim)
                .unwrap_or_default()
                .to_string()
        };
        let read = |q: &str| -> String {
            let out = spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "query `{q}` failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        let committed_rows = |csv: &str| {
            let rows: Vec<String> = csv
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect();
            assert_eq!(
                rows,
                vec!["n.fqn".to_string(), KEEP_A.to_string(), KEEP_B.to_string()],
                "the DB must serve exactly the two committed requirements: {csv}"
            );
            assert!(
                !csv.contains("unsaved"),
                "the DB must never serve the unsaved row: {csv}"
            );
        };
        let refused_write = || {
            let out =
                testutil::ApgCommand::new(&["node", "add", "global", "constraint", "attempt"])
                    .cwd(&wt)
                    .env("HOME", home.to_str().unwrap())
                    .output();
            assert!(
                !out.status.success(),
                "an unclean DB must refuse the durable write"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("graph is stale"), "{err}");
            assert!(err.contains("pending state"), "{err}");
            assert!(err.contains("apg scan"), "{err}");
            assert!(
                !layers::node_file_path(&wt_apg, Layer::Global, "constraint", "attempt").exists(),
                "a refused write must not write a node file"
            );
            assert_eq!(
                testutil::commit_count(&wt),
                before_commits,
                "a refused write must not create a commit"
            );
        };

        // ---- (1) DIRTY ROW + UNSAVED ROW ---------------------------------
        {
            // Close the live session under session.lock before opening the
            // fixture database directly to inject the cause.
            let _guard = apg::session::RebuildGuard::acquire(&wt_apg).unwrap();
            let db = ArtifactDb::open(&wt_apg).unwrap();
            db.conn()
                .unwrap()
                .query(&format!(
                    "MATCH (n:Requirement {{fqn: '{KEEP_A}'}}) SET n.updated = 1"
                ))
                .unwrap();
            db.conn()
                .unwrap()
                .query(&format!(
                    "CREATE (n:Requirement {{fqn: '{UNSAVED}', body: 'admitted-but-unsaved', updated: 1}})"
                ))
                .unwrap();
        }
        assert!(
            apg::artifacts::db_has_pending_state(&wt_apg),
            "the fixture must carry the injected dirty + unsaved rows"
        );
        assert!(!apg::git::is_fresh(&wt_apg), "pending state is never fresh");
        refused_write();

        // A scan repairs it: the pending state is discarded and rebuilt from
        // the durable node files.
        testutil::scan_checkout(&wt).unwrap();
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "the rebuilt DB must carry no pending state"
        );
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the rebuild must re-anchor the scan so the DB stays fresh"
        );
        committed_rows(&read("MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"));
        assert_eq!(
            last(&read(
                "MATCH (n:Requirement) WHERE n.updated = 1 RETURN count(*)"
            )),
            "0",
            "the rebuilt DB must leave no dirty requirement row"
        );
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "unsaved")
                .exists(),
            "the unsaved row never had a node file, and the rebuild writes none"
        );
        assert_eq!(
            layers::read_existing_nodes(&wt_apg).unwrap(),
            before_store,
            "the repair must leave apg/layers/** byte-identical"
        );

        // ---- (2) LEDGER IDENTITY ONLY ------------------------------------
        {
            let _guard = apg::session::RebuildGuard::acquire(&wt_apg).unwrap();
            let db = ArtifactDb::open(&wt_apg).unwrap();
            db.record_pending_removal(KEEP_B).unwrap();
        }
        assert!(
            apg::artifacts::db_has_pending_state(&wt_apg),
            "a lone ledger identity is pending state"
        );
        assert!(!apg::git::is_fresh(&wt_apg), "pending state is never fresh");
        refused_write();

        testutil::scan_checkout(&wt).unwrap();
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "the rebuilt DB must carry no pending state"
        );
        committed_rows(&read("MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"));
        assert_eq!(
            layers::read_existing_nodes(&wt_apg).unwrap(),
            before_store,
            "the repair must leave apg/layers/** byte-identical"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "the repairs must create no commit"
        );

        // ---- (3) CLEAN DB: the write runs without a scan -----------------
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "the rebuilt DB must be clean before the last write"
        );
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the rebuild must leave the DB fresh"
        );
        let created = spawn_apg(
            &[
                "node",
                "add",
                "global",
                "constraint",
                "created",
                "--body",
                "written without a scan",
                "--durable",
            ],
            &wt,
        );
        assert!(
            created.status.success(),
            "a clean DB must accept the write: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        assert!(
            layers::node_file_path(&wt_apg, Layer::Global, "constraint", "created").exists(),
            "the write must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the write must land exactly one commit"
        );
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "a completed write must leave no pending state"
        );
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the write must re-anchor the scan so the DB stays fresh"
        );

        testutil::remove(&repo);
    }

    /// A refused invocation is a byte-identical no-op: a duplicate `node add`
    /// and an update of an absent node both refuse before any write, leaving
    /// the whole `apg/layers/**` tree, HEAD and the commit count unchanged.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_refused_invocation_leaves_the_store_byte_identical() {
        let (wt_apg, repo, wt) = mutation_fixture("refused-noop");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A pre-existing durable node file, committed through the validated
        // write path, so "nothing written or changed" is a real claim rather
        // than a vacuous one.
        layers::write_project(&wt_apg, &[node("global", "constraint", "existing")], &[]).unwrap();
        drain_session_durable(&wt_apg);

        let snapshot = |apg_root: &Path| -> BTreeMap<String, Vec<u8>> {
            let mut out = BTreeMap::new();
            let mut stack = vec![apg_root.join(layers::LAYERS_DIR)];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        let rel = path
                            .strip_prefix(apg_root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned();
                        out.insert(rel, std::fs::read(&path).unwrap());
                    }
                }
            }
            out
        };
        let head = || -> String {
            git2::Repository::open(&wt)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string()
        };
        let before_commits = testutil::commit_count(&wt);
        let before_head = head();
        let before_layers = snapshot(&wt_apg);
        assert!(
            before_layers.keys().any(|k| k.ends_with("existing.json")),
            "the seeded node file must be on disk: {before_layers:?}"
        );

        // A duplicate add refuses.
        let dup = testutil::ApgCommand::new(&["node", "add", "global", "constraint", "existing"])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(!dup.status.success(), "a duplicate add must refuse");
        assert!(
            String::from_utf8_lossy(&dup.stderr).contains("already exists"),
            "{}",
            String::from_utf8_lossy(&dup.stderr)
        );
        // An update of an absent node refuses.
        let ghost = testutil::ApgCommand::new(&[
            "node",
            "update",
            "global",
            "constraint",
            "ghost",
            "--body",
            "absent",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(!ghost.status.success(), "an absent update must refuse");
        assert!(
            String::from_utf8_lossy(&ghost.stderr).contains("does not exist"),
            "{}",
            String::from_utf8_lossy(&ghost.stderr)
        );

        // Nothing durable moved.
        assert_eq!(
            snapshot(&wt_apg),
            before_layers,
            "a refused invocation must leave apg/layers/** byte-identical"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "a refused invocation must not create a commit"
        );
        assert_eq!(
            head(),
            before_head,
            "a refused invocation must not move HEAD"
        );

        testutil::remove(&repo);
    }

    /// A durable write that projects a multi-pair authored rel group through
    /// the MERGE path must leave the graph fresh for the next write.
    ///
    /// The divergence this guards is a LadybugDB 0.22.3 unlabelled rel-group
    /// join mis-bind: once a multi-pair rel group (`SpecImplementedBy`'s
    /// Component→Module/File/Struct/Function sub-tables) has been written by a
    /// MERGE projection, an unlabelled `(a)-[:T]->(b)` scan can mis-bind
    /// `a.fqn` across the pair sub-tables. `seed_authored_identity` then
    /// disagrees with `tree_authored_identity`, so the next durable write is
    /// refused with `differing: authored digest`.
    ///
    /// Small fixtures miss the layout: a one-component claim puts the same
    /// `a.fqn` on every row, hiding any per-row mis-bind. This fixture puts
    /// several distinct Components in the rel group, each claiming four code
    /// targets — one per pair sub-table — through ONE MERGE-shaped durable
    /// write, and asserts both the digest equality on a fresh read-only open
    /// and the acceptance of the next durable write.
    ///
    /// The "MERGE-shaped durable write" is the production projection the CLI
    /// runs: a session `write` request → `apply_projection` →
    /// [`ArtifactDb::reingest_layers_on`], which writes each edge with a
    /// label-pinned Cypher MERGE.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn durable_write_leaves_the_graph_fresh_for_the_next_write() {
        const COMPONENTS: usize = 8;

        let repo = Repo::new("nodecmd-authored-digest-multipair");
        let wt = repo.start_project("foo");
        let wt_apg = wt.join(specs::LAYOUT);
        register_fixture_project(&repo);
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // The whole-model shell: a Stakeholder→Requirement→Service→Component
        // spine, a Requirement containment edge, a DomainGroup holding a
        // Service and an Entity, and a System→Container→Component hierarchy —
        // so the shared multi-pair `Contains` group carries authored rows in
        // several DIFFERENT from-label pairs, as the real spec does, not only
        // code rows. Each component claims four code targets at write time.
        let mut owner = node("requirements", "stakeholder", "owner");
        owner.out = vec![testutil::out_edge(
            "requires",
            "requirements.requirement.hub",
        )];
        let mut hub = node("requirements", "requirement", "hub");
        hub.in_edges = vec![
            testutil::in_edge("requires", "requirements.stakeholder.owner"),
            testutil::in_edge("driven-by", "domain.service.svc"),
        ];
        hub.out.push(testutil::out_edge(
            "contains",
            "requirements.requirement.leaf",
        ));
        let mut leaf = node("requirements", "requirement", "leaf");
        leaf.in_edges = vec![
            testutil::in_edge("contains", "requirements.requirement.hub"),
            testutil::in_edge("driven-by", "domain.service.svc"),
        ];
        let mut svc = node("domain", "service", "svc");
        svc.out = vec![
            testutil::out_edge("driven-by", "requirements.requirement.hub"),
            testutil::out_edge("driven-by", "requirements.requirement.leaf"),
        ];
        svc.in_edges
            .push(testutil::in_edge("contains", "domain.group.grp"));
        let mut grp = node("domain", "group", "grp");
        grp.out = vec![
            testutil::out_edge("contains", "domain.service.svc"),
            testutil::out_edge("contains", "domain.entity.ent"),
        ];
        let mut ent = node("domain", "entity", "ent");
        ent.properties
            .insert("kind".to_string(), "entity".to_string());
        ent.in_edges
            .push(testutil::in_edge("contains", "domain.group.grp"));
        let mut sys = node("solution", "system", "sys");
        sys.out
            .push(testutil::out_edge("contains", "solution.container.cont"));
        let mut cont = node("solution", "container", "cont");
        cont.properties
            .insert("kind".to_string(), "app".to_string());
        cont.in_edges
            .push(testutil::in_edge("contains", "solution.system.sys"));
        let mut rl = node("solution", "role", "rl");
        rl.properties
            .insert("applies-to".to_string(), "component".to_string());

        // The scan payload and the components — one code node of each kind per
        // component. `implemented-by` is added only at the MERGE write below;
        // the scan therefore COPY-writes an EMPTY `SpecImplementedBy` group.
        let mut payload = String::new();
        let mut components: Vec<NodeFile> = Vec::new();
        for i in 0..COMPONENTS {
            let module = format!("fixture.m{i}");
            let struct_fqn = format!("{module}.S{i}");
            let file = format!("/abs/f{i}.go");
            payload.push_str(&testutil::module_line(&module));
            payload.push('\n');
            payload.push_str(&testutil::struct_line(
                &format!("s{i}"),
                &module,
                &format!("S{i}"),
                &file,
            ));
            payload.push('\n');
            payload.push_str(&testutil::function_line(
                &format!("f{i}"),
                &struct_fqn,
                &format!("F{i}"),
                &file,
            ));
            payload.push('\n');
            payload.push_str(&testutil::file_line(&file, &module, 100));
            payload.push('\n');

            let cmp_name = format!("c{i}");
            let mut cmp = node("solution", "component", &cmp_name);
            cmp.out = vec![
                testutil::out_edge("realises", "domain.service.svc"),
                testutil::out_edge("is-role", "solution.role.rl"),
            ];
            cmp.in_edges
                .push(testutil::in_edge("contains", "solution.container.cont"));
            cont.out.push(testutil::out_edge(
                "contains",
                &format!("solution.component.{cmp_name}"),
            ));
            components.push(cmp);
            svc.in_edges.push(testutil::in_edge(
                "realises",
                &format!("solution.component.{cmp_name}"),
            ));
            rl.in_edges.push(testutil::in_edge(
                "is-role",
                &format!("solution.component.{cmp_name}"),
            ));
        }
        wt_write(&wt, "code/seed.scan.jsonl", &payload);
        wt_commit(&wt, &["code/seed.scan.jsonl"], "seed the code kinds");

        for n in [&owner, &hub, &leaf, &svc, &grp, &ent, &sys, &cont, &rl] {
            layers::write_node(&wt_apg, n).unwrap();
        }
        for cmp in &components {
            layers::write_node(&wt_apg, cmp).unwrap();
        }
        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable model");
        testutil::scan_checkout(&wt).unwrap();

        let db_path = wt_apg.join(specs::TRANS).join("db.lbug");
        // Fixture sanity: the COPY-written DB already agrees with the tree, so
        // any later divergence is the MERGE projection's doing.
        assert_eq!(
            apg::artifacts::probe::seed_authored_identity(&db_path).unwrap(),
            apg::artifacts::probe::tree_authored_identity(&wt_apg).unwrap(),
            "the scanned fixture's authored digest must agree before any MERGE write"
        );

        // The MERGE-shaped durable write: every component gains four
        // `implemented-by` claims — one per `SpecImplementedBy` pair sub-table.
        // The production projection applies it through
        // `ArtifactDb::reingest_layers_on` (the CLI's own write path).
        for (i, cmp) in components.iter_mut().enumerate() {
            let module = format!("go.fixture.m{i}");
            let file = format!("/abs/f{i}.go");
            let struct_fqn = format!("{module}.S{i}");
            let function_fqn = format!("{struct_fqn}.F{i}");
            cmp.out.push(testutil::out_edge("implemented-by", &module));
            cmp.out.push(testutil::out_edge("implemented-by", &file));
            cmp.out
                .push(testutil::out_edge("implemented-by", &struct_fqn));
            cmp.out
                .push(testutil::out_edge("implemented-by", &function_fqn));
        }
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(&wt_apg, &components, &[]).unwrap();
        drain_session_durable(&wt_apg);

        // Fixture sanity: every pair sub-table carries every component's claim
        // (label-pinned counts, so this read is immune to the bug).
        let expected = COMPONENTS.to_string();
        for label in ["Module", "File", "Struct", "Function"] {
            let q = format!("MATCH (:Component)-[:SpecImplementedBy]->(n:{label}) RETURN count(*)");
            let out = testutil::spawn_apg(&["query", &q], &wt);
            assert!(
                out.status.success(),
                "{label} pair query failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(
                text.lines().last().map(str::trim),
                Some(expected.as_str()),
                "the {label} pair sub-table must carry every implemented-by row: {text}"
            );
        }

        // (1) A fresh read-only open: the DB's authored digest still equals the
        // tree's AFTER the multi-pair MERGE projection.
        assert_eq!(
            apg::artifacts::probe::seed_authored_identity(&db_path).unwrap(),
            apg::artifacts::probe::tree_authored_identity(&wt_apg).unwrap(),
            "a multi-pair MERGE projection must leave seed_authored_identity == tree_authored_identity"
        );

        // (2) The next durable mutation is accepted: its staleness gate reads
        // the same digest and must find no `differing: authored digest`.
        let next = testutil::ApgCommand::new(&[
            "node",
            "update",
            "requirements",
            "requirement",
            "hub",
            "--body",
            "accepted after the multi-pair merge",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        let stderr = String::from_utf8_lossy(&next.stderr);
        assert!(
            next.status.success(),
            "the next durable write must be accepted after a multi-pair MERGE projection: {stderr}"
        );
        assert!(
            !stderr.contains("authored digest"),
            "the next write must not report a differing authored digest: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A durable write-through that re-MERGEs the multi-pair `Details` group
    /// must leave the authored digest equal to the tree's.
    ///
    /// LadybugDB 0.22.3 mis-binds a rel group's `a.fqn` across its pair
    /// sub-tables once a COPY-written group is MERGE-projected: a label-pinned
    /// `MATCH (a:<from>)-[:Details]->(b:<to>) RETURN a.fqn, b.fqn` then reports
    /// a neighbouring row's from-FQN. `seed_authored_identity` (the DB-side
    /// digest the durable-write staleness gate compares) reads exactly that
    /// form, so the next durable write is refused with `differing: authored
    /// digest`.
    ///
    /// The fixture carries the two ingredients a fresh full load lacks. Scale:
    /// the read's plan resolves the group differently once the destination
    /// code tables are large, so the cold scan COPYs 20000 modules × (module +
    /// struct + function + file). Layout: the Notes and the four populated
    /// `Details` pair sub-tables are written as deterministic PARQUET load
    /// files — the Note table in reverse order, so its row order differs from
    /// the rel from-column order — and COPYed over the code tables. The
    /// write-through then MERGEs the same 340 Function / 25 File / 15 Struct /
    /// 5 Module rows, so nothing changes and the digest must not move. A
    /// from-FQN predicate (`WHERE a.fqn <> ''`) forces the from node through
    /// its own node table and keeps the digest stable.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/git/process); run via cargo test-e2e"]
    fn details_rel_group_projection_keeps_the_authored_digest_equal() {
        const MODULES: usize = 20000;
        const FUNCTION_NOTES: usize = 340;
        const FILE_NOTES: usize = 25;
        const STRUCT_NOTES: usize = 15;
        const MODULE_NOTES: usize = 5;
        const TOTAL_NOTES: usize = FUNCTION_NOTES + FILE_NOTES + STRUCT_NOTES + MODULE_NOTES;

        let repo = Repo::new("nodecmd-details-digest");
        let wt = repo.start_project("foo");
        let wt_apg = wt.join(specs::LAYOUT);

        // The code universe: `MODULES` modules, each with one struct, one
        // function and one file — a detail target of every kind.
        let mut payload = String::new();
        for i in 0..MODULES {
            let module = format!("fixture.m{i}");
            let struct_fqn = format!("{module}.S{i}");
            let file = format!("/abs/f{i}.go");
            payload.push_str(&testutil::module_line(&module));
            payload.push('\n');
            payload.push_str(&testutil::struct_line(
                &format!("s{i}"),
                &module,
                &format!("S{i}"),
                &file,
            ));
            payload.push('\n');
            payload.push_str(&testutil::function_line(
                &format!("f{i}"),
                &struct_fqn,
                &format!("F{i}"),
                &file,
            ));
            payload.push('\n');
            payload.push_str(&testutil::file_line(&file, &module, 100));
            payload.push('\n');
        }

        // The Notes: one `details` edge each, distributed across the four code
        // pair sub-tables exactly like the live spec.
        let mut notes: Vec<NodeFile> = Vec::new();
        let add_note = |target: String, notes: &mut Vec<NodeFile>| {
            let i = notes.len();
            let mut note = node("implementation", "note", &format!("n{i}"));
            note.out = vec![testutil::out_edge("details", &target)];
            notes.push(note);
        };
        for i in 0..FUNCTION_NOTES {
            add_note(format!("go.fixture.m{i}.S{i}.F{i}"), &mut notes);
        }
        for i in 0..FILE_NOTES {
            add_note(format!("/abs/f{i}.go"), &mut notes);
        }
        for i in 0..STRUCT_NOTES {
            add_note(format!("go.fixture.m{i}.S{i}"), &mut notes);
        }
        for i in 0..MODULE_NOTES {
            add_note(format!("go.fixture.m{i}"), &mut notes);
        }
        wt_write(&wt, "code/seed.scan.jsonl", &payload);
        wt_commit(&wt, &["code/seed.scan.jsonl"], "seed the code kinds");

        // The cold scan COPY-writes the large code tables; with no note files
        // in the tree yet, the whole `Details` group starts empty.
        testutil::scan_checkout(&wt).unwrap();

        // The notes land in the durable tree afterwards, so the tree-side
        // digest and the deterministically COPYed DB rows describe the same
        // set.
        for note in &notes {
            layers::write_node(&wt_apg, note).unwrap();
        }

        let db_path = wt_apg.join(specs::TRANS).join("db.lbug");

        // The deterministic COPY half of the fixture: the Notes and the four
        // populated `Details` pair sub-tables are COPYed over the scan's large
        // code tables, with `note.parquet` in REVERSE note order so the Note
        // node table's row order differs from the rel from-column order. That
        // is the layout the production write-through's MERGE projection then
        // meets.
        let dir = wt.join("loadfiles");
        std::fs::create_dir_all(&dir).unwrap();
        apg::load::build_load_files(&apg::graph::Graph::default(), &dir).unwrap();
        let note_fqns: Vec<String> = (0..TOTAL_NOTES)
            .rev()
            .map(|i| format!("implementation.note.n{i}"))
            .collect();
        apg::load::write_parquet(
            &dir.join("note.parquet"),
            &[
                ("fqn", apg::load::Col::Str(note_fqns)),
                (
                    "body",
                    apg::load::Col::Str(vec![String::new(); TOTAL_NOTES]),
                ),
                (
                    "kind",
                    apg::load::Col::Str(vec![String::new(); TOTAL_NOTES]),
                ),
                (
                    "properties",
                    apg::load::Col::Str(vec!["{}".to_string(); TOTAL_NOTES]),
                ),
                ("updated", apg::load::Col::I64(vec![0; TOTAL_NOTES])),
            ],
        )
        .unwrap();
        let mut function_from = Vec::new();
        let mut function_to = Vec::new();
        for i in 0..FUNCTION_NOTES {
            function_from.push(format!("implementation.note.n{i}"));
            function_to.push(format!("go.fixture.m{i}.S{i}.F{i}"));
        }
        let mut file_from = Vec::new();
        let mut file_to = Vec::new();
        for i in 0..FILE_NOTES {
            file_from.push(format!("implementation.note.n{}", FUNCTION_NOTES + i));
            file_to.push(format!("/abs/f{i}.go"));
        }
        let mut struct_from = Vec::new();
        let mut struct_to = Vec::new();
        for i in 0..STRUCT_NOTES {
            struct_from.push(format!(
                "implementation.note.n{}",
                FUNCTION_NOTES + FILE_NOTES + i
            ));
            struct_to.push(format!("go.fixture.m{i}.S{i}"));
        }
        let mut module_from = Vec::new();
        let mut module_to = Vec::new();
        for i in 0..MODULE_NOTES {
            module_from.push(format!(
                "implementation.note.n{}",
                FUNCTION_NOTES + FILE_NOTES + STRUCT_NOTES + i
            ));
            module_to.push(format!("go.fixture.m{i}"));
        }
        for (name, from, to) in [
            ("details_note_function.parquet", function_from, function_to),
            ("details_note_file.parquet", file_from, file_to),
            ("details_note_struct.parquet", struct_from, struct_to),
            ("details_note_module.parquet", module_from, module_to),
        ] {
            let n = from.len();
            apg::load::write_parquet(
                &dir.join(name),
                &[
                    ("from", apg::load::Col::Str(from)),
                    ("to", apg::load::Col::Str(to)),
                    ("properties", apg::load::Col::Str(vec!["{}".to_string(); n])),
                ],
            )
            .unwrap();
        }
        {
            let db = lbug::Database::new(&db_path, testutil::fixture_db_config()).unwrap();
            let conn = lbug::Connection::new(&db).unwrap();
            apg::load::copy_from(&conn, &dir).unwrap();
        }
        // Re-anchor the COPY-built DB's Scan row to the current git state (the
        // note files are untracked tree content at this point) so the session
        // write's freshness gate sees a fresh tree.
        let state = apg::git::git_state(&wt_apg);
        testutil::write_scan_meta(
            &wt_apg,
            state.sha.as_deref(),
            state.clean,
            "2026-09-07T00:00:00Z",
        );

        // Baseline: the COPY-built DB agrees with the tree.
        let before = apg::artifacts::probe::seed_authored_identity(&db_path).unwrap();
        let tree_before = apg::artifacts::probe::tree_authored_identity(&wt_apg).unwrap();
        assert_eq!(
            before, tree_before,
            "the COPY-written fixture must agree with the tree before any MERGE"
        );

        // The durable session write re-projection: the session write request's
        // apply_projection re-MERGEs every Note and Details row on its held
        // handle. It changes no row (same identities, same properties), so the
        // authored digest must not move.
        layers::write_project(&wt_apg, &notes, &[]).unwrap();
        drain_session_durable(&wt_apg);

        // Immediately after the re-projection the DB's authored digest must
        // still equal the tree's: no row changed.
        let seed_after = apg::artifacts::probe::seed_authored_identity(&db_path).unwrap();
        let tree_after = apg::artifacts::probe::tree_authored_identity(&wt_apg).unwrap();
        assert_eq!(
            seed_after, tree_after,
            "a Details MERGE projection must leave seed_authored_identity == tree_authored_identity"
        );

        testutil::remove(&repo);
    }

    /// A durable `details` (Note) and `implemented-by` (Component) claim whose
    /// code target is gone from the scanned graph is reconcilable through the
    /// write surface: `apg edge rm` removes each dangling claim from
    /// `apg/layers` without hand-editing the node files.
    ///
    /// The claims are authored through the CLI while the code target is still
    /// in the scanned graph; the code target then leaves the scan (the phase-01
    /// tolerance drops the claims from the built graph and leaves the durable
    /// node files intact) and the edge remove lands one commit per claim,
    /// dropping its out half from the source node file.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_rm_removes_a_dangling_details_and_implemented_by_claim() {
        const CLAIMED_CODE: &str = "go.fixture.mod.Store";
        const NOTE_FQN: &str = "implementation.note.dangling-note";
        const COMPONENT_FQN: &str = "solution.component.dangling-comp";

        let (wt_apg, repo, wt) = mutation_fixture("dangling-claims");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Every mutation below is a `--durable` write so each returns only after
        // its own durable step (node file + one commit), leaving the tree fresh
        // for the next write.
        let run = |args: &[&str]| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let assert_ok = |out: &std::process::Output, expected: &str, args: &[&str]| {
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected,
                "apg {args:?}"
            );
        };

        // Author both claims through the CLI while the code target is in the
        // scanned graph — no hand-written apg/layers node files.
        let add_note = ["node", "add", "implementation", "note", "dangling-note"];
        assert_ok(
            &run(&add_note),
            "Added node implementation.note.dangling-note",
            &add_note,
        );
        let add_details = ["edge", "add", "details", NOTE_FQN, CLAIMED_CODE];
        assert_ok(
            &run(&add_details),
            "Added edge details implementation.note.dangling-note -> go.fixture.mod.Store",
            &add_details,
        );
        // The solution-layer write needs the current `review:domain` predecessor.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let add_component = ["node", "add", "solution", "component", "dangling-comp"];
        assert_ok(
            &run(&add_component),
            "Added node solution.component.dangling-comp",
            &add_component,
        );
        let add_implemented = ["edge", "add", "implemented-by", COMPONENT_FQN, CLAIMED_CODE];
        assert_ok(
            &run(&add_implemented),
            "Added edge implemented-by solution.component.dangling-comp -> go.fixture.mod.Store",
            &add_implemented,
        );

        // The claimed code leaves the scanned graph: the scan tolerates the
        // dangling claims, drops them from the built graph, and leaves the
        // durable node files (the system of record) intact.
        wt_write(
            &wt,
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &[]),
        );
        wt_commit(&wt, &["code/seed.scan.jsonl"], "remove the claimed code");
        testutil::scan_checkout(&wt).unwrap();

        let db = ArtifactDb::open(&wt_apg).unwrap();
        let gone = db
            .q("MATCH (s:Struct {fqn: 'go.fixture.mod.Store'}) RETURN count(*)")
            .unwrap();
        assert_eq!(
            gone.lines().last().map(str::trim),
            Some("0"),
            "the claimed code must be gone from the scanned graph: {gone}"
        );
        let details_in_db = db
            .q("MATCH (:Note {fqn: 'implementation.note.dangling-note'})-[:Details]->(x) RETURN count(*)")
            .unwrap();
        assert_eq!(
            details_in_db.lines().last().map(str::trim),
            Some("0"),
            "the scan must drop the dangling details claim from the graph: {details_in_db}"
        );
        let implemented_in_db = db
            .q("MATCH (:Component {fqn: 'solution.component.dangling-comp'})-[:SpecImplementedBy]->(x) RETURN count(*)")
            .unwrap();
        assert_eq!(
            implemented_in_db.lines().last().map(str::trim),
            Some("0"),
            "the scan must drop the dangling implemented-by claim from the graph: {implemented_in_db}"
        );
        drop(db);

        let note = layers::read_node_file(&wt_apg, Layer::Implementation, "note", "dangling-note")
            .unwrap();
        assert!(
            note.out
                .iter()
                .any(|oe| oe.kind == "details" && oe.target == CLAIMED_CODE),
            "the scan must not rewrite the durable note claim: {note:?}"
        );
        let component =
            layers::read_node_file(&wt_apg, Layer::Solution, "component", "dangling-comp").unwrap();
        assert!(
            component
                .out
                .iter()
                .any(|oe| oe.kind == "implemented-by" && oe.target == CLAIMED_CODE),
            "the scan must not rewrite the durable component claim: {component:?}"
        );

        // `apg edge rm` reconciles the dangling details claim.
        let commits = testutil::commit_count(&wt);
        let rm_details = ["edge", "rm", "details", NOTE_FQN, CLAIMED_CODE];
        assert_ok(
            &run(&rm_details),
            "Removed edge details implementation.note.dangling-note -> go.fixture.mod.Store",
            &rm_details,
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the details rm must commit exactly once"
        );
        let note = layers::read_node_file(&wt_apg, Layer::Implementation, "note", "dangling-note")
            .unwrap();
        assert!(
            !note
                .out
                .iter()
                .any(|oe| oe.kind == "details" && oe.target == CLAIMED_CODE),
            "the rm must drop the note's dangling details out half: {note:?}"
        );

        // `apg edge rm` reconciles the dangling implemented-by claim too.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let rm_implemented = ["edge", "rm", "implemented-by", COMPONENT_FQN, CLAIMED_CODE];
        assert_ok(
            &run(&rm_implemented),
            "Removed edge implemented-by solution.component.dangling-comp -> go.fixture.mod.Store",
            &rm_implemented,
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 2,
            "the implemented-by rm must commit exactly once"
        );
        let component =
            layers::read_node_file(&wt_apg, Layer::Solution, "component", "dangling-comp").unwrap();
        assert!(
            !component
                .out
                .iter()
                .any(|oe| oe.kind == "implemented-by" && oe.target == CLAIMED_CODE),
            "the rm must drop the component's dangling implemented-by out half: {component:?}"
        );

        testutil::remove(&repo);
    }

    /// Deadlock regression: delete a code FQN a durable `details` claim names,
    /// then reconcile the claim through ordinary tooling. The scan completes
    /// (the finalizer drops the claim from the built graph with a diagnostic
    /// naming the source note, edge kind and missing target) and leaves the
    /// graph fresh, so `apg edge rm details` reconciles the claim in
    /// `apg/layers` without the stale-gate deadlock — no `spec drift` refusal
    /// from the scan and no `run apg scan before mutating` blocking the write.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn deleted_code_under_a_details_claim_reconciles_through_scan_and_edge_rm() {
        const CLAIMED_CODE: &str = "go.fixture.mod.Store";
        const NOTE_FQN: &str = "implementation.note.deadlock-note";

        let (wt_apg, repo, wt) = mutation_fixture("details-deadlock");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // Every mutation below is a `--durable` write so each returns only after
        // its own durable step (node file + one commit), leaving the tree fresh
        // for the next write.
        let run = |args: &[&str]| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // Author the claim through the CLI while the code target is still in
        // the scanned graph — no hand-written apg/layers node files.
        let add_note = [
            "node",
            "add",
            "implementation",
            "note",
            "deadlock-note",
            "--durable",
        ];
        let out = run(&add_note);
        assert!(
            out.status.success(),
            "apg {add_note:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let add_details = [
            "edge",
            "add",
            "details",
            NOTE_FQN,
            CLAIMED_CODE,
            "--durable",
        ];
        let out = run(&add_details);
        assert!(
            out.status.success(),
            "apg {add_details:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Delete the claimed code FQN.
        wt_write(
            &wt,
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &[]),
        );
        wt_commit(
            &wt,
            &["code/seed.scan.jsonl"],
            "delete the details-claimed code",
        );

        // The scan must complete over the dangling claim and report the dropped
        // claim in its diagnostic.
        testutil::scan_checkout(&wt).expect("apg scan must complete over a dangling details claim");
        let log = std::fs::read_to_string(wt_apg.join(specs::TRANS).join("apg-frontend.log"))
            .expect("the scan writes apg-frontend.log");
        let diagnostic = format!(
            "dropped authored details edge from {NOTE_FQN} to missing code target {CLAIMED_CODE}"
        );
        assert!(
            log.contains(&diagnostic),
            "apg-frontend.log must report the dropped details edge: {log}"
        );
        assert!(
            apg::git::is_fresh(&wt_apg),
            "the scan must leave the graph fresh so the write gate never deadlocks on `run apg scan before mutating`"
        );

        {
            // `is_fresh` above lazily started the live session; close it under
            // session.lock before opening the worktree database in-process.
            let _guard = apg::session::RebuildGuard::acquire(&wt_apg).unwrap();
            let db = ArtifactDb::open(&wt_apg).unwrap();
            let gone = db
                .q("MATCH (s:Struct {fqn: 'go.fixture.mod.Store'}) RETURN count(*)")
                .unwrap();
            assert_eq!(
                gone.lines().last().map(str::trim),
                Some("0"),
                "the claimed code must be gone from the scanned graph: {gone}"
            );
            let details_in_db = db
                .q("MATCH (:Note {fqn: 'implementation.note.deadlock-note'})-[:Details]->(x) RETURN count(*)")
                .unwrap();
            assert_eq!(
                details_in_db.lines().last().map(str::trim),
                Some("0"),
                "the scan must drop the dangling details claim from the graph: {details_in_db}"
            );
            drop(db);
        }

        // The durable node file (the system of record) still carries the claim.
        let note = layers::read_node_file(&wt_apg, Layer::Implementation, "note", "deadlock-note")
            .unwrap();
        assert!(
            note.out
                .iter()
                .any(|oe| oe.kind == "details" && oe.target == CLAIMED_CODE),
            "the scan must not rewrite the durable note claim: {note:?}"
        );

        // `apg edge rm` reconciles the claim without any stale-gate refusal.
        let commits = testutil::commit_count(&wt);
        let rm_details = ["edge", "rm", "details", NOTE_FQN, CLAIMED_CODE, "--durable"];
        let out = run(&rm_details);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "apg {rm_details:?} must reconcile the details claim: {stderr}"
        );
        assert!(
            !stderr.contains("graph is stale")
                && !stderr.contains("run `apg scan` before mutating"),
            "the reconciliation must not be blocked by the stale gate: {stderr}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "Removed edge details implementation.note.deadlock-note -> go.fixture.mod.Store",
            "the rm must report the removed claim"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the details rm must commit exactly once"
        );
        let note = layers::read_node_file(&wt_apg, Layer::Implementation, "note", "deadlock-note")
            .unwrap();
        assert!(
            !note
                .out
                .iter()
                .any(|oe| oe.kind == "details" && oe.target == CLAIMED_CODE),
            "the rm must drop the note's dangling details out half: {note:?}"
        );

        testutil::remove(&repo);
    }
}
