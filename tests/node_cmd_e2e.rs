mod common;

use apg::artifacts::ArtifactDb;
use apg::layers::{self, InEdge, Layer, NodeFile, OutEdge, fqn};
use apg::node_cmd::*;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo, av, spawn_apg};
use common::{with_cwd, wt_commit};
use std::collections::{BTreeMap, BTreeSet};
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
    // Canonical layout root: the in-process fixtures and the session they
    // lazily start must address the same `apg_root` spelling as the CLI's
    // `current_dir()`-derived root (macOS `/var` → `/private/var`), so client
    // delete paths match the server's `node_file_path`.
    let wt_apg = wt.join(specs::LAYOUT).canonicalize().unwrap();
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
    let worktree = repo.project_worktree_dir("foo").canonicalize().unwrap();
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
    let wt_apg = wt.join(specs::LAYOUT).canonicalize().unwrap();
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

/// Asserts a mutation refusal is the unified project-context one: the
/// `mutation refused — ` prefix, naming branch `main` (the repo's default
/// branch) and the `apg project start` fix, and NEVER any of `preempted` — the
/// downstream errors the positional guard must precede (the absent-database
/// scan remedy, an absent node/edge).
fn assert_refused_on_main(out: &std::process::Output, argv: &[&str], preempted: &[&str]) {
    assert!(!out.status.success(), "{argv:?} must refuse on main");
    let msg = String::from_utf8_lossy(&out.stderr);
    // The CLI prefixes `apg: `; the message itself begins with the unified
    // refusal prefix.
    let refusal = msg.strip_prefix("apg: ").unwrap_or(&msg);
    assert!(
        refusal.starts_with("mutation refused — "),
        "{argv:?}: {msg}"
    );
    assert!(msg.contains("branch `main`"), "{argv:?}: {msg}");
    assert!(msg.contains("apg project start"), "{argv:?}: {msg}");
    for preempted in preempted {
        assert!(
            !msg.contains(preempted),
            "{argv:?} must refuse context, never `{preempted}`: {msg}"
        );
    }
}

/// Asserts a refused mutation left no durable trace: no file under
/// `apg/layers/` and no commit on `checkout`.
fn assert_no_durable_trace(apg_root: &Path, checkout: &Path, before_commits: usize) {
    let layers_dir = apg_root.join(layers::LAYERS_DIR);
    assert!(
        !layers_dir.exists() || std::fs::read_dir(&layers_dir).unwrap().next().is_none(),
        "a refused mutation must not write apg/layers"
    );
    assert_eq!(
        testutil::commit_count(checkout),
        before_commits,
        "a refused mutation must not create a commit"
    );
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

/// The in-process command wrappers queue their change on the live session
/// (a `durable: false` write); drain the durable barrier so the node files and
/// commit have landed before the caller inspects disk or git.
fn node_add_durable(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    node_add(apg_root, args)?;
    drain_session_durable(apg_root);
    Ok(())
}

fn node_update_durable(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    node_update(apg_root, args)?;
    drain_session_durable(apg_root);
    Ok(())
}

fn edge_add_durable(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    edge_add(apg_root, args)?;
    drain_session_durable(apg_root);
    Ok(())
}

fn edge_update_durable(apg_root: &Path, args: &[String]) -> anyhow::Result<()> {
    edge_update(apg_root, args)?;
    drain_session_durable(apg_root);
    Ok(())
}

/// e2e tier -- real I/O: every test here drives real git repos, node-file
/// writes, `db.lbug` reads or spawned `apg` processes. Each is `#[ignore]`d,
/// so a plain `cargo test` never runs one; the only entry point is the named
/// guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// R17 VI (write half): `apg node add` and `apg edge add` never create or
    /// modify `apg/specs/` or `apg/notes/`. Pre-existing committed legacy
    /// files stay byte-identical through node and edge mutations, and no new
    /// file appears beside them — the mutations land in `apg/layers/` + the
    /// branch DB only.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_and_edge_mutations_leave_pre_existing_legacy_files_untouched() {
        let repo = Repo::new("nodecmd-vi-unwritten");
        let wt = repo.start_project("foo");
        let wt_apg = wt.join(specs::LAYOUT).canonicalize().unwrap();
        register_fixture_project(&repo);
        // Committed legacy durable files with sentinel content.
        std::fs::create_dir_all(wt_apg.join("specs")).unwrap();
        std::fs::create_dir_all(wt_apg.join("notes")).unwrap();
        std::fs::write(wt_apg.join("specs").join("foo.jsonl"), "SENTINEL SPEC\n").unwrap();
        std::fs::write(
            wt_apg.join("notes").join("fixture.mod.jsonl"),
            "SENTINEL NOTE\n",
        )
        .unwrap();
        wt_write(
            &wt,
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        wt_commit(
            &wt,
            &[
                "code/seed.scan.jsonl",
                "apg/specs/foo.jsonl",
                "apg/notes/fixture.mod.jsonl",
            ],
            "seed code + legacy durable files",
        );
        testutil::scan_checkout(&wt).unwrap();

        // `apg node add` twice, then `apg edge add` once (the command shapes).
        // The requirements-only sequence needs one issuance: `review:global`
        // folds the untouched global layer and stays current.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(&wt_apg, &[node("requirements", "requirement", "r1")], &[]).unwrap();
        drain_session_durable(&wt_apg);
        layers::write_project(&wt_apg, &[node("requirements", "requirement", "r2")], &[]).unwrap();
        drain_session_durable(&wt_apg);
        let mut src =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        src.out.push(OutEdge {
            kind: "contains".to_string(),
            target: "requirements.requirement.r2".to_string(),
            properties: BTreeMap::new(),
        });
        let mut dst =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r2").unwrap();
        dst.in_edges.push(InEdge {
            kind: "contains".to_string(),
            source: "requirements.requirement.r1".to_string(),
            properties: BTreeMap::new(),
        });
        layers::write_project(&wt_apg, &[src, dst], &[]).unwrap();
        drain_session_durable(&wt_apg);

        // The legacy files are byte-identical, and nothing new appeared.
        assert_eq!(
            std::fs::read_to_string(wt_apg.join("specs").join("foo.jsonl")).unwrap(),
            "SENTINEL SPEC\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt_apg.join("notes").join("fixture.mod.jsonl")).unwrap(),
            "SENTINEL NOTE\n"
        );
        assert_eq!(
            std::fs::read_dir(wt_apg.join("specs")).unwrap().count(),
            1,
            "apg/specs must not gain files"
        );
        assert_eq!(
            std::fs::read_dir(wt_apg.join("notes")).unwrap().count(),
            1,
            "apg/notes must not gain files"
        );
        testutil::remove(&repo);
    }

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

    /// A `--durable` `apg edge add` writes BOTH endpoint files through the live
    /// session — the out half in
    /// the source's file, the matching in half in the target's, with identical
    /// properties — keeping the store pairing-consistent, landing the edge in
    /// the branch DB, and making exactly one commit for the one logical
    /// mutation.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_add_writes_both_endpoint_files() {
        let (wt_apg, repo, wt) = mutation_fixture("edge-add");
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
        // A `requires` edge from a Stakeholder to a Requirement is the minimal
        // whole-model-valid authored edge (SPEC §8.1): it roots the Requirement
        // and satisfies the Stakeholder's `requires` minimum.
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

        // Both halves landed on disk: out in the source's file, in in the
        // target's, with matching kind/endpoints and identical properties.
        let src_back =
            layers::read_node_file(&wt_apg, Layer::Requirements, "stakeholder", "owner").unwrap();
        let dst_back =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(src_back.out.len(), 1);
        assert_eq!(src_back.out[0].kind, "requires");
        assert_eq!(src_back.out[0].target, "requirements.requirement.r1");
        assert_eq!(dst_back.in_edges.len(), 1);
        assert_eq!(dst_back.in_edges[0].kind, "requires");
        assert_eq!(
            dst_back.in_edges[0].source,
            "requirements.stakeholder.owner"
        );
        assert_eq!(
            src_back.out[0].properties, dst_back.in_edges[0].properties,
            "the out half and its matching in half must carry identical properties"
        );

        // The store stays pairing-consistent.
        layers::check_edge_pairing(&layers::read_existing_nodes(&wt_apg).unwrap()).unwrap();

        // Exactly ONE commit for the edge's one logical durable write (the two
        // node adds above each made their own).
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 3,
            "each invocation must land exactly one commit"
        );

        // The edge is in the live session's held branch DB.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let out = db
        .q("MATCH (a:Stakeholder {fqn: 'requirements.stakeholder.owner'})-[:Requires]->(b:Requirement {fqn: 'requirements.requirement.r1'}) RETURN count(*)")
        .unwrap();
        assert_eq!(
            out.lines().last().map(str::trim),
            Some("1"),
            "the Requires edge must be in the branch DB: {out}"
        );
        drop(db);
        testutil::remove(&repo);
    }

    /// Authored `uses` (Person→Component) and `calls` (Service→Service) edges
    /// survive the write-through re-merge: `artifacts::edge_merge` maps both
    /// record kinds and the merge guard admits their rel pairs, so the branch
    /// DB shows them exactly like a full scan would. Neither record kind is
    /// dropped.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_add_lands_authored_uses_and_calls_in_the_branch_db() {
        let (wt_apg, repo, _wt) = mutation_fixture("authored-edges");
        // `apg node add` × 4: a Person + Component (the `uses` pair) and two
        // Services (the `calls` pair).
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(
            &wt_apg,
            &[
                node("solution", "person", "alice"),
                node("solution", "component", "portal"),
                node("domain", "service", "svc-a"),
                node("domain", "service", "svc-b"),
            ],
            &[],
        )
        .unwrap();
        drain_session_durable(&wt_apg);

        // `apg edge add uses solution.person.alice solution.component.portal`
        // and `apg edge add calls domain.service.svc-a domain.service.svc-b` —
        // both halves of each edge in one mutation.
        let mut person =
            layers::read_node_file(&wt_apg, Layer::Solution, "person", "alice").unwrap();
        person.out.push(OutEdge {
            kind: "uses".to_string(),
            target: "solution.component.portal".to_string(),
            properties: BTreeMap::new(),
        });
        let mut component =
            layers::read_node_file(&wt_apg, Layer::Solution, "component", "portal").unwrap();
        component.in_edges.push(InEdge {
            kind: "uses".to_string(),
            source: "solution.person.alice".to_string(),
            properties: BTreeMap::new(),
        });
        let mut svc_a = layers::read_node_file(&wt_apg, Layer::Domain, "service", "svc-a").unwrap();
        svc_a.out.push(OutEdge {
            kind: "calls".to_string(),
            target: "domain.service.svc-b".to_string(),
            properties: BTreeMap::new(),
        });
        let mut svc_b = layers::read_node_file(&wt_apg, Layer::Domain, "service", "svc-b").unwrap();
        svc_b.in_edges.push(InEdge {
            kind: "calls".to_string(),
            source: "domain.service.svc-a".to_string(),
            properties: BTreeMap::new(),
        });
        // The first write staled the domain and requirements names the second
        // solution+domain write needs.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(&wt_apg, &[person, component, svc_a, svc_b], &[]).unwrap();
        drain_session_durable(&wt_apg);

        // Both authored edges are in the live session's held branch DB after
        // the write-through re-merge.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let uses = db
        .q("MATCH (p:Person {fqn: 'solution.person.alice'})-[:Uses]->(s:Component {fqn: 'solution.component.portal'}) RETURN count(*)")
        .unwrap();
        assert_eq!(
            uses.lines().last().map(str::trim),
            Some("1"),
            "the authored Uses edge must survive the write-through re-merge: {uses}"
        );
        let calls = db
        .q("MATCH (a:Service {fqn: 'domain.service.svc-a'})-[:Calls]->(b:Service {fqn: 'domain.service.svc-b'}) RETURN count(*)")
        .unwrap();
        assert_eq!(
            calls.lines().last().map(str::trim),
            Some("1"),
            "the authored Calls edge must survive the write-through re-merge: {calls}"
        );
        drop(db);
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

    /// Reads see the node files: `read_existing_nodes` returns every written
    /// node; `read_node_file`/`node_file_path` resolve the identity.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn reads_see_the_node_files() {
        let (wt_apg, repo, _wt) = node_store_fixture("reads");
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
        let mut ent = node("domain", "entity", "customer");
        ent.properties
            .insert("kind".to_string(), "entity".to_string());
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(
            &wt_apg,
            &[node("requirements", "requirement", "r1"), ent],
            &[],
        )
        .unwrap();
        drain_session_durable(&wt_apg);

        let all = layers::read_existing_nodes(&wt_apg).unwrap();
        assert_eq!(all.len(), 2);
        let fqns: BTreeSet<String> = all
            .iter()
            .map(|n| fqn(resolve_layer(&n.layer).unwrap(), &n.node_type, &n.name))
            .collect();
        assert!(fqns.contains("requirements.requirement.r1"));
        assert!(fqns.contains("domain.entity.customer"));
        let path = layers::node_file_path(&wt_apg, Layer::Domain, "entity", "customer");
        assert!(path.exists(), "{} must exist", path.display());
        let back = layers::read_node_file(&wt_apg, Layer::Domain, "entity", "customer").unwrap();
        assert_eq!(back.name, "customer");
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

    /// Strict node surface against a real repo/branch DB: `node add` refuses an
    /// existing FQN (naming update/rm) and writes nothing; `node update` is
    /// edge-preserving (body/properties merge, incident edges identical) and is
    /// refused when the node is absent.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_add_refuses_existing_and_node_update_preserves_edges() {
        let (wt_apg, repo, _wt) = node_store_fixture("node-strict");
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
        // Author r1 --contains--> r2 through the real CLI arms.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        node_add_durable(&wt_apg, &av(&["requirements", "requirement", "r1"])).unwrap();
        node_add_durable(&wt_apg, &av(&["requirements", "requirement", "r2"])).unwrap();
        edge_add_durable(
            &wt_apg,
            &av(&[
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            ]),
        )
        .unwrap();
        let before =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(before.out.len(), 1);
        let path = layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "r1");
        let bytes_before = std::fs::read_to_string(&path).unwrap();

        // Re-adding r1 is refused, naming both follow-ups; nothing is written.
        let err =
            node_add_durable(&wt_apg, &av(&["requirements", "requirement", "r1"])).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg node update"), "{msg}");
        assert!(msg.contains("apg node rm"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            bytes_before,
            "a refused re-add must write nothing"
        );

        // node update: body + merged property; every incident edge is identical.
        node_update_durable(
            &wt_apg,
            &av(&[
                "requirements",
                "requirement",
                "r1",
                "--body",
                "updated body",
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        let after =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(after.body, "updated body");
        assert_eq!(after.properties.get("a").map(String::as_str), Some("1"));
        assert_eq!(
            after.out, before.out,
            "out-edges must survive a node update"
        );
        assert_eq!(
            after.in_edges, before.in_edges,
            "in-edges must survive a node update"
        );

        // Updating an absent node is refused.
        let err = node_update_durable(&wt_apg, &av(&["requirements", "requirement", "ghost"]))
            .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        testutil::remove(&repo);
    }

    /// Strict edge surface against a real repo/branch DB: `edge add` refuses an
    /// identical `(kind, from, to)`; `edge update` rewrites the source out-half
    /// AND the target in-half to the same MERGEd property map, with an explicit
    /// `--unset-property` the only way to drop a key.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_add_refuses_duplicate_and_edge_update_merges_both_halves() {
        let (wt_apg, repo, _wt) = node_store_fixture("edge-strict");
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
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        node_add_durable(&wt_apg, &av(&["requirements", "requirement", "r1"])).unwrap();
        node_add_durable(&wt_apg, &av(&["requirements", "requirement", "r2"])).unwrap();
        edge_add_durable(
            &wt_apg,
            &av(&[
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
                "--property",
                "a=0",
                "--property",
                "b=2",
            ]),
        )
        .unwrap();

        // A duplicate triple is refused, naming both follow-ups; both halves
        // still number exactly one.
        let err = edge_add_durable(
            &wt_apg,
            &av(&[
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            ]),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg edge update"), "{msg}");
        assert!(msg.contains("apg edge rm"), "{msg}");
        let r1 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        let r2 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r2").unwrap();
        assert_eq!(r1.out.len(), 1, "the duplicate must not add an out-half");
        assert_eq!(
            r2.in_edges.len(),
            1,
            "the duplicate must not add an in-half"
        );

        // edge update --property a=1 MERGEs on BOTH halves: {a:1,b:2}.
        edge_update_durable(
            &wt_apg,
            &av(&[
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        let r1 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        let r2 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r2").unwrap();
        let expect = BTreeMap::from([
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        assert_eq!(r1.out[0].properties, expect);
        assert_eq!(
            r2.in_edges[0].properties, expect,
            "the target in-half must carry the same map"
        );

        // --unset-property b drops exactly b on both halves: {a:1}.
        edge_update_durable(
            &wt_apg,
            &av(&[
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
                "--unset-property",
                "b",
            ]),
        )
        .unwrap();
        let r1 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        let r2 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r2").unwrap();
        let expect = BTreeMap::from([("a".to_string(), "1".to_string())]);
        assert_eq!(r1.out[0].properties, expect);
        assert_eq!(r2.in_edges[0].properties, expect);

        // Omitting --unset-property keeps every key.
        edge_update_durable(
            &wt_apg,
            &av(&[
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
                "--property",
                "c=3",
            ]),
        )
        .unwrap();
        let r1 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(r1.out[0].properties.get("a").map(String::as_str), Some("1"));
        assert_eq!(r1.out[0].properties.get("c").map(String::as_str), Some("3"));

        // Updating an absent edge is refused.
        let err = edge_update_durable(
            &wt_apg,
            &av(&[
                "driven-by",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            ]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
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

    /// The strict node/edge UPDATE sweep through the top-level
    /// `cmd_node`/`cmd_edge` DISPATCH, each call a `--durable` session write.
    ///
    /// The setup writes the r0 -> r1 -> r2 fixture once; every dispatch call
    /// below is a separate `--durable` write request to the worktree's live
    /// session that returns only after its durable step has committed once.
    /// Every update is edge-preserving:
    /// the node update MERGEs body/properties without dropping a key (only an
    /// explicit `--unset-property` drops one) and keeps r1's out- and in-halves;
    /// the edge update MERGEs/un-sets the same map onto BOTH halves.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_node_and_edge_update_preserve_edges_through_dispatch() {
        let (wt_apg, repo, wt) = node_store_fixture("dispatch-strict");

        // r1 carries its own properties + one in-edge (r0 -> r1) and one
        // out-edge (r1 -> r2) so a node update can be checked edge-for-edge.
        // A Stakeholder requiring r0 roots the whole r0 -> r1 -> r2 requirement
        // chain (via `contains` decomposition), keeping the seeded model
        // whole-model-valid (SPEC §8.1). Setup is written directly through the
        // layer primitive; the strict updates under test are the dispatch calls
        // below.
        let mut owner = node("requirements", "stakeholder", "owner");
        owner.out = vec![OutEdge {
            kind: "requires".to_string(),
            target: "requirements.requirement.r0".to_string(),
            properties: BTreeMap::new(),
        }];
        let mut r0 = node("requirements", "requirement", "r0");
        r0.out = vec![OutEdge {
            kind: "contains".to_string(),
            target: "requirements.requirement.r1".to_string(),
            properties: BTreeMap::new(),
        }];
        r0.in_edges = vec![
            InEdge {
                kind: "requires".to_string(),
                source: "requirements.stakeholder.owner".to_string(),
                properties: BTreeMap::new(),
            },
            InEdge {
                kind: "driven-by".to_string(),
                source: "domain.service.svc".to_string(),
                properties: BTreeMap::new(),
            },
        ];
        let mut r1 = node("requirements", "requirement", "r1");
        r1.properties = BTreeMap::from([
            ("a".to_string(), "0".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        r1.out = vec![OutEdge {
            kind: "contains".to_string(),
            target: "requirements.requirement.r2".to_string(),
            properties: BTreeMap::new(),
        }];
        r1.in_edges = vec![
            InEdge {
                kind: "contains".to_string(),
                source: "requirements.requirement.r0".to_string(),
                properties: BTreeMap::new(),
            },
            InEdge {
                kind: "driven-by".to_string(),
                source: "domain.service.svc".to_string(),
                properties: BTreeMap::new(),
            },
        ];
        let mut r2 = node("requirements", "requirement", "r2");
        r2.in_edges = vec![
            InEdge {
                kind: "contains".to_string(),
                source: "requirements.requirement.r1".to_string(),
                properties: BTreeMap::new(),
            },
            InEdge {
                kind: "driven-by".to_string(),
                source: "domain.service.svc".to_string(),
                properties: BTreeMap::new(),
            },
        ];
        // Whole-model completion (SPEC §8.1/§3.4): a Service driven-by each of
        // r0/r1/r2, contained by a leaf Group and realised by a Component that
        // is-role's a Role (applies-to=component).
        let mut svc = node("domain", "service", "svc");
        svc.out = vec![
            OutEdge {
                kind: "driven-by".to_string(),
                target: "requirements.requirement.r0".to_string(),
                properties: BTreeMap::new(),
            },
            OutEdge {
                kind: "driven-by".to_string(),
                target: "requirements.requirement.r1".to_string(),
                properties: BTreeMap::new(),
            },
            OutEdge {
                kind: "driven-by".to_string(),
                target: "requirements.requirement.r2".to_string(),
                properties: BTreeMap::new(),
            },
        ];
        svc.in_edges = vec![
            InEdge {
                kind: "contains".to_string(),
                source: "domain.group.grp".to_string(),
                properties: BTreeMap::new(),
            },
            InEdge {
                kind: "realises".to_string(),
                source: "solution.component.cmp".to_string(),
                properties: BTreeMap::new(),
            },
        ];
        let mut grp = node("domain", "group", "grp");
        grp.out = vec![OutEdge {
            kind: "contains".to_string(),
            target: "domain.service.svc".to_string(),
            properties: BTreeMap::new(),
        }];
        let mut cmp = node("solution", "component", "cmp");
        cmp.out = vec![
            OutEdge {
                kind: "realises".to_string(),
                target: "domain.service.svc".to_string(),
                properties: BTreeMap::new(),
            },
            OutEdge {
                kind: "is-role".to_string(),
                target: "solution.role.rl".to_string(),
                properties: BTreeMap::new(),
            },
        ];
        let mut rl = node("solution", "role", "rl");
        rl.properties
            .insert("applies-to".to_string(), "component".to_string());
        rl.in_edges = vec![InEdge {
            kind: "is-role".to_string(),
            source: "solution.component.cmp".to_string(),
            properties: BTreeMap::new(),
        }];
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
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(&wt_apg, &[owner, r0, r1, r2, svc, grp, cmp, rl], &[]).unwrap();
        drain_session_durable(&wt_apg);
        testutil::scan_checkout(&wt).unwrap();

        let before =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(before.out.len(), 1, "one out-edge before the update");
        assert_eq!(before.in_edges.len(), 2, "two in-edges before the update");
        let commits_before = testutil::commit_count(&wt);

        // `node update --body` + `--property a=1` MERGEs {a:1,b:2} and keeps
        // every incident edge identical.
        with_cwd(&wt, || {
            cmd_node(&av(&[
                "update",
                "requirements",
                "requirement",
                "r1",
                "--body",
                "updated",
                "--property",
                "a=1",
                "--durable",
            ]))
        })
        .unwrap();
        // Only the explicit `--unset-property b` drops b.
        with_cwd(&wt, || {
            cmd_node(&av(&[
                "update",
                "requirements",
                "requirement",
                "r1",
                "--unset-property",
                "b",
                "--durable",
            ]))
        })
        .unwrap();

        // A duplicate `(kind, from, to)` is refused, naming update/rm; no half
        // is duplicated. The setup edge is on disk, so the next invocation's
        // committed read refuses.
        let edge = av(&[
            "add",
            "contains",
            "requirements.requirement.r1",
            "requirements.requirement.r2",
            "--durable",
        ]);
        let err = with_cwd(&wt, || cmd_edge(&edge).unwrap_err());
        let msg = err.to_string();
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg edge update"), "{msg}");
        assert!(msg.contains("apg edge rm"), "{msg}");

        // `edge update --property` MERGEs the same map onto BOTH halves.
        with_cwd(&wt, || {
            cmd_edge(&av(&[
                "update",
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
                "--property",
                "a=1",
                "--property",
                "b=2",
                "--durable",
            ]))
        })
        .unwrap();
        // The explicit unset reaches both halves too.
        with_cwd(&wt, || {
            cmd_edge(&av(&[
                "update",
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
                "--unset-property",
                "b",
                "--durable",
            ]))
        })
        .unwrap();

        // The four successful `--durable` dispatch writes each completed their
        // own durable step and commit (the refused duplicate landed none).
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 4,
            "each successful durable write must land exactly one commit"
        );

        // The node update landed: body/properties merged — only the explicit
        // unset dropped a key — and r1's incident edges SURVIVED it.
        let after =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        assert_eq!(after.body, "updated");
        assert_eq!(after.properties.get("a").map(String::as_str), Some("1"));
        assert_eq!(
            after.properties.get("b"),
            None,
            "b was explicitly unset; omitting --unset-property never drops a key"
        );
        assert_eq!(after.out.len(), 1, "out-edge survives a node update");
        assert_eq!(after.out[0].kind, before.out[0].kind);
        assert_eq!(after.out[0].target, before.out[0].target);
        assert_eq!(after.in_edges.len(), 2, "in-edges survive a node update");
        assert_eq!(after.in_edges[0].kind, before.in_edges[0].kind);
        assert_eq!(after.in_edges[0].source, before.in_edges[0].source);

        // The refused duplicate added no half; the edge update MERGEd
        // {a:1,b:2} then unset b, so BOTH halves carry the identical {a:1}.
        let r1 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r1").unwrap();
        let r2 = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "r2").unwrap();
        assert_eq!(r1.out.len(), 1, "the duplicate must not add an out-half");
        assert_eq!(
            r2.in_edges.len(),
            2,
            "the duplicate must not add an in-half"
        );
        let expect = BTreeMap::from([("a".to_string(), "1".to_string())]);
        assert_eq!(r1.out[0].properties, expect, "source out-half map");
        assert_eq!(
            r2.in_edges[0].properties, expect,
            "target in-half carries the identical map"
        );

        testutil::remove(&repo);
    }

    /// A parallel burst of N separate `apg edge add --durable` invocations all
    /// queue on the worktree's live session: its single connection dispatches
    /// them in order, so every writer takes its turn, none fails, and no
    /// update is lost. After the burst the shared hub carries exactly N
    /// distinct out-edges — the serial application — landed one commit per
    /// durable write, and the branch DB equals that serial store.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn concurrent_writers_queue_and_lose_no_update() {
        const N: usize = 8;
        let (wt_apg, repo, wt) = mutation_fixture("concurrent-writers");
        setup_hub_and_leaves(&wt, N);
        let home = repo.root.join("home");
        let before_commits = testutil::commit_count(&wt);

        // A parallel burst of N separate `apg edge add --durable` processes:
        // the live session serialises their writes on its one connection
        // queue, so zero failures is the no-lock-error / no-lost-update
        // evidence.
        let failures = run_edge_burst(&wt, &home, N);
        assert!(
            failures.is_empty(),
            "the burst lost {} of {N} mutations: {failures:?}",
            failures.len()
        );

        // Durable now: the hub carries exactly N distinct out-edges — one per
        // leaf, no duplicate and no lost update — landed one commit per
        // durable write.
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
            "the burst must carry exactly one edge to each leaf"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + N,
            "each queued durable write must land exactly one commit"
        );

        // Store == serial application, visible in the live session's DB.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let q = db
        .q("MATCH (:Requirement {fqn: 'requirements.requirement.hub'})-[:Contains]->(b) RETURN count(*)")
        .unwrap();
        assert_eq!(q.lines().last().map(str::trim), Some("8"), "{q}");
        drop(db);
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );
        testutil::remove(&repo);
    }

    /// Every `--durable` mutation is visible to a SEPARATE reader as soon as
    /// its invocation returns: the write attaches to the worktree's live
    /// session, which applies it to its held connection and completes its
    /// durable step (node file plus exactly one commit) before replying. Each
    /// durable write's step runs once, never amortized across mutations, and
    /// the live session stays discoverable.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn per_invocation_writes_are_visible_immediately_and_never_amortized() {
        const N: usize = 4;
        let (wt_apg, repo, wt) = mutation_fixture("per-invocation-visible");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&wt);

        for i in 0..N {
            let name = format!("visible-{i}");
            let add = testutil::ApgCommand::new(&[
                "node",
                "add",
                "global",
                "constraint",
                name.as_str(),
                "--durable",
            ])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
            assert!(
                add.status.success(),
                "mutation {i}: {}",
                String::from_utf8_lossy(&add.stderr)
            );

            // Durable on return: the node file exists and exactly one commit
            // landed for this durable write.
            assert!(
                layers::node_file_path(&wt_apg, Layer::Global, "constraint", &name).exists(),
                "mutation {i} must write its node file in its own durable step"
            );
            assert_eq!(
                testutil::commit_count(&wt),
                before_commits + i + 1,
                "mutation {i} must land exactly one commit"
            );

            // A SEPARATE reader sees the mutation as soon as it returns.
            let query =
                format!("MATCH (n:Constraint {{fqn: 'global.constraint.{name}'}}) RETURN count(n)");
            let q = testutil::spawn_apg(&["query", query.as_str()], &wt);
            assert!(
                q.status.success(),
                "read {i}: {}",
                String::from_utf8_lossy(&q.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&q.stdout)
                    .lines()
                    .last()
                    .map(str::trim),
                Some("1"),
                "mutation {i} must be visible immediately"
            );
        }

        // N durable writes, N commits, N durable node files — no amortized
        // run, and the live session stays attached.
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + N,
            "each durable write must commit its own mutation"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );
        testutil::remove(&repo);
    }

    /// A repeated `node add` is still NOT an implicit upsert: there is no
    /// at-most-once client id and no cached reply to hide the second call, so
    /// the second invocation re-runs the strict existence check, refuses, and
    /// writes nothing. The first invocation's write stays exactly once.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_repeated_node_add_is_refused_never_an_implicit_upsert() {
        let (wt_apg, repo, wt) = mutation_fixture("repeated-add");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&wt);

        let args = ["node", "add", "global", "constraint", "once", "--durable"];
        let first = testutil::ApgCommand::new(&args)
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&first.stdout).trim(),
            "Added node global.constraint.once"
        );
        let path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "once");
        assert!(path.exists());
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(testutil::commit_count(&wt), before_commits + 1);

        // The repeated invocation refuses: the add is never an implicit upsert.
        let replay = testutil::ApgCommand::new(&args)
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            !replay.status.success(),
            "a repeated node add must be refused"
        );
        let msg = String::from_utf8_lossy(&replay.stderr);
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("apg node update"), "{msg}");
        assert!(msg.contains("apg node rm"), "{msg}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "a refused re-add must write nothing"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "a refused re-add must not create a commit"
        );

        // The node was present exactly once throughout.
        let count = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.once'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            count.status.success(),
            "query: {}",
            String::from_utf8_lossy(&count.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&count.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the refused re-add must not duplicate the node"
        );

        testutil::remove(&repo);
    }

    /// `apg scan` and `apg project merge` run between writes with no session to
    /// save or end: a completed `--durable` write's durable step refreshes the
    /// Scan row, so `apg scan` takes its content-identity freshness fast path
    /// and succeeds; the merge path proceeds to the fixture's unrelated
    /// missing-plan refusal. Running the scan creates no commit.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn scan_and_merge_run_between_writes() {
        let (_wt_apg, repo, wt) = mutation_fixture("scan-merge-between");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&wt);

        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "between",
            "--body",
            "written between scans",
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
            testutil::commit_count(&wt),
            before_commits + 1,
            "the write must land exactly one commit"
        );

        // `apg scan` runs between writes: no save/end is needed.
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
            before_commits + 1,
            "a scan between writes must not create a commit"
        );

        // `apg project merge` is never blocked by a session gate; it proceeds
        // to the fixture's unrelated missing-plan refusal.
        let merge = testutil::ApgCommand::new(&["project", "merge", "foo"])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .output();
        let merge_err = String::from_utf8_lossy(&merge.stderr);
        assert!(
            !merge_err.to_lowercase().contains("session"),
            "merge must not be blocked by a session gate: {merge_err}"
        );

        // And a second scan still runs after the merge attempt.
        let scan_after = testutil::ApgCommand::new(&["scan", wt.to_str().unwrap()])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            scan_after.status.success(),
            "scan must run after the merge attempt: {}",
            String::from_utf8_lossy(&scan_after.stderr)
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
        const N: usize = 8;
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
            assert_eq!(q.lines().last().map(str::trim), Some("8"), "{q}");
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
    /// writes share the worktree's one live session queue. A non-durable
    /// `node add` applies to the session's held connection, queues its durable
    /// step (node-file serialisation and one commit), and returns before that
    /// step runs; a following `apg query` attaches to the same session and is
    /// queued behind the apply, observing the complete applied state — never a
    /// partial, mixed or empty result and never an error.
    ///
    /// A durable session read (`durable: true`) is the barrier: it drains the
    /// pending write's durable step — node file plus exactly one commit —
    /// before replying. A following `--durable` CLI write is then accepted over
    /// the fresh tree and commits its own durable step. All durable points
    /// agree with `apg/layers` and git HEAD, and the live session stays
    /// discoverable.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn acceptance_model_c_read_during_write_observes_a_complete_committed_state() {
        let (wt_apg, repo, wt) = mutation_fixture("model-c-read-during-write");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let constraint = |name: &str| format!("global.constraint.{name}");

        // A durable prior state through the live session, so there is a
        // complete state for a concurrent read to observe while the write
        // under test runs.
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

        // --- A non-durable write: applied first, durable step queued --------
        // The same `write` request the CLI sends with durable: false, queued on
        // the live session (the client-side gate runs while tree == DB).
        layers::write_project(&wt_apg, &[node("global", "constraint", "during")], &[]).unwrap();
        // Write-then-durable: the write is applied but its node file and commit
        // have not happened yet.
        assert!(
            !during_path.exists(),
            "a non-durable session write must return before its node file is serialised"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before_write,
            "a non-durable session write must return before its commit"
        );
        // A read on the session queue behind the write observes the complete
        // applied state (no partial/mixed/empty result).
        assert_eq!(
            read_constraints(&wt, &home),
            vec![constraint("during"), constraint("prior")],
            "a read behind the write must observe the complete applied state"
        );

        // --- A durable session read is the barrier: it drains the pending
        // write's durable step (node file plus one commit) before replying. ----
        drain_session_durable(&wt_apg);
        assert!(
            during_path.exists(),
            "the durable barrier must serialise the pending during node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before_write + 1,
            "the durable barrier must commit the pending write"
        );
        // A following `--durable` CLI write is accepted over the fresh tree and
        // completes its own durable step.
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
            "the read must observe the complete committed state after the durable barrier"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// A worktree with no `apg/.trans/db.lbug` cannot host a session write —
    /// the session request refuses the absent database, naming `apg scan` as
    /// the remedy, and the refusal leaves nothing behind: no node file and no
    /// commit. The project-context guard ADMITS this project worktree, so the
    /// refusal is pinned to the DB cause ALONE — its stderr carries NEITHER
    /// the guard's `mutation refused` prefix NOR the `project context`
    /// wording — and a subsequent scan then makes the same write succeed.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_durable_write_without_a_db_refuses_naming_scan() {
        let (wt_apg, repo, wt) = node_store_fixture("write-no-db");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A durable node gives the later scan authored content to ingest. The
        // fixture must stay DB-less (the exact state under test), so write and
        // commit the node file directly: the validated `write_project` path
        // resolves its code universes from `db.lbug` and refuses an absent one.
        layers::write_node(&wt_apg, &node("requirements", "requirement", "seeded")).unwrap();
        wt_commit(
            &wt,
            &["apg/layers/requirements/requirement/seeded.json"],
            "seed node",
        );
        let before_commits = testutil::commit_count(&wt);

        let db = wt_apg.join(specs::TRANS).join("db.lbug");
        assert!(!db.exists(), "fixture must start with no db.lbug");

        // (a) The refusal: the candidate binary exits non-zero and its stderr
        // names `apg scan`.
        let refused = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "fresh",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            !refused.status.success(),
            "a durable write must refuse an absent db.lbug"
        );
        let err = String::from_utf8_lossy(&refused.stderr);
        assert!(
            err.contains("apg scan"),
            "the refusal must name `apg scan`: {err}"
        );
        // The guard admits this worktree, so the DB cause is the ONLY cause on
        // stderr — never the guard's project-context wording.
        assert!(
            !err.contains("mutation refused"),
            "the guard must admit the project worktree: {err}"
        );
        assert!(
            !err.contains("project context"),
            "the guard must admit the project worktree: {err}"
        );

        // (b) Nothing left behind: no DB conjured, no node file, no commit.
        assert!(!db.exists(), "a refused write must not create db.lbug");
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "fresh").exists(),
            "a refused write must not write a node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "a refused write must not create a commit"
        );

        // (c) A scan creates the DB the write needs.
        testutil::scan_checkout(&wt).unwrap();
        assert!(db.exists(), "the scan must create db.lbug");
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        // (d) The same write then succeeds — the lazy session starts on the
        // scanned DB and its durable step lands the node file and its one
        // commit.
        let added = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "fresh",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            added.status.success(),
            "the post-refusal write must succeed: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "fresh").exists()
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the successful write must land exactly one commit"
        );

        testutil::remove(&repo);
    }

    /// On the MAIN checkout every node mutation refuses for project context —
    /// BEFORE any live-session request opens the database and before any
    /// existence resolution — so `node add`, `node update` and `node rm` never
    /// read as `apg scan` or an absent-node error, and no node file or commit
    /// lands. The guard behaves identically whether or not a `db.lbug` exists.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn node_mutations_on_main_refuse_context_before_db_and_existence() {
        let repo = Repo::new("node-guard-main");
        let apg_root = repo.apg_root();

        // No DB yet: the refusal is still the context one, never `apg scan`.
        let argv = vec![
            "node",
            "add",
            "requirements",
            "requirement",
            "fresh",
            "--body",
            "must not land",
        ];
        let before_no_db = testutil::commit_count(&repo.root);
        let out = testutil::spawn_apg(&argv, &repo.root);
        assert_refused_on_main(&out, &argv, &["apg scan", "does not exist"]);
        assert_no_durable_trace(&apg_root, &repo.root, before_no_db);

        // A scanned DB exists: the same refusal (the guard precedes the DB and
        // any existence lookup).
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        testutil::scan_checkout(&repo.root).unwrap();
        let before_commits = testutil::commit_count(&repo.root);
        for argv in [
            vec![
                "node",
                "update",
                "requirements",
                "requirement",
                "ghost",
                "--body",
                "absent",
            ],
            vec!["node", "rm", "requirements", "requirement", "ghost"],
        ] {
            let out = testutil::spawn_apg(&argv, &repo.root);
            assert_refused_on_main(&out, &argv, &["apg scan", "does not exist"]);
        }

        assert_no_durable_trace(&apg_root, &repo.root, before_commits);
        testutil::remove(&repo);
    }

    /// On the MAIN checkout every edge mutation refuses for project context
    /// BEFORE either endpoint is resolved — so `edge add`, `edge update` and
    /// `edge rm` over endpoints absent from that DB never report the absent
    /// node/edge, and no node file or commit lands.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn edge_mutations_on_main_refuse_context_before_endpoint_resolution() {
        let repo = Repo::new("edge-guard-main");
        let apg_root = repo.apg_root();
        let before_commits = testutil::commit_count(&repo.root);

        for argv in [
            vec![
                "edge",
                "add",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
            ],
            vec![
                "edge",
                "update",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
                "--property",
                "note=1",
            ],
            vec![
                "edge",
                "rm",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
            ],
        ] {
            let out = testutil::spawn_apg(&argv, &repo.root);
            assert_refused_on_main(&out, &argv, &["apg scan", "does not exist"]);
        }

        assert_no_durable_trace(&apg_root, &repo.root, before_commits);
        testutil::remove(&repo);
    }

    /// On the scanned main checkout, all six absent-target node/edge mutations
    /// refuse on the CLIENT for project context — never the absent-database
    /// scan remedy or a missing node — with `apg/layers` untouched and no
    /// commit.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn main_mutations_refuse_project_context() {
        let repo = Repo::new("node-guard-main-scanned");
        let apg_root = repo.apg_root();
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        testutil::scan_checkout(&repo.root).unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let before_commits = testutil::commit_count(&repo.root);

        for argv in [
            vec![
                "node",
                "add",
                "requirements",
                "requirement",
                "fresh",
                "--body",
                "must not land",
            ],
            vec![
                "node",
                "update",
                "requirements",
                "requirement",
                "ghost",
                "--body",
                "absent",
            ],
            vec!["node", "rm", "requirements", "requirement", "ghost"],
            vec![
                "edge",
                "add",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
            ],
            vec![
                "edge",
                "update",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
                "--property",
                "note=1",
            ],
            vec![
                "edge",
                "rm",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
            ],
        ] {
            let out = testutil::ApgCommand::new(&argv)
                .cwd(&repo.root)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert_refused_on_main(&out, &argv, &["apg scan", "does not exist"]);
        }

        assert_no_durable_trace(&apg_root, &repo.root, before_commits);
        testutil::remove(&repo);
    }

    /// A detached HEAD is not a project context, so the CLI refuses the rm,
    /// and the direct-path builder (`node_cmd::build_change`) over the intact
    /// `.trans` warns on NOTHING — exactly the `git::repo_identity(...).branch`
    /// `None` case.
    ///
    /// A committed-and-scanned durable requirement (`reviewed`) plus a
    /// `Feedback -[:Reviews]-> reviewed` pair is sealed into `.trans` before the
    /// direct-path builder runs, so the builder sees the outstanding feedback.
    /// HEAD is then detached at the scanned commit.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn detached_head_rm_refuses_context_and_the_direct_path_warns_on_nothing() {
        let (repo, wt, wt_apg) = testutil::project_with_db("detached-head-rm");
        let wt_apg = wt_apg.canonicalize().unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A committed durable requirement, scanned into the branch DB.
        let mut reviewed = node("requirements", "requirement", "reviewed");
        reviewed.body = "detached head".to_string();
        layers::write_node(&wt_apg, &reviewed).unwrap();
        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable reviewed node");
        testutil::scan_checkout(&wt).unwrap();

        // Seed the Feedback + Reviews pair into `.trans` so the direct-path
        // builder sees the outstanding feedback.
        let mirror = specs::transient_feedback_path(&wt_apg, "foo", Layer::Requirements);
        specs::write_jsonl(
            &mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "review of reviewed".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "requirements.requirement.reviewed".to_string(),
                },
            ],
        )
        .unwrap();

        // Detach HEAD at the scanned commit, so `repo_identity` yields no branch.
        {
            let git_repo = git2::Repository::open(&wt).unwrap();
            let head = git_repo.head().unwrap().peel_to_commit().unwrap().id();
            git_repo.set_head_detached(head).unwrap();
            assert!(
                git_repo.head_detached().unwrap(),
                "HEAD must be detached for this scenario"
            );
            assert!(
                apg::git::repo_identity(&wt_apg).unwrap().branch.is_none(),
                "a detached HEAD must resolve to no project"
            );
        }

        // The direct-path builder over the intact `.trans` warns on nothing when
        // HEAD is detached (branch None).
        let args = av(&["rm", "requirements", "requirement", "reviewed"]);
        assert!(
            build_change(&wt_apg, "node", &args)
                .unwrap()
                .warnings
                .is_empty(),
            "a detached-HEAD direct-path builder must warn on nothing"
        );

        // The project-context guard: a detached checkout holds no branch, so
        // the CLI refuses the rm — never the absent-database scan remedy or a
        // missing node.
        let out =
            testutil::ApgCommand::new(&["node", "rm", "requirements", "requirement", "reviewed"])
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
        assert!(
            !out.status.success(),
            "a detached-HEAD checkout must refuse the mutation"
        );
        let msg = String::from_utf8_lossy(&out.stderr);
        let refusal = msg.strip_prefix("apg: ").unwrap_or(&msg);
        assert!(refusal.starts_with("mutation refused — "), "{msg}");
        assert!(msg.contains("holds no branch"), "{msg}");
        assert!(msg.contains("apg project start"), "{msg}");
        assert!(!msg.contains("apg scan"), "{msg}");
        assert!(!msg.contains("does not exist"), "{msg}");

        testutil::remove(&repo);
    }

    /// A plain directory with no git repository is not a project context, so
    /// every mutation refuses naming `not inside a git repository`, `holds no
    /// branch`, `git init` and `apg project start` — and writes nothing under
    /// `apg/layers`.
    #[test]
    #[ignore = "e2e tier: real I/O (fs/git/db/process); run via cargo test-e2e"]
    fn non_git_mutations_refuse_project_context() {
        let dir = std::env::temp_dir().join(format!("apg-project-{}-non-git", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let apg_root = dir.join(specs::LAYOUT);
        std::fs::create_dir_all(apg_root.join(specs::TRANS)).unwrap();
        testutil::touch_db(&apg_root);
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();

        let out = testutil::ApgCommand::new(&["node", "add", "global", "constraint", "fresh"])
            .cwd(&dir)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            !out.status.success(),
            "a non-git directory must refuse a durable mutation"
        );
        let msg = String::from_utf8_lossy(&out.stderr);
        for needle in [
            "not inside a git repository",
            "holds no branch",
            "git init",
            "apg project start",
        ] {
            assert!(
                msg.contains(needle),
                "the refusal must name `{needle}`: {msg}"
            );
        }
        let layers_dir = apg_root.join(layers::LAYERS_DIR);
        assert!(
            !layers_dir.exists() || std::fs::read_dir(&layers_dir).unwrap().next().is_none(),
            "a refused mutation must write nothing under apg/layers"
        );

        let _ = std::fs::remove_dir_all(&dir);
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

    /// A node CREATED and then REMOVED: both are separate `--durable` session
    /// writes, so the add's durable step lands its file and commit and the
    /// remove's durable step then deletes that file in its own commit — the net
    /// store is empty of the ephemeral identity, and no pending-removal ledger
    /// row exists (there is no buffer to hold one).
    ///
    /// The mirror arm — a node that was saved, then removed and re-added. The
    /// remove commits the deletion; the re-add then writes the last admitted
    /// content in a fresh commit, so the file ends with the re-added body.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn rm_of_a_node_created_in_the_same_run_leaves_no_file() {
        let (wt_apg, repo, wt) = mutation_fixture("rm-created");
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let commits_before = testutil::commit_count(&wt);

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

        run(
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "ephemeral",
                "--body",
                "transient",
            ],
            "Added node requirements.requirement.ephemeral",
        );
        let node_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "ephemeral");
        assert!(
            node_path.exists(),
            "the add must write the ephemeral node file"
        );
        run(
            &["node", "rm", "requirements", "requirement", "ephemeral"],
            "Removed node requirements.requirement.ephemeral (deleted 0 feedback record(s))",
        );

        // Two invocations, two commits, and the net store has no file.
        assert!(
            !node_path.exists(),
            "the remove must delete the ephemeral node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 2,
            "the add and the remove must each land exactly one commit"
        );
        assert_eq!(
            routed_count(
                "MATCH (n:PendingRemoval {fqn: 'requirements.requirement.ephemeral'}) RETURN count(*)"
            ),
            "0",
            "a created-then-removed identity must leave no ledger row"
        );
        assert_eq!(
            routed_count(
                "MATCH (n:Requirement {fqn: 'requirements.requirement.ephemeral'}) RETURN count(*)"
            ),
            "0",
            "the branch DB must not carry the removed node"
        );

        // The mirror arm: add `reborn`, remove it, then re-add it with a new
        // body. Each step is its own commit; the final file is the re-added
        // content, never deleted.
        run(
            &[
                "node",
                "add",
                "global",
                "constraint",
                "reborn",
                "--body",
                "first",
            ],
            "Added node global.constraint.reborn",
        );
        let reborn_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "reborn");
        assert!(reborn_path.exists());
        run(
            &["node", "rm", "global", "constraint", "reborn"],
            "Removed node global.constraint.reborn (deleted 0 feedback record(s))",
        );
        assert!(!reborn_path.exists(), "the remove must delete the file");
        run(
            &[
                "node",
                "add",
                "global",
                "constraint",
                "reborn",
                "--body",
                "second",
            ],
            "Added node global.constraint.reborn",
        );
        assert!(
            reborn_path.exists(),
            "the re-add must write the node file, never delete it"
        );
        assert_eq!(
            layers::read_node_file(&wt_apg, Layer::Global, "constraint", "reborn")
                .unwrap()
                .body,
            "second",
            "the re-add must write its last admitted content"
        );
        assert_eq!(
            routed_count("MATCH (n:Constraint {fqn: 'global.constraint.reborn'}) RETURN count(*)"),
            "1",
            "the branch DB must carry the re-added node"
        );

        testutil::remove(&repo);
    }

    /// A durable mutation touches ONLY its own rows.
    ///
    /// With two committed-and-scanned durable requirements (`keep` and `move`)
    /// in the branch DB, plus a pre-existing transient
    /// `Feedback -[:Reviews]-> requirements.requirement.keep` pairing seeded
    /// into `.trans` before the write, one update of `move` must:
    ///
    ///   1. leave the untouched `keep` row — fqn/id/title/body/feature and the
    ///      full serialized `properties` — **byte-for-byte unchanged**; and
    ///   2. move only `move`'s row: its body reflects the mutation (with its
    ///      preserved properties), and
    ///   3. project the `.trans` Feedback/Reviews pairing the write re-merges.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_mutation_touches_only_its_own_rows() {
        const KEEP_ROW: &str = "MATCH (n:Requirement {fqn: 'requirements.requirement.keep'}) \
             RETURN n.fqn, n.id, n.title, n.body, n.feature, n.properties";
        const MOVE_ROW: &str = "MATCH (n:Requirement {fqn: 'requirements.requirement.move'}) \
             RETURN n.fqn, n.id, n.title, n.body, n.feature, n.properties";
        const REVIEWS_EDGE: &str = "MATCH (f:Feedback)-[:Reviews]->\
             (n:Requirement {fqn: 'requirements.requirement.keep'}) RETURN f.fqn, n.fqn";
        const FEEDBACK_ROW: &str = "MATCH (f:Feedback {fqn: 'foo/feedback-1'}) \
             RETURN f.fqn, f.body, f.status, f.disposition";

        let (repo, wt, wt_apg) = testutil::project_with_db("mutation-isolation");
        let wt_apg = wt_apg.canonicalize().unwrap();
        register_fixture_project(&repo);
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // Two durable authored requirements, committed and scanned into the DB.
        // `keep` carries an arbitrary key and an empty-valued key so its
        // serialized `properties` column is non-trivial: the row must not move
        // at all.
        let mut keep = node("requirements", "requirement", "keep");
        keep.body = "keep body".to_string();
        keep.properties
            .insert("feature".to_string(), "isolation".to_string());
        keep.properties.insert("empty".to_string(), String::new());
        layers::write_node(&wt_apg, &keep).unwrap();

        let mut moved = node("requirements", "requirement", "move");
        moved.body = "before the mutation".to_string();
        moved
            .properties
            .insert("feature".to_string(), "isolation".to_string());

        // A Stakeholder requiring both requirements roots them, and a Service
        // driven-by both keeps the seeded model whole-model-valid (SPEC §8.1/§3.4).
        let mut owner = node("requirements", "stakeholder", "owner");
        owner.out = vec![
            testutil::out_edge("requires", "requirements.requirement.keep"),
            testutil::out_edge("requires", "requirements.requirement.move"),
        ];
        keep.in_edges.push(testutil::in_edge(
            "requires",
            "requirements.stakeholder.owner",
        ));
        keep.in_edges
            .push(testutil::in_edge("driven-by", "domain.service.svc"));
        moved.in_edges.push(testutil::in_edge(
            "requires",
            "requirements.stakeholder.owner",
        ));
        moved
            .in_edges
            .push(testutil::in_edge("driven-by", "domain.service.svc"));

        let mut svc = node("domain", "service", "svc");
        svc.out = vec![
            testutil::out_edge("driven-by", "requirements.requirement.keep"),
            testutil::out_edge("driven-by", "requirements.requirement.move"),
        ];
        svc.in_edges = vec![
            testutil::in_edge("contains", "domain.group.grp"),
            testutil::in_edge("realises", "solution.component.cmp"),
        ];
        let mut grp = node("domain", "group", "grp");
        grp.out = vec![testutil::out_edge("contains", "domain.service.svc")];
        let mut cmp = node("solution", "component", "cmp");
        cmp.out = vec![
            testutil::out_edge("realises", "domain.service.svc"),
            testutil::out_edge("is-role", "solution.role.rl"),
        ];
        let mut rl = node("solution", "role", "rl");
        rl.properties
            .insert("applies-to".to_string(), "component".to_string());
        rl.in_edges = vec![testutil::in_edge("is-role", "solution.component.cmp")];

        for n in [&owner, &keep, &moved, &svc, &grp, &cmp, &rl] {
            layers::write_node(&wt_apg, n).unwrap();
        }

        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable nodes");

        // Seed a pre-existing `Feedback -[:Reviews]-> keep` pairing into the
        // worktree's `.trans` requirements mirror BEFORE the scan, so the scan
        // records the same authored digest the write's staleness gate compares
        // against; the write's projection then re-merges the transient records.
        let mirror = specs::transient_feedback_path(&wt_apg, "foo", Layer::Requirements);
        specs::write_jsonl(
            &mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "review of keep".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "requirements.requirement.keep".to_string(),
                },
            ],
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();

        // A fresh read-only invocation renders a query's rows.
        let read = |q: &str| -> String {
            let out = testutil::spawn_apg(&["query", q], &wt);
            assert!(
                out.status.success(),
                "query `{q}` failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };

        // Capture the "before" state: the scan projected the durable nodes and
        // the transient pairing.
        let keep_before = read(KEEP_ROW);
        let move_before = read(MOVE_ROW);
        let reviews_before = read(REVIEWS_EDGE);
        assert!(
            keep_before.contains("isolation") && keep_before.contains("empty"),
            "the untouched node's full properties must be present in its row: {keep_before}"
        );
        assert!(
            reviews_before.contains("foo/feedback-1")
                && reviews_before.contains("requirements.requirement.keep"),
            "the scan must project Feedback -[:Reviews]-> keep: {reviews_before}"
        );

        // One mutation that changes ONLY `move`.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let update = testutil::ApgCommand::new(&[
            "node",
            "update",
            "requirements",
            "requirement",
            "move",
            "--body",
            "moved body",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            update.status.success(),
            "the update must land: {}",
            String::from_utf8_lossy(&update.stderr)
        );

        // (1) The untouched identity is byte-for-byte unchanged.
        let keep_after = read(KEEP_ROW);
        assert_eq!(
            keep_after, keep_before,
            "the unaffected node's row must be byte-for-byte unchanged by the mutation"
        );

        // (2) Only `move` moved: its body reflects the mutation and its
        // preserved properties survive.
        let move_after = read(MOVE_ROW);
        assert_ne!(
            move_after, move_before,
            "the mutated node's row must change"
        );
        assert!(
            move_after.contains("moved body"),
            "the mutated node's body must reflect the mutation: {move_after}"
        );
        assert!(
            !move_before.contains("moved body"),
            "the pre-mutation row must not already carry the new body: {move_before}"
        );
        assert!(
            move_after.contains("isolation"),
            "the mutated node's preserved properties must survive: {move_after}"
        );

        // (3) The write re-merged the `.trans` records, so the pre-existing
        // Feedback/Reviews pairing is present and unchanged.
        let reviews_after = read(REVIEWS_EDGE);
        assert_eq!(
            reviews_after, reviews_before,
            "the write's projection must re-merge the unchanged Feedback -[:Reviews]-> keep pairing"
        );
        let feedback_after = read(FEEDBACK_ROW);
        assert!(
            feedback_after.contains("foo/feedback-1")
                && feedback_after.contains("review of keep")
                && feedback_after.contains("open"),
            "the Feedback record must be projected intact: {feedback_after}"
        );

        testutil::remove(&repo);
    }

    /// A write's projection re-merges the worktree's `.trans` records, so an
    /// update preserves a transient `Feedback -[:Reviews]-> durable-node`
    /// pairing sourced from `.trans`; a subsequent remove of that node deletes
    /// the Feedback and its `Reviews` edge together with it.
    ///
    /// Both are separate `--durable` live-session writes: the update's durable
    /// step commits its body change, and the remove's durable step commits the
    /// node file's deletion. The Feedback
    /// records are transient `.trans` state that follows its target, so
    /// removing the target deletes them; this test destroys the plan store and
    /// the tier mirrors before the rm, so the removal exercises the empty case
    /// and no `Reviews` row is projected afterwards.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_write_projection_preserves_transient_reviews_and_a_remove_drops_the_dangling_edge() {
        const REVIEWS_EDGE: &str = "MATCH (f:Feedback)-[:Reviews]->\
             (n:Requirement {fqn: 'requirements.requirement.reviewed'}) RETURN f.fqn, n.fqn";
        const REVIEWS_COUNT: &str = "MATCH (:Feedback)-[:Reviews]->\
             (:Requirement {fqn: 'requirements.requirement.reviewed'}) RETURN count(*)";
        const FEEDBACK_ROW: &str = "MATCH (f:Feedback {fqn: 'foo/feedback-1'}) \
             RETURN f.fqn, f.body, f.status, f.disposition";
        const REVIEWED_BODY: &str = "MATCH (n:Requirement {fqn: 'requirements.requirement.reviewed'}) \
             RETURN n.body";

        let (repo, wt, wt_apg) = testutil::project_with_db("write-projection-reviews");
        let wt_apg = wt_apg.canonicalize().unwrap();
        register_fixture_project(&repo);
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A committed durable requirement.
        let mut reviewed = node("requirements", "requirement", "reviewed");
        reviewed.body = "before the update".to_string();
        layers::write_node(&wt_apg, &reviewed).unwrap();
        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable reviewed node");

        // Seed the Feedback + Reviews pair into the requirements tier mirror
        // BEFORE the scan, so the scan records the same authored digest the
        // write's staleness gate compares against; the write's projection then
        // re-merges it.
        let mirror = specs::transient_feedback_path(&wt_apg, "foo", Layer::Requirements);
        specs::write_jsonl(
            &mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "review of reviewed".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "requirements.requirement.reviewed".to_string(),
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

        // (1) An update of the reviewed node succeeds and its projection
        // re-merges the `.trans` pairing.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let update = testutil::ApgCommand::new(&[
            "node",
            "update",
            "requirements",
            "requirement",
            "reviewed",
            "--body",
            "updated body",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            update.status.success(),
            "the update must land: {}",
            String::from_utf8_lossy(&update.stderr)
        );
        let reviews_after = read(REVIEWS_EDGE);
        assert!(
            reviews_after.contains("foo/feedback-1")
                && reviews_after.contains("requirements.requirement.reviewed"),
            "the Feedback -[:Reviews]-> reviewed pairing must be projected: {reviews_after}"
        );
        let feedback_after = read(FEEDBACK_ROW);
        assert!(
            feedback_after.contains("foo/feedback-1")
                && feedback_after.contains("review of reviewed"),
            "the Feedback record must be projected: {feedback_after}"
        );
        let body_after = read(REVIEWED_BODY);
        assert!(
            body_after.contains("updated body"),
            "the update must be projected into the branch DB: {body_after}"
        );

        // (2) Destroy `.trans`, re-anchor the scan so the tree's authored
        // digest matches, then remove the reviewed node: the dangling Reviews
        // edge is gone and only the removed node's FQN is dropped.
        for f in specs::plan_files(&wt_apg) {
            std::fs::remove_file(&f).unwrap();
        }
        for f in specs::trans_mirror_files(&wt_apg) {
            std::fs::remove_file(&f).unwrap();
        }
        assert!(
            !mirror.exists(),
            "the requirements tier mirror must be destroyed"
        );
        testutil::scan_checkout(&wt).unwrap();

        let rm = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "reviewed",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            rm.status.success(),
            "the remove must land: {}",
            String::from_utf8_lossy(&rm.stderr)
        );
        assert_eq!(
            read(REVIEWS_COUNT).lines().last().map(str::trim),
            Some("0"),
            "the dangling Reviews edge must be gone after the rm"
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
        let wt_apg = wt_apg.canonicalize().unwrap();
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

    /// A `node rm`'s deleted-feedback sweep is SCOPED to the current project's
    /// `.trans` mirror, matching `specs::project_transient_files(project)`:
    /// the removal deletes the current project's Feedback reviewing the node
    /// (with its `Reviews` edge) and reports that count, while a second
    /// project's Feedback reviewing the SAME node — and its `Reviews` edge —
    /// survive in that project's own mirror, never deleted by this removal.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn rm_feedback_warning_is_scoped_to_the_project() {
        const REVIEWED: &str = "requirements.requirement.reviewed";

        let (repo, wt, wt_apg) = testutil::project_with_db("rm-feedback-scope");
        let wt_apg = wt_apg.canonicalize().unwrap();
        register_fixture_project(&repo);
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A committed durable requirement, scanned into the branch DB.
        let mut reviewed = node("requirements", "requirement", "reviewed");
        reviewed.body = "scoped review".to_string();
        layers::write_node(&wt_apg, &reviewed).unwrap();
        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable reviewed node");

        // Project `foo`'s Feedback + Reviews pair (the current project).
        let foo_mirror = specs::transient_feedback_path(&wt_apg, "foo", Layer::Requirements);
        specs::write_jsonl(
            &foo_mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "foo review".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: REVIEWED.to_string(),
                },
            ],
        )
        .unwrap();
        // A SECOND project's Feedback + Reviews pair reviewing the SAME node.
        let other_mirror = specs::transient_feedback_path(&wt_apg, "other", Layer::Requirements);
        specs::write_jsonl(
            &other_mirror,
            &[
                Record::Feedback {
                    fqn: "other/feedback-1".to_string(),
                    body: "other review".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "other/feedback-1".to_string(),
                    to: REVIEWED.to_string(),
                },
            ],
        )
        .unwrap();

        // Scan AFTER seeding both mirrors so the recorded authored digest
        // matches the tree the write's staleness gate compares against.
        testutil::scan_checkout(&wt).unwrap();

        // The direct builder over the intact `.trans` counts only the current
        // project's review (foo), never the other project's, and produces no
        // warning: the count rides the removal message.
        let args = av(&["rm", "requirements", "requirement", "reviewed"]);
        let direct = build_change(&wt_apg, "node", &args).unwrap();
        assert!(
            direct.warnings.is_empty(),
            "the removal must not warn: {:?}",
            direct.warnings
        );
        assert_eq!(
            direct.message,
            "Removed node requirements.requirement.reviewed (deleted 1 feedback record(s))",
            "the builder must count only the current project's feedback"
        );

        // The CLI rm succeeds, reports the deleted count, and never warns.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let out = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "reviewed",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            out.status.success(),
            "the rm must admit: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "Removed node requirements.requirement.reviewed (deleted 1 feedback record(s))"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("apg: warning:"),
            "the rm must not warn about feedback: {stderr}"
        );
        assert!(
            !stderr.contains("other/feedback-1"),
            "the rm must not name another project's feedback: {stderr}"
        );

        // The current project's feedback and its `Reviews` edge are deleted.
        let foo_records = specs::read_jsonl(&foo_mirror).unwrap_or_default();
        assert!(
            !foo_records
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "the current project's feedback must be deleted: {foo_records:?}"
        );
        assert!(
            !foo_records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to } if from == "foo/feedback-1" && to == REVIEWED
            )),
            "the deleted feedback's Reviews edge must go with it: {foo_records:?}"
        );

        // The other project's feedback and its `Reviews` edge survive untouched.
        let other_records = specs::read_jsonl(&other_mirror).unwrap();
        assert!(
            other_records
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "other/feedback-1")),
            "another project's feedback must survive: {other_records:?}"
        );
        assert!(
            other_records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to } if from == "other/feedback-1" && to == REVIEWED
            )),
            "another project's Reviews edge must survive: {other_records:?}"
        );

        testutil::remove(&repo);
    }

    /// A corrupt project `.trans` record refuses a durable `node rm` BEFORE any
    /// durable change, naming the offending file, and leaves the held
    /// `db.lbug`, `apg/layers/**` and the git history untouched. Removing the
    /// corrupt file then lets the same rm succeed — proving the refused
    /// invocation released the flock and is side-effect free.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_corrupt_trans_record_refuses_a_rm_before_any_durable_change() {
        const COUNT_SEEDED: &str = "MATCH (n:Requirement {fqn: 'requirements.requirement.seeded'}) \
             RETURN count(n)";

        let (repo, wt, wt_apg) = testutil::project_with_db("corrupt-trans-rm");
        let wt_apg = wt_apg.canonicalize().unwrap();
        register_fixture_project(&repo);
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A committed durable requirement, scanned into the branch DB — the
        // pre-existing node set the refused write must leave untouched.
        let mut seeded = node("requirements", "requirement", "seeded");
        seeded.body = "seed body".to_string();
        layers::write_node(&wt_apg, &seeded).unwrap();
        testutil::wt_commit_paths(&wt, &["apg/layers"], "seed the durable node");
        testutil::scan_checkout(&wt).unwrap();

        let seeded_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "seeded");
        let durable_before = layers::read_existing_nodes(&wt_apg).unwrap();
        let before_commits = testutil::commit_count(&wt);
        let count_before = spawn_apg(&["query", COUNT_SEEDED], &wt);
        assert_eq!(
            String::from_utf8_lossy(&count_before.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the pre-existing durable node must be in the DB before the refusal"
        );

        // A malformed project mirror planted before the rm: the warning read
        // enumerates the project's transient files and must fail closed.
        let mirror = specs::transient_feedback_path(&wt_apg, "foo", Layer::Requirements);
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        std::fs::write(&mirror, "garbage plan bytes {[(]} not jsonl\n").unwrap();

        let refused = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "seeded",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            !refused.status.success(),
            "a corrupt .trans record must refuse the rm: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        let err = String::from_utf8_lossy(&refused.stderr);
        assert!(
            err.contains("foo.jsonl"),
            "the refusal must name the offending file: {err}"
        );

        // Nothing durable moved: the node file, the store, the commits and the
        // branch DB rows are all unchanged.
        assert!(
            seeded_path.exists(),
            "a refused rm must leave the seeded node file in place"
        );
        assert_eq!(
            layers::read_existing_nodes(&wt_apg).unwrap(),
            durable_before,
            "a refused rm must leave apg/layers/** unchanged"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "a refused rm must not create a commit"
        );
        let count_after = spawn_apg(&["query", COUNT_SEEDED], &wt);
        assert_eq!(
            String::from_utf8_lossy(&count_after.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a refused rm must leave the branch DB row present"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the refused write's session request lazily attached to the live session"
        );

        // Removing the corrupt file lets the same rm succeed: the refusal
        // released the flock and wrote nothing.
        std::fs::remove_file(&mirror).unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let removed = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "seeded",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            removed.status.success(),
            "the rm must succeed once the corrupt file is gone: {}",
            String::from_utf8_lossy(&removed.stderr)
        );
        assert!(
            !seeded_path.exists(),
            "the successful rm must remove the seeded node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the successful rm must land exactly one commit"
        );
        let count_final = spawn_apg(&["query", COUNT_SEEDED], &wt);
        assert_eq!(
            String::from_utf8_lossy(&count_final.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("0"),
            "the successful rm must drop the branch DB row"
        );

        testutil::remove(&repo);
    }

    /// ABSENT `.trans` plan files and tier mirrors are a clean no-op for a
    /// durable write: the session write still applies to its held database and
    /// its durable step writes the node file, makes exactly one commit and
    /// refreshes the Scan row, so the row is queryable and succeeds. There is
    /// nothing to seed and nothing to refuse.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn absent_trans_records_are_a_clean_noop_for_a_write() {
        const COUNT_CREATED: &str = "MATCH (n:Constraint {fqn: 'global.constraint.created'}) \
             RETURN count(n)";

        let (wt_apg, repo, wt) = mutation_fixture("absent-trans-write");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // The transient enumerators see only existing files: this fixture
        // carries no plan file and no tier mirror.
        assert!(
            specs::plan_files(&wt_apg).is_empty(),
            "the fixture must start with no .trans plan files"
        );
        assert!(
            specs::trans_mirror_files(&wt_apg).is_empty(),
            "the fixture must start with no .trans tier mirrors"
        );

        let before_commits = testutil::commit_count(&wt);
        let added = spawn_apg(
            &[
                "node",
                "add",
                "global",
                "constraint",
                "created",
                "--body",
                "created without .trans",
                "--durable",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "the write must succeed with absent .trans: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&added.stdout).trim(),
            "Added node global.constraint.created"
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
        let count = spawn_apg(&["query", COUNT_CREATED], &wt);
        assert_eq!(
            String::from_utf8_lossy(&count.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the write must be projected into the branch DB"
        );
        assert!(
            specs::plan_files(&wt_apg).is_empty(),
            "the write must not create a plan file"
        );

        testutil::remove(&repo);
    }

    /// A write inside the PROJECT worktree lands durably in that worktree's
    /// own store (node file + one commit + projection). The SAME mutation from
    /// the main checkout refuses client-side for project context and can never
    /// reach the worktree store.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db/process); run via cargo test-e2e"]
    fn worktree_write_lands_in_its_checkout_and_main_never_reaches_it() {
        const COUNT: &str =
            "MATCH (n:Constraint {fqn: 'global.constraint.fresh-rule'}) RETURN count(n)";

        let (wt_apg, repo, wt) = mutation_fixture("worktree-scope");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A whole-model-valid durable base; a lone `global.constraint` has no
        // cardinality minimums.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(&wt_apg, &testutil::valid_model(), &[]).unwrap();
        drain_session_durable(&wt_apg);
        let before_commits = testutil::commit_count(&wt);

        let argv = [
            "node",
            "add",
            "global",
            "constraint",
            "fresh-rule",
            "--body",
            "written by the worktree's own invocation",
            "--durable",
        ];
        let out = testutil::ApgCommand::new(&argv)
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            out.status.success(),
            "the worktree write must land: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // The write is durable at once and visible to a fresh read.
        let rule_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "fresh-rule");
        assert!(rule_path.exists(), "the node file must be durable");
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the write must land exactly one commit"
        );
        let read = spawn_apg(&["query", COUNT], &wt);
        assert!(
            read.status.success(),
            "query: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert!(
            String::from_utf8_lossy(&read.stdout).contains('1'),
            "the row must be visible in the worktree's DB: {}",
            String::from_utf8_lossy(&read.stdout)
        );

        // The SAME mutation from the main checkout refuses client-side, and can
        // never reach the worktree store.
        let main_out = testutil::spawn_apg(&argv, &repo.root);
        assert_refused_on_main(&main_out, &argv, &["apg scan", "does not exist"]);
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the main-checkout refusal must never reach the worktree store"
        );
        assert!(
            !repo
                .apg_root()
                .join(layers::LAYERS_DIR)
                .join("global")
                .join("constraint")
                .join("fresh-rule.json")
                .exists(),
            "the main checkout must never carry the worktree's node file"
        );

        testutil::remove(&repo);
    }

    /// Inside the PROJECT worktree on the project branch the guard admits a
    /// genuine project context, so all six mutation verbs —
    /// `node add`/`update`/`rm` and `edge add`/`update`/`rm` — each succeed as
    /// a `--durable` live-session write and land durably (one commit each,
    /// projected into the branch DB). There is no session to start, save or
    /// end.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn all_six_mutation_verbs_land_in_their_own_invocations() {
        let (wt_apg, repo, wt) = mutation_fixture("guard-six-mutations");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A whole-model-valid durable base plus one isolated `global.constraint`
        // for `node rm` (a lone constraint has no cardinality minimums).
        let mut base = testutil::valid_model();
        base.push(node("global", "constraint", "retire"));
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(&wt_apg, &base, &[]).unwrap();
        drain_session_durable(&wt_apg);
        let before_commits = testutil::commit_count(&wt);

        let fresh_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "fresh");
        let retire_path = layers::node_file_path(&wt_apg, Layer::Global, "constraint", "retire");
        assert!(!fresh_path.exists(), "the fixture must start without fresh");
        assert!(retire_path.exists(), "the fixture must carry retire");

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

        // The new requirement's two structural edges make it whole-model-valid
        // (rooted through `place-order`'s contains decomposition, driven-by the
        // Service).
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        run(
            &["node", "add", "requirements", "requirement", "fresh"],
            "Added node requirements.requirement.fresh",
        );
        run(
            &[
                "edge",
                "add",
                "contains",
                "requirements.requirement.place-order",
                "requirements.requirement.fresh",
            ],
            "Added edge contains requirements.requirement.place-order -> requirements.requirement.fresh",
        );
        // The added requirements write staled the `review:requirements` this
        // domain-side edge needs.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        run(
            &[
                "edge",
                "add",
                "driven-by",
                "domain.service.place-order",
                "requirements.requirement.fresh",
            ],
            "Added edge driven-by domain.service.place-order -> requirements.requirement.fresh",
        );
        run(
            &[
                "node",
                "update",
                "requirements",
                "requirement",
                "fresh",
                "--body",
                "fresh body",
            ],
            "Updated node requirements.requirement.fresh",
        );
        run(
            &[
                "edge",
                "update",
                "contains",
                "requirements.requirement.place-order",
                "requirements.requirement.fresh",
                "--property",
                "note=1",
            ],
            "Updated edge contains requirements.requirement.place-order -> requirements.requirement.fresh",
        );
        // `reads` is optional (unlike `writes`), so its removal keeps the model
        // valid.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        run(
            &[
                "edge",
                "rm",
                "reads",
                "domain.service.place-order",
                "domain.entity.order",
            ],
            "Removed edge reads domain.service.place-order -> domain.entity.order",
        );
        run(
            &["node", "rm", "global", "constraint", "retire"],
            "Removed node global.constraint.retire (deleted 0 feedback record(s))",
        );

        // Seven durable writes, seven commits.
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 7,
            "each durable session write must land exactly one commit"
        );

        // The durable effects of all six verbs.
        let fresh =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "fresh").unwrap();
        assert_eq!(fresh.body, "fresh body", "the node update landed");
        assert!(!retire_path.exists(), "the node rm landed durably");
        let place_order =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "place-order")
                .unwrap();
        let contains = place_order
            .out
            .iter()
            .find(|e| e.kind == "contains" && e.target == "requirements.requirement.fresh")
            .expect("the added contains out-half must be durable");
        assert_eq!(
            contains.properties.get("note").map(String::as_str),
            Some("1"),
            "the edge update merge landed on the out-half"
        );
        assert!(
            fresh.in_edges.iter().any(|e| {
                e.kind == "contains"
                    && e.source == "requirements.requirement.place-order"
                    && e.properties.get("note").map(String::as_str) == Some("1")
            }),
            "the added edge's in-half carries the identical merged map"
        );
        assert!(
            fresh
                .in_edges
                .iter()
                .any(|e| e.kind == "driven-by" && e.source == "domain.service.place-order"),
            "the added driven-by edge is durable"
        );
        let svc = layers::read_node_file(&wt_apg, Layer::Domain, "service", "place-order").unwrap();
        assert!(
            !svc.out.iter().any(|e| e.kind == "reads"),
            "the edge rm dropped the out-half durably"
        );
        let order = layers::read_node_file(&wt_apg, Layer::Domain, "entity", "order").unwrap();
        assert!(
            !order
                .in_edges
                .iter()
                .any(|e| { e.kind == "reads" && e.source == "domain.service.place-order" }),
            "the edge rm dropped the in-half durably"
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

    /// `apg node rm` on a node reviewed by Feedback DELETES those Feedback
    /// records together with their `Reviews` edges and reports the removed
    /// count on stdout (`Removed node <fqn> (deleted <n> feedback record(s))`).
    /// The law deletes per `Reviews` target and never per status, so an open,
    /// an actioned AND a resolved (closed) item reviewing the removed target
    /// all go with it — afterwards none of them appear in `apg review list`.
    /// A node with no items removes cleanly and reports zero. Every add/rm is
    /// its own `--durable` live-session write.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_rm_deletes_the_target_s_feedback_and_reports_the_count() {
        let (wt_apg, repo, wt) = mutation_fixture("node-rm-delete");
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A command run in its own invocation, asserting success.
        let run = |args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let run_durable = |args: &[&str]| -> std::process::Output {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            run(&durable_args)
        };

        // --- Open + actioned feedback are deleted with their target ---
        run_durable(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "gone",
            "--body",
            "x",
        ]);
        run(&[
            "review",
            "add",
            "requirements.requirement.gone",
            "--body",
            "open item",
            "--project",
            "foo",
        ]);
        run(&[
            "review",
            "add",
            "requirements.requirement.gone",
            "--body",
            "actioned item",
            "--project",
            "foo",
        ]);
        run(&["review", "action", "foo/feedback-2", "--fix"]);

        // The removal reports the deleted-feedback count on stdout and no
        // longer warns about feedback on stderr.
        let rm = run_durable(&["node", "rm", "requirements", "requirement", "gone"]);
        let stdout = String::from_utf8_lossy(&rm.stdout);
        assert_eq!(
            stdout.trim_end(),
            "Removed node requirements.requirement.gone (deleted 2 feedback record(s))",
            "the removal must report both deleted-feedback records"
        );
        let stderr = String::from_utf8_lossy(&rm.stderr);
        assert!(
            !stderr.contains("apg: warning:"),
            "a removal must not warn about feedback any more: {stderr}"
        );
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "gone").exists(),
            "the removed node must not survive as a node file"
        );

        // The items were deleted with their target — they no longer list.
        let listed = run(&["review", "list"]);
        let out = String::from_utf8_lossy(&listed.stdout);
        assert!(
            !out.contains("foo/feedback-1") && !out.contains("foo/feedback-2"),
            "both items must be deleted with their target, not listed: {out}"
        );

        // --- A resolved (closed) item is deleted too: the law is per target ---
        // The deleted items leave the store empty, so the next item takes
        // `feedback-1` again.
        run_durable(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "calm",
            "--body",
            "x",
        ]);
        run(&[
            "review",
            "add",
            "requirements.requirement.calm",
            "--body",
            "resolve me",
            "--project",
            "foo",
        ]);
        run(&["review", "resolve", "foo/feedback-1"]);
        // A status-closed item still follows its removed target.
        let rm = run_durable(&["node", "rm", "requirements", "requirement", "calm"]);
        let stdout = String::from_utf8_lossy(&rm.stdout);
        assert_eq!(
            stdout.trim_end(),
            "Removed node requirements.requirement.calm (deleted 1 feedback record(s))",
            "a resolved item is deleted with its target too, so the count is one"
        );
        let stderr = String::from_utf8_lossy(&rm.stderr);
        assert!(
            !stderr.contains("apg: warning:"),
            "a resolved item's removal must not warn: {stderr}"
        );
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "calm").exists(),
            "the resolved node's removal must land"
        );
        let listed = run(&["review", "list"]);
        let out = String::from_utf8_lossy(&listed.stdout);
        assert!(
            !out.contains("foo/feedback-1"),
            "the resolved item must be deleted with its target, not listed: {out}"
        );

        // --- No feedback → removal succeeds and reports zero ---
        run_durable(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "bare",
            "--body",
            "x",
        ]);
        let rm = run_durable(&["node", "rm", "requirements", "requirement", "bare"]);
        let stdout = String::from_utf8_lossy(&rm.stdout);
        assert_eq!(
            stdout.trim_end(),
            "Removed node requirements.requirement.bare (deleted 0 feedback record(s))",
            "an unreviewed node must report zero deleted feedback records"
        );
        let stderr = String::from_utf8_lossy(&rm.stderr);
        assert!(
            !stderr.contains("apg: warning:"),
            "an unreviewed node must remove without a warning: {stderr}"
        );
        assert!(
            !layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "bare").exists(),
            "the unreviewed node's removal must land"
        );

        testutil::remove(&repo);
    }

    /// Sequential durable writes COMPOSE over the live session: each `--durable`
    /// write's durable step completes before it returns, so an add followed by
    /// an update of the just-added node and then an edge whose target was added
    /// earlier all succeed. Every step lands its file + one commit, and a fresh
    /// read observes the cumulative result.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn sequential_invocations_compose_over_committed_state() {
        let (wt_apg, repo, wt) = mutation_fixture("compose");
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
            &[
                "node",
                "add",
                "global",
                "constraint",
                "saved",
                "--body",
                "baseline",
            ],
            "Added node global.constraint.saved",
        );
        // The first gated write of the sequence; `review:global` stays current
        // across the requirements writes that follow.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        run(
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "a",
                "--body",
                "first",
            ],
            "Added node requirements.requirement.a",
        );
        // An update that did NOT compose over the committed add would refuse
        // "node `requirements.requirement.a` does not exist".
        run(
            &[
                "node",
                "update",
                "requirements",
                "requirement",
                "a",
                "--body",
                "second",
            ],
            "Updated node requirements.requirement.a",
        );
        run(
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "b",
                "--body",
                "third",
            ],
            "Added node requirements.requirement.b",
        );
        // The target `b` was committed by the previous invocation — the edge
        // composes.
        run(
            &[
                "edge",
                "add",
                "contains",
                "requirements.requirement.a",
                "requirements.requirement.b",
            ],
            "Added edge contains requirements.requirement.a -> requirements.requirement.b",
        );

        // Five durable writes, five commits.
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 5,
            "each durable session write must land exactly one commit"
        );

        // The cumulative committed result: A carries the updated body and the
        // A→B edge exists.
        let a = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "a").unwrap();
        assert_eq!(a.body, "second");
        assert!(
            a.out
                .iter()
                .any(|e| e.kind == "contains" && e.target == "requirements.requirement.b")
        );
        let b = layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "b").unwrap();
        assert!(
            b.in_edges
                .iter()
                .any(|e| e.kind == "contains" && e.source == "requirements.requirement.a")
        );

        let body = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Requirement {fqn: 'requirements.requirement.a'}) RETURN n.body",
            ],
            &wt,
        );
        assert!(
            body.status.success(),
            "query: {}",
            String::from_utf8_lossy(&body.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&body.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("second"),
            "a fresh read must see the composed update"
        );
        let edge = testutil::spawn_apg(
            &[
                "query",
                "MATCH (:Requirement {fqn: 'requirements.requirement.a'})-[:Contains]->(b) RETURN count(*)",
            ],
            &wt,
        );
        assert!(
            edge.status.success(),
            "query: {}",
            String::from_utf8_lossy(&edge.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&edge.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a fresh read must see the composed edge"
        );

        testutil::remove(&repo);
    }

    /// Each `--durable` session write writes EXACTLY its own rows in exactly
    /// one commit: one `apg edge add --durable` rewrites the source out-half's
    /// file and the target in-half's file — and no other node file — as one
    /// commit whose parent is the previous HEAD, so an unchanged node file
    /// stays byte-identical and no file appears for an untouched identity.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn each_invocation_writes_its_own_rows_in_exactly_one_commit() {
        let (wt_apg, repo, wt) = mutation_fixture("write-delta");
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
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        run(
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "alpha",
                "--body",
                "first",
            ],
            "Added node requirements.requirement.alpha",
        );
        run(
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "beta",
                "--body",
                "second",
            ],
            "Added node requirements.requirement.beta",
        );

        // Snapshot the whole `apg/layers` tree (repo-relative keys), the commit
        // count and HEAD before the edge invocation.
        let snapshot = |root: &Path| -> BTreeMap<String, Vec<u8>> {
            let mut out = BTreeMap::new();
            let mut stack = vec![root.join(specs::LAYOUT).join(layers::LAYERS_DIR)];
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
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned();
                        out.insert(rel, std::fs::read(&path).unwrap());
                    }
                }
            }
            out
        };
        let layer_path = |layer: Layer, node_type: &str, name: &str| -> String {
            layers::node_file_path(&wt_apg, layer, node_type, name)
                .strip_prefix(wt.canonicalize().unwrap())
                .unwrap()
                .to_string_lossy()
                .into_owned()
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
        let saved_layers = snapshot(&wt);
        let saved_commits = testutil::commit_count(&wt);
        let saved_head = head();

        run(
            &[
                "edge",
                "add",
                "contains",
                "requirements.requirement.alpha",
                "requirements.requirement.beta",
            ],
            "Added edge contains requirements.requirement.alpha -> requirements.requirement.beta",
        );

        // EXACTLY the two endpoint rows changed.
        let after_layers = snapshot(&wt);
        let changed: BTreeSet<&str> = after_layers
            .iter()
            .filter(|(path, bytes)| saved_layers.get(*path) != Some(*bytes))
            .map(|(path, _)| path.as_str())
            .collect();
        let expected: BTreeSet<String> = [
            layer_path(Layer::Requirements, "requirement", "alpha"),
            layer_path(Layer::Requirements, "requirement", "beta"),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            changed,
            expected.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            "one edge add must rewrite exactly its two endpoint files"
        );

        // One commit, whose parent is the pre-edge HEAD.
        assert_eq!(
            testutil::commit_count(&wt),
            saved_commits + 1,
            "the edge add must land exactly one commit"
        );
        let git = git2::Repository::open(&wt).unwrap();
        let after_commit = git.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(after_commit.id().to_string(), saved_head, "HEAD must move");
        assert_eq!(
            after_commit.parent(0).unwrap().id().to_string(),
            saved_head,
            "the edge commit's parent must be the previous HEAD"
        );

        // Both halves are durable.
        let alpha =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "alpha").unwrap();
        let beta =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "beta").unwrap();
        assert!(
            alpha
                .out
                .iter()
                .any(|e| e.kind == "contains" && e.target == "requirements.requirement.beta")
        );
        assert!(
            beta.in_edges
                .iter()
                .any(|e| e.kind == "contains" && e.source == "requirements.requirement.alpha")
        );

        testutil::remove(&repo);
    }

    /// The session write boundary applies the per-node structure rules and the
    /// out-edge matrix, but DEFERS the whole-model minimums to `apg spec lint`
    /// and the merge gate: a Component that is owned and realises a Service but
    /// carries NO Role and no `implemented-by` claim is written by its
    /// `--durable` session write and committed. The deferred claim stays
    /// deferred.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn the_write_path_defers_whole_model_minimums_to_lint_and_merge() {
        let (wt_apg, repo, wt) = mutation_fixture("write-whole-model");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A complete, cardinality-consistent durable base (SPEC §4). The seed
        // issues its predecessor stamps over the PRE-write content, so that
        // issuance is stale the moment its write lands; re-issue the seam for
        // the post-seed content before the first gated mutation, whose
        // solution and solution+domain layers need a current `review:domain` /
        // `review:requirements`.
        testutil::seed_valid_model(&wt_apg, "foo");
        drain_session_durable(&wt_apg);
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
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
        let component_path =
            layers::node_file_path(&wt_apg, Layer::Solution, "component", "refund-handler");

        // A new Component that is owned and realises a Service but carries NO
        // Role and no `implemented-by` claim. Both are whole-model minimums
        // (SPEC §4.4) the per-write boundary does not judge: each mutation is
        // accepted and committed.
        run(
            &["node", "add", "solution", "component", "refund-handler"],
            "Added node solution.component.refund-handler",
        );
        run(
            &[
                "edge",
                "add",
                "contains",
                "solution.container.order-api",
                "solution.component.refund-handler",
            ],
            "Added edge contains solution.container.order-api -> solution.component.refund-handler",
        );
        run(
            &[
                "edge",
                "add",
                "realises",
                "solution.component.refund-handler",
                "domain.service.place-order",
            ],
            "Added edge realises solution.component.refund-handler -> domain.service.place-order",
        );
        assert!(
            component_path.exists(),
            "the write must land the component row's node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 3,
            "each mutation must land exactly one commit"
        );

        // The deferred claim stays deferred: the written Component carries no
        // `implemented-by` out-edge, and the write did not require one.
        let saved_component =
            layers::read_node_file(&wt_apg, Layer::Solution, "component", "refund-handler")
                .unwrap();
        assert!(
            saved_component
                .out
                .iter()
                .all(|e| e.kind != "implemented-by"),
            "the Component's implemented-by claim must stay deferred to lint and merge"
        );

        testutil::remove(&repo);
    }

    /// A `--durable` session write has NO unsaved buffer to lose: its durable
    /// step lands the node file, the one commit and the Scan-row refresh before
    /// the command returns, so a fresh query through the live session sees the
    /// committed state and the database carries no pending state (no dirty row,
    /// no pending-removal ledger identity). The worktree's live session stays
    /// attached while it is live.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn a_per_invocation_write_leaves_no_unsaved_buffer_to_lose() {
        let (wt_apg, repo, wt) = node_store_fixture("no-unsaved-buffer");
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
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "the baseline DB must carry no pending state"
        );
        let before_commits = testutil::commit_count(&wt);

        let added = spawn_apg(
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "added",
                "--body",
                "durable at once",
                "--durable",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "the write must succeed: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "added").exists(),
            "the write must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the write must land exactly one commit"
        );
        assert!(
            !apg::artifacts::db_has_pending_state(&wt_apg),
            "a completed write must leave no pending state to lose"
        );
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        // A fresh query attaches to the live session and reads the committed
        // state.
        let q = spawn_apg(
            &["query", "MATCH (n:Requirement) RETURN n.fqn ORDER BY n.fqn"],
            &wt,
        );
        assert!(
            q.status.success(),
            "the fresh read failed: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        let rows: Vec<String> = String::from_utf8(q.stdout)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        assert_eq!(
            rows,
            vec![
                "n.fqn".to_string(),
                "requirements.requirement.added".to_string(),
                "requirements.requirement.keep-a".to_string(),
                "requirements.requirement.keep-b".to_string(),
            ],
            "the committed state must be the durable node set"
        );
        let removal = spawn_apg(&["query", "MATCH (n:PendingRemoval) RETURN count(*)"], &wt);
        assert_eq!(
            String::from_utf8_lossy(&removal.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("0"),
            "the DB must carry no pending-removal ledger identity"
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
        let wt_apg = wt.join(specs::LAYOUT).canonicalize().unwrap();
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
            apg::splice::seed::seed_authored_identity(&db_path).unwrap(),
            apg::splice::seed::tree_authored_identity(&wt_apg).unwrap(),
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
            apg::splice::seed::seed_authored_identity(&db_path).unwrap(),
            apg::splice::seed::tree_authored_identity(&wt_apg).unwrap(),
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
        let wt_apg = wt.join(specs::LAYOUT).canonicalize().unwrap();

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
        let before = apg::splice::seed::seed_authored_identity(&db_path).unwrap();
        let tree_before = apg::splice::seed::tree_authored_identity(&wt_apg).unwrap();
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
        let seed_after = apg::splice::seed::seed_authored_identity(&db_path).unwrap();
        let tree_after = apg::splice::seed::tree_authored_identity(&wt_apg).unwrap();
        assert_eq!(
            seed_after, tree_after,
            "a Details MERGE projection must leave seed_authored_identity == tree_authored_identity"
        );

        testutil::remove(&repo);
    }

    // --- The durable-write funnel's layer precondition, through the CLI ---

    /// `apg node add` refuses at the one durable-write funnel every `node` and
    /// `edge` mutation passes through (`node_cmd::require_write_gates` before
    /// the live session's `write` request): the branch's base carries no
    /// parseable durable spec, so the delta is fail-safe true and the
    /// requirements layer demands `review:global`; with no event in the log it
    /// names that predecessor as missing beside the `apg plan stamp` fix, and
    /// the refusal precedes any node file, commit or working-tree change. Once
    /// the fixture's stamp seam issues it, the same `--durable` invocation's
    /// session write lands its node file in exactly one commit.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_add_refuses_at_the_write_funnel_until_its_predecessor_is_current() {
        let (wt_apg, repo, wt) = mutation_fixture("gate-node-add");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let args = ["node", "add", "requirements", "requirement", "gated"];
        let run = |args: &[&str]| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        let path = layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "gated");
        let commits = testutil::commit_count(&wt);
        assert!(repo.is_clean(), "the fixture must start clean");

        let refused = run(&args);
        assert!(
            !refused.status.success(),
            "an unstamped requirements write must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("the predecessor stamp evidence is incomplete"),
            "the refusal must be the predecessor gate: {stderr}"
        );
        assert!(stderr.contains("missing: review:global"), "{stderr}");
        assert!(stderr.contains("`apg plan stamp"), "{stderr}");

        // The refusal preceded every durable effect.
        assert!(
            !path.exists(),
            "a refused write must not land its node file"
        );
        assert_no_durable_trace(&wt_apg, &wt, commits);
        assert!(
            repo.is_clean(),
            "a refused write must leave the worktree clean"
        );

        // With the predecessor current the same invocation lands.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let landed = run(&args);
        assert!(
            landed.status.success(),
            "apg {args:?} failed: {}",
            String::from_utf8_lossy(&landed.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&landed.stdout).trim(),
            "Added node requirements.requirement.gated"
        );
        assert!(path.exists(), "the landed write must write its node file");
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the landed write must commit exactly once"
        );

        testutil::remove(&repo);
    }

    /// The same funnel through `apg edge add`: a cross-layer `driven-by` edge
    /// (domain → requirements) needs the union of both endpoints' predecessors,
    /// so after the base write staled `review:requirements` it refuses as stale
    /// and leaves both endpoint files byte-identical with no commit; re-issuing
    /// the seam makes it current and the same invocation lands, carrying both
    /// halves in one commit.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_add_refuses_at_the_write_funnel_until_its_predecessor_is_current() {
        let (wt_apg, repo, wt) = mutation_fixture("gate-edge-add");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // The base pair the edge joins, written while the first issuance is
        // current.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let mut req = node("requirements", "requirement", "place-order");
        req.body = "A customer can place an order.".to_string();
        let mut svc = node("domain", "service", "checkout");
        svc.body = "Checkout accepts the order.".to_string();
        layers::write_project(&wt_apg, &[req, svc], &[]).unwrap();
        drain_session_durable(&wt_apg);

        let commits = testutil::commit_count(&wt);
        let req_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "place-order");
        let svc_path = layers::node_file_path(&wt_apg, Layer::Domain, "service", "checkout");
        let req_bytes = std::fs::read(&req_path).unwrap();
        let svc_bytes = std::fs::read(&svc_path).unwrap();

        let args = [
            "edge",
            "add",
            "driven-by",
            "domain.service.checkout",
            "requirements.requirement.place-order",
        ];
        let run = |args: &[&str]| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // The base write staled review:requirements, one of the two names the
        // endpoints' union demands.
        let refused = run(&args);
        assert!(
            !refused.status.success(),
            "an edge whose predecessor went stale must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains(
                "stale (the content changed since the stamp was issued): review:requirements"
            ),
            "the refusal must name the staled predecessor: {stderr}"
        );
        assert!(stderr.contains("`apg plan stamp"), "{stderr}");
        assert_eq!(
            std::fs::read(&req_path).unwrap(),
            req_bytes,
            "a refused edge must leave the requirements endpoint byte-identical"
        );
        assert_eq!(
            std::fs::read(&svc_path).unwrap(),
            svc_bytes,
            "a refused edge must leave the domain endpoint byte-identical"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits,
            "a refused edge must not commit"
        );

        // A current predecessor lets the same edge land on both endpoints.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let landed = run(&args);
        assert!(
            landed.status.success(),
            "apg {args:?} failed: {}",
            String::from_utf8_lossy(&landed.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&landed.stdout).trim(),
            "Added edge driven-by domain.service.checkout -> requirements.requirement.place-order"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the landed edge must commit exactly once"
        );
        let svc = layers::read_node_file(&wt_apg, Layer::Domain, "service", "checkout").unwrap();
        assert!(
            svc.out
                .iter()
                .any(|oe| oe.kind == "driven-by"
                    && oe.target == "requirements.requirement.place-order"),
            "the landed edge must carry the service's out half"
        );
        let req =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "place-order")
                .unwrap();
        assert!(
            req.in_edges
                .iter()
                .any(|ie| ie.kind == "driven-by" && ie.source == "domain.service.checkout"),
            "the landed edge must carry the requirement's in half"
        );

        testutil::remove(&repo);
    }

    /// The cross-tier retirement acceptance, through the real CLI: on a branch
    /// whose `review:requirements` stamp is stale, `apg node rm requirements
    /// requirement refund` lands because the predecessor set derives from the
    /// removed node's own layer (`requirements` demands only the current
    /// `review:global`), never from the referencing domain file's edge-cleanup
    /// rewrite. The rm deletes the refund file, drops the service's `driven-by`
    /// out half to refund (keeping its place-order one) and place-order's
    /// `contains` out half to refund in exactly one commit, and the whole spec
    /// lints clean.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_rm_of_a_referenced_requirement_lands_without_review_requirements() {
        use apg::artifacts::stamp::gate;

        let (wt_apg, repo, wt) = mutation_fixture("gate-rm-requirement");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        testutil::seed_valid_model(&wt_apg, "foo");
        drain_session_durable(&wt_apg);
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        // A requirements-authored body edit: its gate demands only review:global
        // (current), and it moves the requirements content sha so
        // review:requirements goes stale.
        let mut edited =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "place-order")
                .unwrap();
        edited.body = "A customer can place an order.".to_string();
        layers::write_project_authored(
            &wt_apg,
            &[edited],
            &[],
            &BTreeSet::from([Layer::Requirements]),
        )
        .unwrap();
        drain_session_durable(&wt_apg);
        let refusal = {
            let records = apg::plan_cmd::store::load_store(&wt_apg, "foo").unwrap();
            let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
            gate::gate_refusal(&wt_apg, "foo", &records, &db).unwrap()
        };
        assert!(
            refusal.stale.iter().any(|n| n == "review:requirements"),
            "the body edit must stale review:requirements: {refusal:?}"
        );
        assert!(
            !refusal.missing.iter().any(|n| n == "review:global")
                && !refusal.stale.iter().any(|n| n == "review:global"),
            "review:global stays current over the requirements body edit: {refusal:?}"
        );

        let refund_path =
            layers::node_file_path(&wt_apg, Layer::Requirements, "requirement", "refund");
        let commits = testutil::commit_count(&wt);
        let rm = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "requirements",
            "requirement",
            "refund",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            rm.status.success(),
            "apg node rm of a referenced requirement must land without a current review:requirements: {}",
            String::from_utf8_lossy(&rm.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&rm.stdout).trim(),
            "Removed node requirements.requirement.refund (deleted 0 feedback record(s))"
        );
        assert!(
            !refund_path.exists(),
            "the rm must delete the refund requirement file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the rm must commit exactly once"
        );
        let svc = layers::read_node_file(&wt_apg, Layer::Domain, "service", "place-order").unwrap();
        assert!(
            !svc.out
                .iter()
                .any(|e| e.kind == "driven-by" && e.target == "requirements.requirement.refund"),
            "the domain service must drop its driven-by out half to the removed requirement"
        );
        assert!(
            svc.out.iter().any(
                |e| e.kind == "driven-by" && e.target == "requirements.requirement.place-order"
            ),
            "the domain service must keep its other driven-by out half"
        );
        let place =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "place-order")
                .unwrap();
        assert!(
            !place
                .out
                .iter()
                .any(|e| e.target == "requirements.requirement.refund"),
            "the place-order requirement must drop its contains out half to the removed requirement"
        );

        let lint = testutil::ApgCommand::new(&["spec", "lint"])
            .cwd(&wt)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            lint.status.success(),
            "`apg spec lint` must exit 0: {}",
            String::from_utf8_lossy(&lint.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&lint.stdout).trim(),
            "no violations",
            "the retired model must lint clean"
        );

        testutil::remove(&repo);
    }

    /// The defect's required-behaviour guarantee, through the real CLI: a
    /// genuine later-tier write still demands that tier's predecessor stamp.
    /// A requirements-authored body edit stales `review:requirements` while
    /// `review:global` stays current; then a domain-layer `apg node add` and a
    /// domain-layer `apg node update` both refuse at the write funnel naming
    /// the stale `review:requirements` and the `apg plan stamp` fix, before any
    /// domain node file, commit or working-tree change. Once the fixture's
    /// stamp seam re-issues it, the same add lands its node file in exactly one
    /// commit.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn genuine_domain_write_still_refuses_without_review_requirements() {
        use apg::artifacts::stamp::gate;

        let (wt_apg, repo, wt) = mutation_fixture("gate-domain-write");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        testutil::seed_valid_model(&wt_apg, "foo");
        drain_session_durable(&wt_apg);
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        // A requirements-authored body edit: its gate demands only review:global
        // (current), and it moves the requirements content sha so
        // review:requirements goes stale.
        let mut edited =
            layers::read_node_file(&wt_apg, Layer::Requirements, "requirement", "place-order")
                .unwrap();
        edited.body = "A customer can place an order.".to_string();
        layers::write_project_authored(
            &wt_apg,
            &[edited],
            &[],
            &BTreeSet::from([Layer::Requirements]),
        )
        .unwrap();
        drain_session_durable(&wt_apg);
        let refusal = {
            let records = apg::plan_cmd::store::load_store(&wt_apg, "foo").unwrap();
            let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
            gate::gate_refusal(&wt_apg, "foo", &records, &db).unwrap()
        };
        assert!(
            refusal.stale.iter().any(|n| n == "review:requirements"),
            "the body edit must stale review:requirements: {refusal:?}"
        );
        assert!(
            !refusal.missing.iter().any(|n| n == "review:global")
                && !refusal.stale.iter().any(|n| n == "review:global"),
            "review:global stays current over the requirements body edit: {refusal:?}"
        );

        let run = |args: &[&str]| {
            let mut durable_args = args.to_vec();
            durable_args.push("--durable");
            testutil::ApgCommand::new(&durable_args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let commits = testutil::commit_count(&wt);
        let svc_path = layers::node_file_path(&wt_apg, Layer::Domain, "service", "place-order");
        let svc_bytes = std::fs::read(&svc_path).unwrap();
        assert!(repo.is_clean(), "the fixture must start clean");

        // A genuine domain add refuses, naming the stale predecessor.
        let add_args = ["node", "add", "domain", "service", "shipping"];
        let add_path = layers::node_file_path(&wt_apg, Layer::Domain, "service", "shipping");
        let refused = run(&add_args);
        assert!(
            !refused.status.success(),
            "a domain add without a current review:requirements must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains(
                "stale (the content changed since the stamp was issued): review:requirements"
            ),
            "the refusal must name the staled predecessor: {stderr}"
        );
        assert!(stderr.contains("`apg plan stamp"), "{stderr}");
        assert!(
            !add_path.exists(),
            "a refused domain add must not land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits,
            "a refused domain add must not commit"
        );
        assert!(
            repo.is_clean(),
            "a refused domain add must leave the worktree clean"
        );

        // A genuine domain update refuses too, leaving its node byte-identical.
        let refused = run(&[
            "node",
            "update",
            "domain",
            "service",
            "place-order",
            "--body",
            "Checkout takes the order.",
        ]);
        assert!(
            !refused.status.success(),
            "a domain update without a current review:requirements must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains(
                "stale (the content changed since the stamp was issued): review:requirements"
            ),
            "the update refusal must name the staled predecessor: {stderr}"
        );
        assert!(stderr.contains("`apg plan stamp"), "{stderr}");
        assert_eq!(
            std::fs::read(&svc_path).unwrap(),
            svc_bytes,
            "a refused domain update must leave the service node file byte-identical"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits,
            "a refused domain update must not commit"
        );
        assert!(
            repo.is_clean(),
            "a refused domain update must leave the worktree clean"
        );

        // With the predecessor current the same add lands.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let landed = run(&add_args);
        assert!(
            landed.status.success(),
            "apg {add_args:?} failed: {}",
            String::from_utf8_lossy(&landed.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&landed.stdout).trim(),
            "Added node domain.service.shipping"
        );
        assert!(
            add_path.exists(),
            "the landed domain write must write its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the landed domain write must commit exactly once"
        );

        testutil::remove(&repo);
    }

    /// A `details` edge's code target is classified against the scanned code
    /// universe: a mistyped code FQN is refused before any durable effect,
    /// naming the FQN, while the real scanned identity succeeds and
    /// materializes the `Details` edge in the graph after a scan.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn edge_add_details_refuses_a_mistyped_code_fqn_and_accepts_the_real_one() {
        let (wt_apg, repo, wt) = mutation_fixture("details-code-ref");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let run = |args: &[&str]| {
            testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        let add = run(&[
            "node",
            "add",
            "implementation",
            "note",
            "code-ref",
            "--durable",
        ]);
        assert!(
            add.status.success(),
            "apg node add implementation note failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );

        let mistyped = "go.fixture.mod.Stroe";
        let commits = testutil::commit_count(&wt);
        let refused = run(&[
            "edge",
            "add",
            "details",
            "implementation.note.code-ref",
            mistyped,
            "--durable",
        ]);
        assert!(
            !refused.status.success(),
            "a mistyped details code FQN must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("spec drift") && stderr.contains(mistyped),
            "the refusal must name the mistyped FQN: {stderr}"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits,
            "a refused details edge must not commit"
        );
        let note =
            layers::read_node_file(&wt_apg, Layer::Implementation, "note", "code-ref").unwrap();
        assert!(
            note.out.is_empty(),
            "a refused details edge must not write its out half"
        );

        let real = "go.fixture.mod.Store";
        let landed = run(&[
            "edge",
            "add",
            "details",
            "implementation.note.code-ref",
            real,
            "--durable",
        ]);
        assert!(
            landed.status.success(),
            "apg edge add details with the real target failed: {}",
            String::from_utf8_lossy(&landed.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&landed.stdout).trim(),
            "Added edge details implementation.note.code-ref -> go.fixture.mod.Store"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits + 1,
            "the landed details edge must commit once"
        );
        let note =
            layers::read_node_file(&wt_apg, Layer::Implementation, "note", "code-ref").unwrap();
        assert!(
            note.out
                .iter()
                .any(|oe| oe.kind == "details" && oe.target == real),
            "the landed edge must carry the note's details out half"
        );

        // After a scan the Details edge is materialized against the scanned code.
        testutil::scan_checkout(&wt).unwrap();
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let out = db
            .q("MATCH (:Note {fqn: 'implementation.note.code-ref'})-[:Details]->(x) RETURN x.fqn")
            .unwrap();
        assert!(
            out.contains(real),
            "the Details edge must materialize to the scanned code: {out}"
        );
        let count = db
            .q("MATCH (:Note {fqn: 'implementation.note.code-ref'})-[:Details]->(x) RETURN count(*)")
            .unwrap();
        assert_eq!(count.lines().last().map(str::trim), Some("1"), "{count}");
        drop(db);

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
        let run = |args: &[&str]| {
            testutil::ApgCommand::new(args)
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
        let run = |args: &[&str]| {
            testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // Author the claim through the CLI while the code target is still in
        // the scanned graph — no hand-written apg/layers node files.
        let add_note = ["node", "add", "implementation", "note", "deadlock-note"];
        let out = run(&add_note);
        assert!(
            out.status.success(),
            "apg {add_note:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let add_details = ["edge", "add", "details", NOTE_FQN, CLAIMED_CODE];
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
        let rm_details = ["edge", "rm", "details", NOTE_FQN, CLAIMED_CODE];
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
