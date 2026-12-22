//! E2E tests for `apg plan`. Real I/O only; every test is `#[ignore]`d and
//! runs through `cargo test-e2e`.

mod common;

use apg::artifacts;
use apg::artifacts::stamp::{grant, issue, relevant_set};
use apg::graph::{Graph, Location, Node, NodeKind};
use apg::layers;
use apg::load;
use apg::plan_cmd::*;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo, ScratchGuard, av, nf, task_recs, with_cwd, wt_commit_paths};
use lbug::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A temp repo with a real project context for `foo` (R4 — non-git
/// fixtures are gone): the worktree on branch `foo` carries a real DB
/// (Module/File/Struct + an UnresolvedTarget) and a fresh scan_meta.
/// Returns `(wt_apg_root, repo, wt_root)`. Tags are module-prefixed so
/// parallel tests in other modules never collide on a temp dir.
fn fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("plan-{name}"));
    let wt = repo.start_project("foo");
    register_project(&repo, "foo");
    db_at(&wt);
    testutil::write_scan_meta(
        &wt.join(specs::LAYOUT),
        Some(&repo.head_sha()),
        true,
        "2026-09-07T00:00:00Z",
    );
    (wt.join(specs::LAYOUT), repo, wt)
}

/// A project context for plan tests that never open the branch DB: a real
/// git repo whose worktree `foo` on branch `foo` hosts the per-worktree plan
/// store, but with NO code DB — so every plan write takes the JSONL-only path
/// (`write_jsonl_and_reingest` skips both the projection and the stale gate
/// when `db.lbug` is absent). Returns `(wt_apg_root, repo, wt_root)`.
fn plan_store_fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("plan-{name}"));
    let wt = repo.start_project("foo");
    register_project(&repo, "foo");
    (wt.join(specs::LAYOUT), repo, wt)
}

/// Registers `project` at its linked worktree on branch `project` in the main
/// checkout's live project registry — the row `apg project start` writes, which
/// every plan command's named-project store resolution (`project_apg_root`)
/// requires. The raw git2 worktree fixture does not register itself.
fn register_project(repo: &Repo, project: &str) {
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).unwrap();
}

/// A [`plan_store_fixture`] whose **base tree carries a parseable durable
/// spec**: one committed `solution.component.implementer` node file on the
/// default branch, before the project branch is cut. `gate::global_delta_touched`
/// reads that base spec, so a branch cut from it computes a real merge-base
/// delta rather than the fail-safe whole-branch answer an `apg/layers/**`-less
/// base gives. Returns `(wt_apg_root, repo, wt_root)`.
fn specced_plan_store_fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("plan-{name}"));
    layers::write_node(
        &repo.apg_root(),
        &testutil::node("solution", "component", "implementer"),
    )
    .unwrap();
    repo.commit_all("author the base spec");
    let wt = repo.start_project("foo");
    register_project(&repo, "foo");
    (wt.join(specs::LAYOUT), repo, wt)
}

/// Issues exactly one rendered stamp name for `project` through the library
/// issuer [`testutil::issue_plan_stamps`] wraps — [`issue::issue_stamp`], as the
/// signer the grant table covers that name for, resolved the way that seam
/// resolves it. A scenario issues `review:solution` alone so the name a later
/// refusal reports is provably the only one missing.
fn issue_review_stamp(apg_root: &Path, project: &str, rendered: &str) {
    let (name, _kind) = relevant_set::parse_name(rendered).unwrap();
    let signer = grant::GRANTS
        .iter()
        .find(|(agent, _)| grant::check_grant(agent, rendered))
        .map(|(agent, _)| *agent)
        .unwrap();
    issue::issue_stamp(name, rendered, apg_root, project, signer).unwrap();
}

/// Byte snapshot of every file in the worktree's plan store, keyed by path —
/// the store-directory form of the old raw-plan-file snapshot, for the
/// untouched/atomic assertions.
fn store_snapshot(apg_root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    specs::plan_files(apg_root)
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

/// Whether the store's `progress.jsonl` bytes carry a line naming `task` with
/// `status` — the status-apart invariant reads the raw progress file, never
/// the folded `load_plan` view, so a status landing in a task definition cannot
/// satisfy it.
fn progress_has(bytes: &[u8], task: &str, status: &str) -> bool {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|line| line["fqn"] == task && line["status"] == status)
}

/// The parsed JSON objects of a JSONL byte buffer. The phase-file comparison
/// reads the stored record, never only its bytes: the one-way completion latch
/// is the only field a status save may add.
fn jsonl_values(bytes: &[u8]) -> Vec<serde_json::Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The projected `Task` row's `status` in the worktree's branch DB — the last
/// line of the one-column query output, empty when the row is absent.
fn db_task_status(apg_root: &Path, task: &str) -> String {
    let db = artifacts::ArtifactDb::open(apg_root).unwrap();
    let out = db
        .q(&format!(
            "MATCH (t:Task {{fqn: {}}}) RETURN t.status",
            artifacts::lit(task)
        ))
        .unwrap();
    out.lines().last().unwrap_or_default().trim().to_string()
}

/// The projected `completion` cell of every `PlanPhase` in `db_path`, keyed by
/// its `number` — the seed-side spelling the authored digest folds.
fn db_completion_cells(db_path: &Path) -> Vec<(String, String)> {
    let db = lbug::Database::new(db_path, testutil::fixture_db_config().read_only(true)).unwrap();
    let conn = Connection::new(&db).unwrap();
    let (_, rows) = apg::splice::seed::query_rows(
        &conn,
        "MATCH (p:PlanPhase) RETURN p.number, p.completion ORDER BY p.number",
    )
    .unwrap();
    rows.iter()
        .map(|row| {
            (
                apg::splice::seed::cell(row, 0),
                apg::splice::seed::cell(row, 1),
            )
        })
        .collect()
}

/// The authored/transient DB labels a full tree re-projection detaches before
/// re-merging — the code graph's own labels are never touched. `PlanPhase` is
/// deliberately absent: its `completion` cell is scan-projected and the phase
/// record's re-merge never writes that column, so the row is updated in place.
const AUTHORED_LABELS: &[&str] = &[
    "Requirement",
    "Stakeholder",
    "User",
    "Note",
    "DomainGroup",
    "Entity",
    "Value",
    "Service",
    "System",
    "Container",
    "Component",
    "Person",
    "Constraint",
    "Task",
    "Feedback",
];

/// Resolve a layer directory name back to its [`layers::Layer`].
fn layer_of_dir(dir: &str) -> layers::Layer {
    *layers::Layer::ALL
        .iter()
        .find(|l| l.layer_dir() == dir)
        .unwrap_or_else(|| panic!("unknown layer dir `{dir}`"))
}

/// The FQN a node file's identity derives to (`<layer>.<type>.<name>`).
fn node_file_fqn(n: &layers::NodeFile) -> String {
    format!("{}.{}.{}", n.layer, n.node_type, n.name)
}

/// The single Agent a task-authoring case assigns — [`db_at`]'s shared graph
/// carries the matching `agent.implementer` roster node, so the assignment
/// universe resolves it.
fn assigned_agent() -> Vec<String> {
    vec!["agent.implementer".to_string()]
}

/// One per-kind operation edge for the task-authoring calls.
fn task_op(kind: &str, verb: &str, target: &str, new_fqn: &str) -> TaskOperation {
    TaskOperation {
        kind: kind.to_string(),
        verb: verb.to_string(),
        target: target.to_string(),
        new_fqn: new_fqn.to_string(),
    }
}

/// Every authored/transient FQN the live DB currently carries — the detach set
/// a full tree re-projection replaces. Queried per label so code nodes
/// (`Module`/`File`/`Struct`/`Function`/`UnresolvedTarget`/`Scan`) are never
/// touched.
fn authored_fqns_in_db(apg_root: &Path) -> BTreeSet<String> {
    let db = artifacts::ArtifactDb::open(apg_root).unwrap();
    let conn = db.conn().unwrap();
    let mut out = BTreeSet::new();
    for label in AUTHORED_LABELS {
        let rows = conn
            .query(&format!("MATCH (n:{label}) RETURN n.fqn"))
            .unwrap();
        for row in rows {
            if let Some(v) = row.first() {
                let fqn = v.to_string();
                if !fqn.is_empty() {
                    out.insert(fqn);
                }
            }
        }
    }
    out
}

/// Re-project the fixture worktree's whole authored tree into the DB so the DB
/// carries exactly the rows `tree_authored_identity` assembles — the fixture
/// half of `is_fresh`'s authored/transient reconciliation.
///
/// 1. **Pairing completion**: fixtures write only the out half of an authored
///    edge, but `layers::ingest_tree` requires both halves. Every authored
///    node's in-edge set is rebuilt from the assembled out-edges (a minimal
///    file is materialised for an authored target that has none yet).
/// 2. **Planned registration**: every `implemented-by` target the tree
///    references but the branch database's code universes do not know is
///    registered as a `status: planned` code node in the projected stream (the
///    `PlannedNode` record below), so the tree digest classifies it Pending
///    instead of drifting and the DB materialises the authored→code edge.
/// 3. **Full re-projection**: detach every authored/transient FQN the DB
///    carries, then re-merge the durable tree plus the transient plan/feedback
///    legs.
fn reproject_layers(apg_root: &Path) {
    // 1. Pairing completion.
    let mut nodes = layers::read_existing_nodes(apg_root).unwrap();
    let mut required: BTreeMap<String, Vec<layers::InEdge>> = BTreeMap::new();
    for n in &nodes {
        let source = node_file_fqn(n);
        for oe in &n.out {
            if layers::parse_fqn(&oe.target).is_ok() {
                required
                    .entry(oe.target.clone())
                    .or_default()
                    .push(layers::InEdge {
                        kind: oe.kind.clone(),
                        source: source.clone(),
                        properties: oe.properties.clone(),
                    });
            }
        }
    }
    for n in &mut nodes {
        let f = node_file_fqn(n);
        let mut want = required.remove(&f).unwrap_or_default();
        want.sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
        if n.in_edges != want {
            n.in_edges = want;
            let path =
                layers::node_file_path(apg_root, layer_of_dir(&n.layer), &n.node_type, &n.name);
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::write(&path, serde_json::to_string_pretty(n).unwrap()).unwrap();
        }
    }
    for (target, in_edges) in required {
        let (layer, node_type, name) = layers::parse_fqn(&target).unwrap();
        let nf = layers::NodeFile {
            layer: layer.layer_dir().to_string(),
            node_type,
            name,
            body: String::new(),
            properties: BTreeMap::new(),
            out: Vec::new(),
            in_edges,
        };
        let path = layers::node_file_path(apg_root, layer, &nf.node_type, &nf.name);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&path, serde_json::to_string_pretty(&nf).unwrap()).unwrap();
    }

    // 2. Planned registration.
    let (scanned, mut planned) = artifacts::code_universes(apg_root).unwrap();
    let mut registered: Vec<String> = Vec::new();
    for n in &nodes {
        for oe in &n.out {
            if oe.kind == "implemented-by"
                && layers::classify_code_ref(&oe.target, &scanned, &planned)
                    == layers::CodeRefStatus::Drift
            {
                planned.insert(oe.target.clone());
                registered.push(oe.target.clone());
            }
        }
    }
    registered.sort();
    registered.dedup();

    // 3. Full re-projection.
    let mut records = layers::ingest_tree(apg_root, &scanned, &planned).unwrap();
    for fqn in &registered {
        records.push(Record::PlannedNode {
            fqn: fqn.clone(),
            kind: "module".to_string(),
            name: String::new(),
            parent: String::new(),
        });
    }
    for f in specs::plan_files(apg_root)
        .into_iter()
        .chain(specs::trans_mirror_files(apg_root))
    {
        records.extend(specs::read_jsonl(&f).unwrap());
    }
    // `code_universes` reads through the worktree's live session (lazily
    // starting one); the fixture's direct DB open below needs the session
    // closed, so take the rebuild guard (session.lock) across it.
    let _guard = apg::session::RebuildGuard::acquire(apg_root).unwrap();
    let deletes = authored_fqns_in_db(apg_root);
    artifacts::reingest_layers(apg_root, &deletes, &records).unwrap();
}

/// Builds the fixture's only artifact: a real DB + load files under `dir/apg`
/// (used by `fixture`).
fn db_at(dir: &Path) {
    let mut g = Graph::default();
    g.nodes.insert(
        "github.com/x/y".to_string(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(
        "src/store.go".to_string(),
        Node {
            kind: NodeKind::File,
            location: Some(Location {
                path: "src/store.go".into(),
                start: 0,
                end: 0,
                start_line: 1,
                end_line: 100,
            }),
            code_type: "src".to_string(),
            ..Node::default()
        },
    );
    g.nodes.insert(
        "github.com/x/y.Store".to_string(),
        Node {
            kind: NodeKind::Struct,
            location: Some(Location {
                path: "src/store.go".into(),
                start: 0,
                end: 40,
                start_line: 1,
                end_line: 40,
            }),
            code_type: "src".to_string(),
            ..Node::default()
        },
    );
    g.contains
        .insert(("github.com/x/y".to_string(), "src/store.go".to_string()));
    g.contains.insert((
        "src/store.go".to_string(),
        "github.com/x/y.Store".to_string(),
    ));

    // An unresolved reference — real-code checks must NOT treat it as
    // implementation code (the apply gate's realization check, REVIEW).
    g.nodes.insert(
        "github.com/x/y.Missing".to_string(),
        Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some("external".to_string()),
            ..Node::default()
        },
    );

    // The branch graph's Agent roster `task_assignment_universes` reads: every
    // task-authoring scenario assigns `agent.implementer`, so the shared graph
    // carries it as the located tier-4 node a scan produces (an `agent` record
    // is not code, so the DB's code universes ignore it).
    g.nodes.insert(
        "agent.implementer".to_string(),
        Node {
            kind: NodeKind::Agent,
            location: Some(Location {
                path: ".opencode/agents/implementer.md".into(),
                start: 0,
                end: 0,
                start_line: 1,
                end_line: 546,
            }),
            code_type: "docs".to_string(),
            ..Node::default()
        },
    );

    let ldir = dir.join("apg").join(specs::TRANS).join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    load::build_load_files(&g, &ldir).unwrap();
    let db = testutil::schema_db_at(&dir.join("apg").join(specs::TRANS).join("db.lbug"));
    let conn = Connection::new(&db).unwrap();
    load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);

    // The DB is the only artifact the fixture builds: `code_universes` /
    // `PreviousScan::capture` / `tree_authored_identity` all read it.
    let apg_root = dir.join(specs::LAYOUT);
    // Project any pre-existing durable layers the fixture already carries (a
    // baseline authored on `main` before the branch was cut) so the DB agrees
    // with `tree_authored_identity` from the outset.
    reproject_layers(&apg_root);
}

/// Writes a plan for `foo` into the split store with one phase containing one
/// target-less task: its title+status record plus the phase `Contains` edge,
/// through the shared [`task_recs`] builder. Returns the store directory.
fn write_plan(apg_root: &Path) -> PathBuf {
    let mut records = vec![Record::PlanPhase {
        fqn: "foo/plan.phase-01".to_string(),
        number: 1,
        title: "P1".to_string(),
        deliverable: "D".to_string(),
        status: "pending".to_string(),
        completion: None,
    }];
    records.extend(task_recs("", "", "", ""));
    records.push(Record::Contains {
        from: "foo/plan.phase-01".to_string(),
        to: "foo/plan.phase-01.task-1".to_string(),
        properties: layers::NodeProperties::default(),
    });
    write_plan_jsonl(apg_root, "foo", &records).unwrap();
    specs::plan_store_dir(apg_root)
}

/// Seed a fixture task's status directly in `progress.jsonl` — the write a
/// legal status transition would make, for a fixture whose `task_recs` seed is
/// the legacy `pending` the transition matrix no longer admits.
fn seed_task_status(apg_root: &Path, task: &str, status: &str) {
    let mut records = load_plan(apg_root, "foo").unwrap();
    for record in &mut records {
        if let Record::Task { fqn, status: s, .. } = record
            && fqn == task
        {
            *s = status.to_string();
        }
    }
    store::save_store(apg_root, "foo", &records).unwrap();
}

/// Writes an arbitrary layers node file with the given `(kind, target)`
/// out-edges (raw file write; the fixture commits it).
fn write_node_file(
    apg_root: &Path,
    layer: &str,
    node_type: &str,
    name: &str,
    edges: &[(&str, &str)],
) {
    let l = match layer {
        "requirements" => apg::layers::Layer::Requirements,
        "domain" => apg::layers::Layer::Domain,
        "solution" => apg::layers::Layer::Solution,
        "implementation" => apg::layers::Layer::Implementation,
        "global" => apg::layers::Layer::Global,
        other => panic!("bad layer `{other}`"),
    };
    let node = nf(layer, node_type, name, edges);
    let path = apg::layers::node_file_path(apg_root, l, node_type, name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string_pretty(&node).unwrap()).unwrap();
    reproject_layers(apg_root);
}

/// The one real Component every task-authoring scenario names as its
/// mandatory `implements` target (`solution.component.implementer`, authored
/// by [`author_component`]).
const IMPLEMENTS: &str = "solution.component.implementer";

/// Author one real `solution.component.<name>` node into the scenario's own
/// worktree — the mandatory `implements` target `validate_task_assignment`
/// resolves out of the solution layer — and re-anchor the recorded scan (the
/// new node file moves the tree's authored identity, so a following
/// write-through would otherwise read the branch graph as stale).
fn author_component(apg_root: &Path, name: &str) {
    write_node_file(apg_root, "solution", "component", name, &[]);
    testutil::write_scan_meta(
        apg_root,
        Some(&wt_head(apg_root.parent().unwrap())),
        false,
        "2026-09-07T00:00:00Z",
    );
}

/// A minimal green plan: phase-01 (no tasks, no planned nodes, no feedback) —
/// the gates other than coverage are vacuous. The phase's review evidence is
/// the `review:implementation-phase-1` stamp [`write_plan_jsonl`] issues after
/// the save, so the verify gate's stamp gate sees it and coverage/realization
/// are the subject.
fn bare_plan() -> Vec<Record> {
    green_reviewed(&[Record::PlanPhase {
        fqn: "foo/plan.phase-01".to_string(),
        number: 1,
        title: "P1".to_string(),
        deliverable: "D".to_string(),
        status: "pending".to_string(),
        completion: None,
    }])
}

/// The fixture's plan records as the store saves them. A phase's review
/// evidence is no longer a recorded revision: it is the
/// `review:implementation-phase-<n>` stamp [`write_plan_jsonl`] (or the
/// scenario itself) issues through
/// [`testutil::issue_implementation_phase_stamps`] after the save, so this
/// helper hands the caller's record set through unchanged.
fn green_reviewed(records: &[Record]) -> Vec<Record> {
    records.to_vec()
}

/// The phase records of `records` alone — the store seed that declares the plan
/// before any task status lands (see [`write_plan_jsonl`]).
fn phase_definitions(records: &[Record]) -> Vec<Record> {
    records
        .iter()
        .filter(|record| matches!(record, Record::PlanPhase { .. }))
        .cloned()
        .collect()
}

/// [`store::save_store`] with each declared phase's
/// `review:implementation-phase-<n>` stamp issued after the phase definitions
/// are saved (see [`green_reviewed`]) and the full record set saved once more,
/// so that save derives the one-way completion latch from a non-empty task
/// set, every task `done` or `cancelled`, a valid
/// `review:implementation-phase-<n>` stamp and zero open Feedback — the
/// seeding helper of the split store.
///
/// The first save lands the phase definitions alone: the issuer enumerates the
/// phases from the store, and a task status seeded at the same time would let
/// a non-empty task set of `done`/`cancelled` tasks derive its phase complete
/// the moment the valid stamp lands with zero open Feedback. The stamp
/// evidence is an authored-digest input, so a branch DB still projecting the
/// pre-stamp verdict would refuse the latch save stale — the phases-only seed
/// instead lands every terminal status through the save that also re-projects
/// the verdict.
fn write_plan_jsonl(apg_root: &Path, project: &str, records: &[Record]) -> anyhow::Result<()> {
    store::save_store(apg_root, project, &phase_definitions(records))?;
    testutil::issue_implementation_phase_stamps(apg_root, project)?;
    store::save_store(apg_root, project, &green_reviewed(records))
}

/// [`write_through`] with the same stamp-issued completion seed as
/// [`write_plan_jsonl`]: the phase definitions, the declared phases' stamps,
/// then the full write-through that derives the latch from a non-empty task
/// set, every task `done` or `cancelled`, a valid
/// `review:implementation-phase-<n>` stamp and zero open Feedback.
fn write_through_green(apg_root: &Path, project: &str, records: &[Record]) -> anyhow::Result<()> {
    write_through(apg_root, project, &phase_definitions(records))?;
    testutil::issue_implementation_phase_stamps(apg_root, project)?;
    write_through(apg_root, project, &green_reviewed(records))
}

/// The worktree branch's HEAD sha — the branch an auto-commit would land
/// on. `repo.head_sha()` reads the main checkout's HEAD, which a worktree
/// commit could never move, so transience assertions must check this one.
fn wt_head(wt: &Path) -> String {
    git2::Repository::open(wt)
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id()
        .to_string()
}

/// No `Feedback`/`Note` record is orphaned (each still has its
/// `Reviews`/`Details` edge) and no plan-family edge points at a record
/// that no longer exists. Under `feedback-follows-its-target` a removed
/// target's `Feedback` is deleted together with its `Reviews` edge, so no
/// `Feedback` is retained when its target goes; a retained item is only a
/// transient leftover — an out-of-band target removal, a restricted scan's
/// config-scope view, or the crash window — which the law does not police.
fn assert_no_orphans(records: &[Record]) {
    let node_fqns: BTreeSet<&str> = records.iter().filter_map(artifacts::node_fqn).collect();
    for r in records {
        if let Record::Feedback { fqn, .. } = r {
            assert!(
                records
                    .iter()
                    .any(|e| matches!(e, Record::Reviews { from, .. } if from == fqn)),
                "orphan Feedback `{fqn}` (no Reviews edge)"
            );
        }
        if let Record::Note { fqn, .. } = r {
            assert!(
                records
                    .iter()
                    .any(|e| matches!(e, Record::Details { from, .. } if from == fqn)),
                "orphan Note `{fqn}` (no Details edge)"
            );
        }
        if let Some((from, to)) = artifacts::edge_endpoints(r) {
            // A removed target's Feedback and its Reviews edge are deleted
            // together, so a Reviews target may name a removed plan-family
            // record only as a transient leftover (an out-of-band removal, a
            // restricted scan's view, or the crash window); every other
            // endpoint must still resolve.
            let reviewed_target_may_dangle = matches!(r, Record::Reviews { .. });
            for (endpoint, may_dangle) in [(from, false), (to, reviewed_target_may_dangle)] {
                if may_dangle {
                    continue;
                }
                // Durable requirement FQNs are not in the transient plan
                // store; every plan-family endpoint must resolve.
                if endpoint.starts_with("foo/plan") || endpoint.starts_with("foo/feedback-") {
                    assert!(
                        node_fqns.contains(endpoint),
                        "edge endpoint `{endpoint}` points at a removed record"
                    );
                }
            }
        }
    }
}

/// e2e tier -- real I/O: every test here writes the transient plan store
/// and node files on disk, opens `db.lbug`, runs git, or spawns the `apg`
/// binary. Each is `#[ignore]`d, so a plain `cargo test` never runs one;
/// the only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_done_is_assertion_only_and_undone_reverses() {
        const TASK: &str = "foo/plan.phase-01.task-1";
        let (apg_root, repo, _wt) = fixture("assertion-done");
        let _path = write_plan(&apg_root);
        // A done assertion needs a started task: seed the transition's source
        // directly (the write `apg plan start` would make).
        seed_task_status(&apg_root, TASK, "started");

        let tasks_path = specs::plan_store_dir(&apg_root).join("tasks-1.jsonl");
        let progress_path = specs::plan_store_dir(&apg_root).join("progress.jsonl");
        let before = store_snapshot(&apg_root);
        assert!(
            before.contains_key(&tasks_path) && before.contains_key(&progress_path),
            "the split store seeds a task definition and a progress line: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        // Mark the task done.
        plan_done_at(&apg_root, "foo", TASK).unwrap();

        // The status-apart invariant, end to end on the raw split store: the
        // task definition and every other bucket are byte-identical, and
        // `progress.jsonl` is the one that gained the `done` line. The done
        // assertion is also phase 1's completion evidence, so the phase file may
        // gain its stored one-way latch beside the unchanged definition.
        let phase_path = specs::plan_store_dir(&apg_root).join("phase-1.jsonl");
        let after_done = store_snapshot(&apg_root);
        assert_eq!(
            after_done.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>(),
            "a status transition must not add or remove a store file"
        );
        assert_eq!(
            after_done[&tasks_path], before[&tasks_path],
            "a status transition must not rewrite the task definition"
        );
        for (path, bytes) in &before {
            if path == &progress_path || path == &phase_path {
                continue;
            }
            assert_eq!(
                &after_done[path],
                bytes,
                "a status transition must touch only progress.jsonl and the phase latch: {}",
                path.display()
            );
        }
        // The phase file may gain only the stored latch: every line is
        // identical except the `plan_phase` record, which gains
        // `completion: true` (the phase file also carries the phase's
        // `contains` edges, and those stay untouched).
        let before_phase = jsonl_values(&before[&phase_path]);
        let after_phase = jsonl_values(&after_done[&phase_path]);
        assert_eq!(
            before_phase.len(),
            after_phase.len(),
            "the latch adds no phase file line"
        );
        let mut latched = 0;
        for (old, new) in before_phase.iter().zip(after_phase.iter()) {
            if new["type"] != "plan_phase" {
                assert_eq!(old, new, "the phase file may gain only the stored latch");
                continue;
            }
            latched += 1;
            assert_eq!(
                new.get("completion"),
                Some(&serde_json::Value::Bool(true)),
                "the done assertion must store the phase's completion latch: {new}"
            );
            let mut old = old.clone();
            let mut new = new.clone();
            old.as_object_mut().unwrap().remove("completion");
            new.as_object_mut().unwrap().remove("completion");
            assert_eq!(old, new, "the phase file may gain only the stored latch");
        }
        assert_eq!(latched, 1, "phase 1 carries exactly one plan-phase record");
        assert_ne!(
            after_done[&progress_path], before[&progress_path],
            "progress.jsonl must gain the done line"
        );
        assert!(
            progress_has(&after_done[&progress_path], TASK, "done"),
            "progress.jsonl must carry the task's done line: {}",
            String::from_utf8_lossy(&after_done[&progress_path])
        );
        // The projection carried the folded status into the branch DB.
        assert_eq!(
            db_task_status(&apg_root, TASK),
            "done",
            "the projected Task row must read the folded status"
        );

        // The folded read still reports `done` (the load-bearing store read).
        let recs = load_plan(&apg_root, "foo").unwrap();
        let status = recs
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == TASK => Some(status.as_str()),
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "done");

        // Assertion-only: no promotion side effects — the plan file still
        // carries only the task's status flip.

        // `done` is terminal: re-reading the store after the assertion finds
        // the task still `done`, with the task definition byte-identical and
        // the projected row still `done`.
        let after_terminal = store_snapshot(&apg_root);
        assert_eq!(
            after_terminal[&tasks_path], before[&tasks_path],
            "a terminal done must not rewrite the task definition"
        );
        assert!(
            progress_has(&after_terminal[&progress_path], TASK, "done"),
            "progress.jsonl must carry the task's done line: {}",
            String::from_utf8_lossy(&after_terminal[&progress_path])
        );
        assert_eq!(
            db_task_status(&apg_root, TASK),
            "done",
            "the projected Task row must read the folded status after done"
        );
        let recs = load_plan(&apg_root, "foo").unwrap();
        let status = recs
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == TASK => Some(status.as_str()),
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "done");

        // The "progress last" write order is internal, so prove its observable
        // consequence instead: one save that both edits the task definition and
        // flips its status must leave `progress.jsonl` carrying the final status
        // and the projected Task row reading it — the progress projection ran
        // after the definition projection.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        for r in &mut recs {
            if let Record::Task { fqn, title, status } = r
                && fqn == TASK
            {
                *title = "T2".to_string();
                *status = "done".to_string();
            }
        }
        store::save_store(&apg_root, "foo", &recs).unwrap();
        let combined = store_snapshot(&apg_root);
        assert_ne!(
            combined[&tasks_path], before[&tasks_path],
            "the task-definition edit must land in tasks-1.jsonl"
        );
        assert!(
            progress_has(&combined[&progress_path], TASK, "done"),
            "progress.jsonl must carry the final status: {}",
            String::from_utf8_lossy(&combined[&progress_path])
        );
        assert_eq!(
            db_task_status(&apg_root, TASK),
            "done",
            "the projected Task row must carry the final status"
        );

        testutil::remove(&repo);
    }

    /// E2E: a phase carrying its stored completion latch is terminal
    /// (`domain.constraint.plan-complete-phase-is-immutable`). Every plan-store
    /// mutation that would move its definition, its task set or a task status is
    /// refused naming the terminal phase, and no Feedback item may
    /// be attached to the phase or one of its tasks, nor reopened once latched —
    /// while a resolve and an action, which never reopen an item, stay allowed.
    /// The guard is per phase: a task still lands on an unlatched phase, and
    /// `apg plan phase add <project> <n>` stays legal because authoring a new
    /// phase is not a write into the latched one.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn terminal_latch_refuses_plan_writes_but_allows_phase_add() {
        const TASK: &str = "foo/plan.phase-01.task-1";
        let (apg_root, repo, wt) = fixture("terminal-latch");
        author_component(&apg_root, "implementer");

        // Phase 1 latches: its non-empty task set is one done task under the
        // valid `review:implementation-phase-1` stamp `write_plan_jsonl` issues
        // and zero open Feedback. Phase 2 stays unlatched (no tasks).
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: TASK.to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: TASK.to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        let latched = load_plan(&apg_root, "foo").unwrap();
        assert!(
            latched.iter().any(|r| matches!(
                r,
                Record::PlanPhase {
                    number: 1,
                    completion: Some(true),
                    ..
                }
            )),
            "a non-empty task set of done/cancelled tasks, a valid implementation-phase stamp and zero open Feedback must latch phase 1: {latched:?}"
        );
        let before = store_snapshot(&apg_root);

        let terminal = "complete (terminal)";
        let refused = |res: anyhow::Result<()>, what: &str| {
            let err = res.unwrap_err().to_string();
            assert!(
                err.contains(terminal),
                "{what} must name the terminal phase: {err}"
            );
        };

        // Every definition write into the latched phase is refused.
        let mut recs = latched.clone();
        refused(
            plan_update_phase_at("foo", &mut recs, 1, Some("P1b"), Some("D1b"), None),
            "a phase update",
        );
        refused(
            plan_add_task_at(
                &apg_root,
                "foo",
                &mut recs,
                1,
                2,
                "T2",
                &assigned_agent(),
                Some(IMPLEMENTS),
                &[],
            ),
            "a task add",
        );
        refused(
            plan_update_task_at(
                &apg_root,
                "foo",
                &mut recs,
                1,
                1,
                Some("T1b"),
                None,
                None,
                None,
            ),
            "a task update",
        );
        refused(
            plan_rm_task_at(&apg_root, "foo", 1, 1, true),
            "a task removal",
        );
        // Status moves are frozen with the phase, and the phase's review
        // evidence is its `review:implementation-phase-1` stamp, not a plan
        // write: re-issuing that stamp cannot reopen the terminal latch.
        refused(plan_start_at(&apg_root, "foo", TASK), "a start");
        refused(plan_done_at(&apg_root, "foo", TASK), "a done");
        refused(plan_cancel_at(&apg_root, "foo", TASK), "a cancel");
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        // The phase itself: --force cannot cascade a terminal phase.
        refused(
            plan_rm_phase_at(&apg_root, "foo", 1, false),
            "a phase removal",
        );
        refused(
            plan_rm_phase_at(&apg_root, "foo", 1, true),
            "a forced phase removal",
        );
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "every refused write must leave the plan store byte-identical"
        );

        // No Feedback may be attached to the terminal phase or its task.
        let p = apg::artifacts::parse_args(&[
            "foo/plan.phase-01".to_string(),
            "--body".to_string(),
            "late review".to_string(),
        ]);
        let err = apg::review_cmd::apply_review_add(&apg_root, &p)
            .unwrap_err()
            .to_string();
        assert!(err.contains(terminal), "{err}");
        let p = apg::artifacts::parse_args(&[
            TASK.to_string(),
            "--body".to_string(),
            "late review".to_string(),
        ]);
        let err = apg::review_cmd::apply_review_add(&apg_root, &p)
            .unwrap_err()
            .to_string();
        assert!(err.contains(terminal), "{err}");
        assert_eq!(store_snapshot(&apg_root), before);

        // An item filed before the latch is frozen against a reopen, while a
        // resolve (which clears it) and an action (which never reopens one)
        // stay allowed.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "filed before the latch".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-1".to_string(),
            to: "foo/plan.phase-01".to_string(),
        });
        write_through(&apg_root, "foo", &recs).unwrap();
        let filed = store_snapshot(&apg_root);
        let err = apg::review_cmd::set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "open",
            Some("rejected".to_string()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(terminal), "{err}");
        assert_eq!(
            store_snapshot(&apg_root),
            filed,
            "a refused reject writes nothing"
        );
        apg::review_cmd::set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("fixed".to_string()),
        )
        .unwrap();
        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-1", "foo", "resolved", None)
            .unwrap();

        // The guard is per phase, not plan-wide: a task still lands on the
        // unlatched phase 2, and its definition still updates.
        // The skeleton boundary reads the phase on disk: issue the seam after
        // the phase definitions landed and before the first task add.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut recs,
            2,
            1,
            "T1",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[],
        )
        .unwrap();
        plan_update_phase_at("foo", &mut recs, 2, Some("P2b"), None, None).unwrap();
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Task { fqn, .. } if fqn == "foo/plan.phase-02.task-1"
        )));

        // `apg plan phase add <project> <n>` stays legal while a phase is
        // latched: authoring a sibling phase is not a write into the terminal
        // one, so a blanket guard over the authoring surface would wrongly
        // refuse it.
        let out = testutil::spawn_apg(&["plan", "phase", "add", "foo", "3", "--title", "P3"], &wt);
        assert!(
            out.status.success(),
            "plan phase add beside a latched phase: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(
            recs.iter()
                .any(|r| matches!(r, Record::PlanPhase { number: 3, .. })),
            "the added sibling phase must land: {recs:?}"
        );
        assert!(
            recs.iter().any(|r| matches!(
                r,
                Record::PlanPhase {
                    number: 1,
                    completion: Some(true),
                    ..
                }
            )),
            "the latched phase stays latched: {recs:?}"
        );

        testutil::remove(&repo);
    }

    /// E2E: resolving the last blocking Feedback latches its phase in the same
    /// invocation through the store's one write, and the latched verdict then
    /// survives a tree change into the re-scanned database's projected
    /// `PlanPhase.completion` column — the terminal phase refusing phase and
    /// task writes throughout.
    ///
    /// The phase is derived-incomplete only because an open item reviews it: its
    /// non-empty task set is one terminal task and it holds the valid
    /// `review:implementation-phase-1` stamp [`write_through_green`] issues,
    /// but an open Feedback reviews it, so the stored latch stays absent and
    /// the projection reads `false`. `apg review resolve` of that
    /// item clears the blocking set and the same invocation re-derives the
    /// latch from the non-empty task set, every task `done` or `cancelled`,
    /// the valid stamp and zero open Feedback through `save_store`; the
    /// projected column flips to `true`. A tree change
    /// and a hermetic re-scan then re-project the column from the persisted
    /// latch — still `true` — and the phase is terminal, refusing a phase update
    /// and a task update.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/transient mirrors/db.lbug/git/scan); run via cargo test-e2e"]
    fn resolving_the_last_blocking_feedback_latches_the_phase_across_a_rescan() {
        const TASK: &str = "foo/plan.phase-01.task-1";
        let (apg_root, repo, wt) = fixture("resolve-latch-rescan");
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");

        // Phase 1 derives incomplete only because `foo/feedback-1` is open: its
        // task set is non-empty, its one task is terminal under the valid
        // `review:implementation-phase-1` stamp `write_through_green` issues,
        // and the open Feedback breaks the zero-open-Feedback condition.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: TASK.to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: TASK.to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "rework before the phase may close".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        write_through_green(&apg_root, "foo", &records).unwrap();

        // Blocked by the open item: the stored latch is absent and the
        // projection reads the phase incomplete.
        let unlatched = load_plan(&apg_root, "foo").unwrap();
        assert!(
            unlatched.iter().any(|r| matches!(
                r,
                Record::PlanPhase {
                    number: 1,
                    completion: None,
                    ..
                }
            )),
            "the open Feedback must keep the phase from latching: {unlatched:?}"
        );
        assert_eq!(
            db_completion_cells(&db_path),
            vec![("1".to_string(), "false".to_string())],
            "a phase still blocked by an open item projects incomplete"
        );

        // Resolving the last blocking item zeroes the open Feedback, so the
        // non-empty task set, every task done or cancelled and the valid stamp
        // latch the phase in the same invocation through the store's one write.
        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-1", "foo", "resolved", None)
            .unwrap();
        let latched = load_plan(&apg_root, "foo").unwrap();
        assert!(
            latched.iter().any(|r| matches!(
                r,
                Record::PlanPhase {
                    number: 1,
                    completion: Some(true),
                    ..
                }
            )),
            "the resolve must persist the stored completion latch: {latched:?}"
        );
        assert_eq!(
            db_completion_cells(&db_path),
            vec![("1".to_string(), "true".to_string())],
            "the same invocation must project the newly latched phase complete"
        );

        // A tree change and a re-scan: the projected column is scan-derived from
        // the persisted latch, not the in-process predicate.
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(
            wt.join("src/store.go.scan.jsonl"),
            testutil::code_payload("example.com/x", "src/store.go", &["Store"]),
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();
        assert_eq!(
            db_completion_cells(&db_path),
            vec![("1".to_string(), "true".to_string())],
            "the re-scanned projection must still read the phase complete from its stored latch"
        );

        // Terminal: phase and task writes are refused.
        let terminal = "complete (terminal)";
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        let err = plan_update_phase_at("foo", &mut recs, 1, Some("P1b"), None, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(terminal),
            "a phase update must name the terminal phase: {err}"
        );
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        let err = plan_update_task_at(
            &apg_root,
            "foo",
            &mut recs,
            1,
            1,
            Some("T1b"),
            None,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(terminal),
            "a task update must name the terminal phase: {err}"
        );

        testutil::remove(&repo);
    }

    /// E2E: the four-status transition matrix through the grouped CLI leaf —
    /// `apg plan task status <project> <task-fqn> started|done|cancelled`
    /// admits `planned`→`started`, `started`→`done`, and `planned` or
    /// `started`→`cancelled`; every other move is refused naming the source
    /// status and leaves the store byte-identical. The accepted-in-syntax
    /// fourth token `planned` is refused by name as an unreachable target
    /// state — no re-open transition exists, even from a terminal task — and an
    /// unknown token is refused naming all four spellings. `apg plan undone`
    /// is retired at dispatch: an unknown subcommand, before any project or
    /// store resolution.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/process); run via cargo test-e2e"]
    fn plan_status_verbs_admit_the_four_legal_moves_and_refuse_the_rest() {
        const T1: &str = "foo/plan.phase-01.task-1";
        const T2: &str = "foo/plan.phase-01.task-2";
        const T3: &str = "foo/plan.phase-01.task-3";
        let (apg_root, repo, wt) = fixture("status-matrix");
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
            completion: None,
        }];
        for (k, task) in [T1, T2, T3].into_iter().enumerate() {
            records.push(Record::Task {
                fqn: task.to_string(),
                title: format!("T{}", k + 1),
                status: "planned".to_string(),
            });
            records.push(Record::AssignedTo {
                from: task.to_string(),
                to: "agent.implementer".to_string(),
            });
            records.push(Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: task.to_string(),
                properties: layers::NodeProperties::default(),
            });
        }
        store::save_store(&apg_root, "foo", &records).unwrap();
        // The first `started` in phase 1 is the first-start boundary: issue the
        // plan-boundary reviews the gate recomputes over this on-disk store.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let progress_path = specs::plan_store_dir(&apg_root).join("progress.jsonl");

        // A refused move exits non-zero, names the source status, and leaves the
        // store byte-identical (the core bails before its write).
        let assert_refused = |argv: &[&str], reason: &str| {
            let before = store_snapshot(&apg_root);
            let out = testutil::spawn_apg(argv, &wt);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{argv:?} must refuse: {stderr}");
            assert!(stderr.contains(reason), "{argv:?}: {stderr}");
            assert_eq!(
                store_snapshot(&apg_root),
                before,
                "{argv:?} must leave the store byte-identical"
            );
        };

        // The leaf accepts the `planned` token syntactically but refuses it by
        // name: no core moves a task back to `planned`, so it is an unreachable
        // target state rather than a re-open transition, and the status holds.
        assert_refused(
            &["plan", "task", "status", "foo", T1, "planned"],
            "`planned` is not a reachable task-status target",
        );
        // Any other token is an unknown state naming all four spellings.
        assert_refused(
            &["plan", "task", "status", "foo", T1, "paused"],
            "unknown task status `paused` — the accepted states are planned|started|done|cancelled",
        );

        // `planned` → `started` → `done` on task-1, with a second `started`
        // refused from the `started` source.
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", T1, "started"], &wt);
        assert!(
            out.status.success(),
            "task status started on a planned task: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_refused(
            &["plan", "task", "status", "foo", T1, "started"],
            "only a `planned` task may start",
        );
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", T1, "done"], &wt);
        assert!(
            out.status.success(),
            "task status done on a started task: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // `done` is refused from a `planned` source (task-2 before it is
        // cancelled) ...
        assert_refused(
            &["plan", "task", "status", "foo", T2, "done"],
            "only a `started` task may be done",
        );
        // ... then `planned` → `cancelled` is accepted.
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", T2, "cancelled"], &wt);
        assert!(
            out.status.success(),
            "task status cancelled on a planned task: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // `started` → `cancelled` on task-3.
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", T3, "started"], &wt);
        assert!(
            out.status.success(),
            "task status started on a planned task: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", T3, "cancelled"], &wt);
        assert!(
            out.status.success(),
            "task status cancelled on a started task: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // `done` and `cancelled` are terminal: every further move is refused
        // from them.
        assert_refused(
            &["plan", "task", "status", "foo", T1, "started"],
            "only a `planned` task may start",
        );
        assert_refused(
            &["plan", "task", "status", "foo", T2, "started"],
            "only a `planned` task may start",
        );
        assert_refused(
            &["plan", "task", "status", "foo", T1, "done"],
            "only a `started` task may be done",
        );
        assert_refused(
            &["plan", "task", "status", "foo", T3, "done"],
            "only a `started` task may be done",
        );
        assert_refused(
            &["plan", "task", "status", "foo", T1, "cancelled"],
            "only a `planned` or `started` task may be cancelled",
        );
        assert_refused(
            &["plan", "task", "status", "foo", T3, "cancelled"],
            "only a `planned` or `started` task may be cancelled",
        );
        // The accepted `planned` token stays an unreachable target even from a
        // terminal task: no re-open transition is invented and the status holds.
        assert_refused(
            &["plan", "task", "status", "foo", T1, "planned"],
            "`planned` is not a reachable task-status target",
        );

        let progress = std::fs::read(&progress_path).unwrap();
        for (task, status) in [(T1, "done"), (T2, "cancelled"), (T3, "cancelled")] {
            assert!(
                progress_has(&progress, task, status),
                "progress.jsonl must carry {task}'s {status} line: {}",
                String::from_utf8_lossy(&progress)
            );
        }

        // `apg plan undone` is retired at dispatch: an unknown subcommand.
        let err = cmd_plan(&av(&["undone", "foo", T1])).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown apg plan subcommand: undone"),
            "{err}"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/db): a task note has no store home — `plan_note_at`
    /// refuses with a named message and persists neither its `Note` nor its
    /// `Details` edge: it never resolves or creates the plan store and the
    /// branch DB never materializes a note.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_note_has_no_store_home() {
        let (apg_root, repo, _wt) = fixture("task-note");
        let store_dir = specs::plan_store_dir(&apg_root);
        assert!(!store_dir.exists(), "fixture starts with no plan store");

        let err = plan_note_at(
            &apg_root,
            "foo",
            "foo/plan.phase-01.task-1",
            "deviation: the Store uses a byte slice, not a file handle",
            "note",
        )
        .unwrap_err();
        let msg = err.to_string();
        // The named refusal precedes store resolution — not `no plan`.
        assert!(msg.contains("plan note refused"), "{msg}");
        assert!(msg.contains("no store home"), "{msg}");
        assert!(msg.contains("never persisted"), "{msg}");
        assert!(msg.contains("report to the coordinator"), "{msg}");

        // Never resolved, never created: no store directory, hence no store
        // file and no `Note`/`Details` record anywhere.
        assert!(
            !store_dir.exists(),
            "a refused plan note must not create the plan store: {}",
            store_dir.display()
        );
        assert!(specs::plan_files(&apg_root).is_empty());

        // ...and the note never lands in the live DB either.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (n:Note) RETURN count(*)")
            .unwrap()
            .to_string();
        assert!(
            out.lines().last() == Some("0"),
            "a note must never be persisted: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_rejects_unrealized_planned_node() {
        let (apg_root, repo, _wt) = fixture("apply-gate");

        // A plan whose task Builds a planned node whose FQN has NO real code
        // in the graph (the code was claimed-done but is missing).
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // The gate rejects: the planned node does not resolve to real code.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(err.to_string().contains("coherence gate blocked"), "{err}");
        assert!(err.to_string().contains("github.com/x/y.Gateway"), "{err}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_passes_when_planned_node_realized_and_feedback_resolved() {
        let (apg_root, repo, _wt) = fixture("apply-gate-ok");

        // The planned node's FQN resolves to the fixture's real Struct.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "resolved".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // Green: every planned node is realized, all feedback resolved.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    /// A seed DB's authored digest folds the same `PlanPhase.completion`
    /// vocabulary a full rebuild's assembled digest does — the derived
    /// `true`/`false` verdict `ingest` projects and the empty string
    /// `build_load_files` writes for an absent one — so the seed guard's
    /// eligibility test cannot diverge from the tree on a plan-only change-set.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/load files/db.lbug); run via cargo test-e2e"]
    fn seed_and_tree_authored_identity_agree_on_each_phases_derived_completion() {
        let repo = Repo::new("plan-completion-digest");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let apg_root = wt.join(specs::LAYOUT);

        // The store: phase 1's task set is non-empty and every task is terminal
        // under the valid `review:implementation-phase-1` stamp
        // `write_plan_jsonl` issues (through
        // `testutil::issue_implementation_phase_stamps`) with zero open
        // Feedback, so the phase derives complete; phase 2's task is still
        // `planned`.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D1".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T1".to_string(),
                status: "done".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-02.task-1".to_string(),
                title: "T2".to_string(),
                status: "planned".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-02.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // The branch DB a full scan's load produces: assemble the tree's
        // authored records, ingest (which projects each phase's derived
        // completion), then write and COPY the load files.
        let mut load_records =
            layers::ingest_tree(&apg_root, &BTreeSet::new(), &BTreeSet::new()).unwrap();
        for file in specs::plan_files(&apg_root) {
            load_records.extend(specs::read_jsonl(&file).unwrap());
        }
        // The same valid implementation-phase stamp evidence a scan threads into
        // its ingest: the phase-1 stamp `write_plan_jsonl` issued keeps phase 1's
        // projected cell `true` while phase 2's still-`planned` task keeps its
        // own `false` — exactly the evidence `tree_authored_identity` folds.
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&apg_root).unwrap();
        let (graph, _) = apg::ingest::ingest(
            load_records,
            &apg::ingest::IngestOptions {
                blacklist: &[],
                language: "",
                config: None,
                base: None,
                ignore: None,
                stamps: Some(&stamps),
            },
            None,
        );
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        let ldir = apg_root.join(specs::TRANS).join("load");
        std::fs::create_dir_all(&ldir).unwrap();
        load::build_load_files(&graph, &ldir).unwrap();
        let db = testutil::schema_db_at(&db_path);
        let conn = Connection::new(&db).unwrap();
        load::copy_from(&conn, &ldir).unwrap();
        drop(conn);
        drop(db);

        // The seed's own digest equals the tree's with both derived values in
        // play: the seed-side column list carries `completion`.
        assert_eq!(
            apg::splice::seed::seed_authored_identity(&db_path).unwrap(),
            apg::splice::seed::tree_authored_identity(&apg_root).unwrap(),
            "the seed DB must fold each phase's derived completion like the tree"
        );
        // ... and those cells are the projected verdicts, not two matching
        // blanks: the complete phase and the incomplete one each keep their own.
        assert_eq!(
            db_completion_cells(&db_path),
            vec![
                ("1".to_string(), "true".to_string()),
                ("2".to_string(), "false".to_string())
            ],
            "each phase's projected completion cell must be the derived verdict"
        );

        // The absent shape: a `PlanPhase` graph node carrying no completion
        // folds to the empty-string cell `build_load_files` writes for an
        // absent property — the same cell on both sides of the digest.
        let mut absent = Graph::default();
        absent.nodes.insert(
            "foo/plan.phase-01".to_string(),
            Node {
                kind: NodeKind::PlanPhase,
                number: Some(1),
                title: Some("P1".to_string()),
                deliverable: Some("D1".to_string()),
                status: Some("pending".to_string()),
                completion: None,
                ..Node::default()
            },
        );
        let absent_root = wt.join("absent");
        let absent_ldir = absent_root.join("load");
        std::fs::create_dir_all(&absent_ldir).unwrap();
        load::build_load_files(&absent, &absent_ldir).unwrap();
        let absent_db = absent_root.join("db.lbug");
        let db = testutil::schema_db_at(&absent_db);
        let conn = Connection::new(&db).unwrap();
        load::copy_from(&conn, &absent_ldir).unwrap();
        drop(conn);
        drop(db);
        assert_eq!(
            db_completion_cells(&absent_db),
            vec![("1".to_string(), String::new())],
            "an absent completion is written as the empty string"
        );
        assert_eq!(
            apg::splice::seed::seed_authored_identity(&absent_db).unwrap(),
            apg::splice::seed::assembled_authored_identity(&absent),
            "a PlanPhase carrying no completion must fold the same empty cell on both sides"
        );

        testutil::remove(&repo);
    }

    /// Under the per-worktree live-session contract a `--durable` write goes to
    /// the worktree's live session as one `write` request and returns only
    /// after its durable step completes — so `apg plan verify` reads the
    /// committed database through that session and runs between writes with no
    /// session to save or end.
    ///
    /// `apg node add --durable` sends its write to the live session: the
    /// session applies it to its held connection and its durable step writes
    /// the node file, makes exactly one git commit and re-anchors the `Scan`
    /// row to the post-commit git state before replying. The committed
    /// database therefore agrees with the saved tree exactly —
    /// `seed_authored_identity(db) == tree_authored_identity(tree)` — so the
    /// graph is fresh and the stale precheck (`is_stale` /
    /// `refusal_message`) and the transient write's stale gate accept:
    ///
    /// * `is_fresh` is TRUE over the write's own committed state;
    /// * `is_stale` / `refusal_message` report NO stale, so a transient
    ///   plan/review write is accepted rather than refused.
    ///
    /// `apg plan verify` then runs green between the writes through the live
    /// session, and a transient plan write lands — the completed write induced
    /// no stale state and left nothing pending behind.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/plan store/git/process); run via cargo test-e2e"]
    fn plan_verify_succeeds_between_per_invocation_writes() {
        let (apg_root, repo, wt) = fixture("per-invocation-verify");
        // A green branch plan (no planned nodes, no feedback, no coverage
        // claims), projected into the branch DB.
        write_plan(&apg_root);

        // One durable session write: the live session applies it to its held
        // connection and its durable step writes the node file, makes exactly
        // one commit and refreshes the `Scan` row before replying. A note lives
        // only in the implementation layer
        // (`global.constraint.note-implementation-only`).
        let commits_before = testutil::commit_count(&wt);
        let add = testutil::spawn_apg(
            &[
                "node",
                "add",
                "implementation",
                "note",
                "committed",
                "--body",
                "durable",
                "--durable",
            ],
            &wt,
        );
        assert!(
            add.status.success(),
            "durable node add: {}",
            String::from_utf8_lossy(&add.stderr)
        );

        // The durable session write landed its whole write: the node file is
        // on disk, exactly one commit was made and the projection is readable
        // through the still-live session.
        let note_file = layers::node_file_path(
            &apg_root,
            layers::Layer::Implementation,
            "note",
            "committed",
        );
        assert!(
            note_file.exists(),
            "the durable write invocation must land its node file: {}",
            note_file.display()
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 1,
            "the durable write invocation must land exactly one commit"
        );
        {
            let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
            assert!(
                db.has_node("implementation.note.committed"),
                "the write invocation must project the note into the branch DB"
            );
        }
        let identity = apg::git::repo_identity(&apg_root).unwrap();
        let project_id = apg::session::project_id(&identity).unwrap();
        assert!(
            apg::session::socket::discover(&identity.main_root, &project_id).is_some(),
            "the worktree's live session socket must exist while the session is live"
        );

        // A note names exactly one code FQN (R4): give the just-written note its
        // `details` edge in a second durable session write, so the branch's
        // whole model is `apg spec lint`-clean rather than a details-less note.
        let edge = testutil::spawn_apg(
            &[
                "edge",
                "add",
                "details",
                "implementation.note.committed",
                "github.com/x/y.Store",
                "--durable",
            ],
            &wt,
        );
        assert!(
            edge.status.success(),
            "durable edge add: {}",
            String::from_utf8_lossy(&edge.stderr)
        );

        // The committed state is whole: the database's authored digest equals
        // the saved tree's, so the write's own commit left nothing to reconcile
        // later.
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        assert_eq!(
            apg::splice::seed::seed_authored_identity(&db_path).unwrap(),
            apg::splice::seed::tree_authored_identity(&apg_root).unwrap(),
            "the committed projection must equal the committed tree"
        );

        // `is_fresh` reads that committed state and stays TRUE; plan verify's
        // stale precheck and the transient write's stale gate both route
        // through is_stale / refusal_message: neither refuses.
        assert!(
            apg::git::is_fresh(&apg_root),
            "a completed durable session write must not make the fast path unfresh"
        );
        assert!(
            !apg::git::is_stale(&apg_root),
            "plan verify's stale precheck must not fire between writes"
        );
        assert!(
            apg::git::refusal_message(&apg_root).is_none(),
            "the transient write's stale gate must accept between writes"
        );

        // `plan verify` runs between writes against the committed database,
        // reading through the worktree's live session.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        plan_verify_at(&apg_root, "foo").unwrap();

        // A transient plan write is accepted by the stale gate and lands in the
        // branch DB (not refused with a spurious stale).
        let mut records = load_plan(&apg_root, "foo").unwrap();
        records.push(Record::PlanPhase {
            fqn: "foo/plan.phase-02".to_string(),
            number: 2,
            title: "P2".to_string(),
            deliverable: "the second phase".to_string(),
            status: "pending".to_string(),
            completion: None,
        });
        write_through(&apg_root, "foo", &records).unwrap();
        {
            let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
            assert!(
                db.has_node("foo/plan.phase-02"),
                "the transient plan write must be projected between writes"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_checks_every_planned_node_not_just_builds_targets() {
        let (apg_root, repo, _wt) = fixture("apply-gate-all-planned");

        // Two planned nodes, only one built: the gate must block on the
        // unrealized one even though every Builds edge's target resolves (the
        // per-plan realization check, not a Builds-target check).
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(err.to_string().contains("github.com/x/y.Gateway"), "{err}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_rejects_unresolved_feedback() {
        let (apg_root, repo, _wt) = fixture("apply-feedback");

        // Planned node realizes, but an open Feedback reviews the phase.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(
            err.to_string().contains("unresolved review feedback"),
            "{err}"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_phase_at` updates a phase in place — its task
    /// Contains edges survive — while `--prereq` folds `link`'s `Gates`
    /// set-semantics (a passed set replaces the phase's own outgoing gate
    /// edges, an omitted flag is preserved). An absent target is refused for
    /// all three update cores with the record set left byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_phase_at_preserves_tasks_and_sets_gate_edges() {
        let (apg_root, repo, _wt) = fixture("update-phase");
        author_component(&apg_root, "implementer");

        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D1".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D3".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),

                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            // Two outgoing gates on phase-01: the passed set replaces both.
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-03".into(),
            },
            // An unrelated phase's own gate must never be touched.
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-02".into(),
            },
        ];
        let snapshot = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };

        // Title/deliverable only: the task Contains edge and every gate edge
        // survive; phase-03's own gate is untouched.
        plan_update_phase_at("foo", &mut records, 1, Some("P1b"), Some("D1b"), None).unwrap();
        let phase = records
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase {
                    fqn,
                    title,
                    deliverable,
                    ..
                } if fqn == "foo/plan.phase-01" => Some((title.as_str(), deliverable.as_str())),
                _ => None,
            })
            .unwrap();
        assert_eq!(phase, ("P1b", "D1b"));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-02"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-03"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-03" && to == "foo/plan.phase-02"
        )));

        // A passed set replaces only the phase's own outgoing gate edges;
        // the task Contains edge and the unrelated phase's gate survive.
        let prereqs = vec!["02".to_string()];
        plan_update_phase_at("foo", &mut records, 1, None, None, Some(&prereqs)).unwrap();
        let gates: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(gates, vec!["foo/plan.phase-02"]);
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-03" && to == "foo/plan.phase-02"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));

        // Refuse-absent for all three update cores: no bytes change.
        let before = snapshot(&records);
        assert!(plan_update_phase_at("foo", &mut records, 9, Some("X"), None, None).is_err());
        assert!(
            plan_update_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                9,
                Some("X"),
                None,
                Some(IMPLEMENTS),
                None,
            )
            .is_err()
        );
        assert!(
            plan_update_planned_at(&apg_root, &mut records, "/nope.ts", None, Some("X"), None)
                .is_err()
        );
        assert_eq!(
            snapshot(&records),
            before,
            "every absent-target refusal must leave the store byte-identical"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_task_at` preserves `status` + incident `Reviews` and
    /// re-validates every effective dimension — the assignment via
    /// `validate_task_assignment` (exactly one assigned Agent present in the
    /// branch graph's Agent roster) and the operation edge set via
    /// `validate_task_operations` (per-verb target rules). A supplied dimension
    /// replaces its edge set; an omitted one leaves the edges untouched. Every
    /// invalid assignment or operation is refused before any write.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_task_at_preserves_status_reviews_and_revalidates() {
        let (apg_root, repo, _wt) = fixture("update-task");
        author_component(&apg_root, "implementer");
        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),
                status: "done".into(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: "foo/plan.phase-01.task-1".into(),
                to: IMPLEMENTS.into(),
            },
            Record::StructModify {
                from: "foo/plan.phase-01.task-1".into(),
                to: "github.com/x/y.Store".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            },
        ];
        let snapshot = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };

        // A title-only update leaves the seeded assignment + operation edges
        // intact and preserves `status` + the incident Reviews edge.
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            Some("T2"),
            None,
            None,
            None,
        )
        .unwrap();
        let task = records
            .iter()
            .find_map(|r| match r {
                Record::Task {
                    fqn, title, status, ..
                } if fqn == "foo/plan.phase-01.task-1" => Some((title.as_str(), status.as_str())),
                _ => None,
            })
            .unwrap();
        assert_eq!(task, ("T2", "done"));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Reviews { from, to }
                if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
        )));

        // Omission ≠ clear: an update supplying neither the assignment nor the
        // operation dimension leaves both seeded edges byte-for-byte.
        let before = snapshot(&records);
        plan_update_task_at(&apg_root, "foo", &mut records, 1, 1, None, None, None, None).unwrap();
        assert_eq!(
            snapshot(&records),
            before,
            "omitting the assignment/operation dimensions must leave their edges untouched"
        );

        // A supplied assignment + operation edge set replaces and re-validates
        // both dimensions; `status` + the incident Reviews edge still survive.
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            Some(&assigned_agent()),
            Some(IMPLEMENTS),
            Some(&[task_op("struct", "creates", "github.com/x/y.NewStore", "")]),
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::AssignedTo { from, to }
                if from == "foo/plan.phase-01.task-1" && to == "agent.implementer"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructCreate { from, to }
                if from == "foo/plan.phase-01.task-1" && to == "github.com/x/y.NewStore"
        )));
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::StructModify { .. })),
            "the supplied operation edge set replaces the seeded one"
        );
        let status = records
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == "foo/plan.phase-01.task-1" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(status, "done");
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Reviews { from, to }
                if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
        )));

        // Negatives — each refused before any write.
        let before = snapshot(&records);
        let mut try_case =
            |label: &str, assigned: Option<&[String]>, operations: Option<&[TaskOperation]>| {
                let err = plan_update_task_at(
                    &apg_root,
                    "foo",
                    &mut records,
                    1,
                    1,
                    None,
                    assigned,
                    Some(IMPLEMENTS),
                    operations,
                )
                .unwrap_err();
                assert!(!err.to_string().is_empty(), "{label}");
                assert_eq!(snapshot(&records), before, "{label}: no partial write");
            };
        try_case("no assigned Agent", Some(&[] as &[String]), None);
        try_case("drift Agent", Some(&["agent.ghost".to_string()]), None);
        try_case(
            "invalid verb",
            None,
            Some(&[task_op("struct", "explodes", "github.com/x/y.Store", "")]),
        );
        try_case(
            "creates over real code",
            None,
            Some(&[task_op("struct", "creates", "github.com/x/y.Store", "")]),
        );

        testutil::remove(&repo);
    }

    /// Unit: an empty operation edge set is the core mechanism that drives the
    /// target-less form. An empty operation edge set CLEARS a task's operation
    /// edge to the target-less form (preserving `status`), an omitted operation
    /// edge set leaves the operation edge untouched (omission ≠ clear), and a
    /// target-less task is legal ONLY for `creates`: an empty operation edge set
    /// with a non-`creates` effective verb is refused by
    /// `validate_task_operations` with no partial write. The empty-set mapping
    /// itself lives in `plan_update` (`Some(String::new())`), so this covers the
    /// semantics that flag feeds into `plan_update_task_at`. The task's state is
    /// its operation edge (`StructModify`) plus its stored `status`; there is no
    /// verb/target field to read.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_task_clears_target_to_targetless() {
        let (apg_root, repo, _wt) = fixture("clear-target");
        author_component(&apg_root, "implementer");
        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),
                status: "done".into(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: "foo/plan.phase-01.task-1".into(),
                to: IMPLEMENTS.into(),
            },
            Record::StructModify {
                from: "foo/plan.phase-01.task-1".into(),
                to: "github.com/x/y.Store".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        let snapshot = |recs: &[Record]| -> Vec<String> {
            recs.iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };
        let task_state = |recs: &[Record]| -> (String, String, String) {
            let status = recs
                .iter()
                .find_map(|r| match r {
                    Record::Task { fqn, status, .. } if fqn == "foo/plan.phase-01.task-1" => {
                        Some(status.clone())
                    }
                    _ => None,
                })
                .unwrap();
            let (verb, target) = recs
                .iter()
                .find_map(|r| match r {
                    Record::StructModify { from, to } if from == "foo/plan.phase-01.task-1" => {
                        Some(("modifies".to_string(), to.clone()))
                    }
                    _ => None,
                })
                .unwrap_or_default();
            (verb, target, status)
        };

        // 1. Omission ≠ clear: an update that passes no operation edge leaves
        //    the existing real operation edge exactly as it was.
        let real = (
            "modifies".to_string(),
            "github.com/x/y.Store".to_string(),
            "done".to_string(),
        );
        assert_eq!(task_state(&records), real);
        plan_update_task_at(&apg_root, "foo", &mut records, 1, 1, None, None, None, None).unwrap();
        assert_eq!(
            task_state(&records),
            real,
            "omitting the operation edge must leave it unchanged, not clear it"
        );

        // 2. An empty operation edge set CLEARS the operation edge to the
        //    target-less form; `status` survives the clear.
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            None,
            None,
            Some(&[] as &[TaskOperation]),
        )
        .unwrap();
        assert_eq!(
            task_state(&records),
            (String::new(), String::new(), "done".to_string()),
            "an empty target clears the task to the target-less (no operation edge) form"
        );
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::StructModify { .. })),
            "the cleared operation edge must be gone"
        );

        // 3. Target-less is creates-only. Restore a real target, then empty it
        //    with a non-creates effective verb — both explicitly and by leaving
        //    the stored `modifies` in place — and confirm the refusal plus a
        //    byte-identical record set (no partial write).
        plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            None,
            None,
            Some(&[task_op("struct", "modifies", "github.com/x/y.Store", "")]),
        )
        .unwrap();
        let before = snapshot(&records);
        let err = plan_update_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            None,
            None,
            None,
            Some(&[task_op("struct", "modifies", "", "")]),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("requires a target FQN"),
            "expected the target-less operation refusal, got `{err}`"
        );
        assert_eq!(
            snapshot(&records),
            before,
            "a refused clear must leave the record set byte-identical"
        );

        testutil::remove(&repo);
    }

    /// Unit: `plan_update_planned_at` repoints the parent `Contains` edge while
    /// preserving every other incident edge.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_update_planned_at_repoints_parent_and_preserves_other_edges() {
        let (apg_root, repo, _wt) = fixture("update-planned");
        let mut records = vec![
            Record::PlannedNode {
                fqn: "/todo/app.ts".into(),
                kind: "file".into(),
                name: "app.ts".into(),
                parent: "github.com/x/y.Missing".into(),
            },
            Record::Contains {
                from: "github.com/x/y.Missing".into(),
                to: "/todo/app.ts".into(),
                properties: layers::NodeProperties::default(),
            },
            // A non-Contains incident edge must survive the repoint.
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "/todo/app.ts".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
        ];

        plan_update_planned_at(
            &apg_root,
            &mut records,
            "/todo/app.ts",
            Some("function"),
            Some("app2.ts"),
            Some("github.com/x/y"),
        )
        .unwrap();

        let planned = records
            .iter()
            .find_map(|r| match r {
                Record::PlannedNode {
                    fqn,
                    kind,
                    name,
                    parent,
                } if fqn == "/todo/app.ts" => Some((kind.as_str(), name.as_str(), parent.as_str())),
                _ => None,
            })
            .unwrap();
        assert_eq!(planned, ("function", "app2.ts", "github.com/x/y"));
        let contains: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Contains { from, to, .. } if to == "/todo/app.ts" => Some(from.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            contains,
            vec!["github.com/x/y"],
            "exactly the repointed parent Contains edge"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "/todo/app.ts"
            )),
            "the non-Contains incident edge survives"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-02"
            )),
            "unrelated edges are untouched"
        );

        // An absent planned node is refused (no record count change).
        let before = records.len();
        assert!(
            plan_update_planned_at(&apg_root, &mut records, "/nope.ts", None, Some("x"), None)
                .is_err()
        );
        assert_eq!(records.len(), before);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_creates_accepts_absent_and_planned_targets() {
        let (apg_root, repo, _wt) = fixture("verb-creates");
        author_component(&apg_root, "implementer");
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
            completion: None,
        }];

        // The skeleton boundary reads the phase from the on-disk store: land it
        // and issue the seam before the first task add.
        write_through(&apg_root, "foo", &phase_definitions(&records)).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // A `struct creates` edge against an FQN absent from the scanned graph —
        // and not yet declared anywhere — is accepted, and the task lands the
        // `struct_create` operation edge to that planned destination (the rule
        // is only "not existing real code"; the plan may declare the node
        // later).
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "creates", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        match records
            .iter()
            .find(|r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"))
        {
            Some(Record::Task { title, status, .. }) => {
                assert_eq!(title, "T");
                assert_eq!(status, "planned");
            }
            other => panic!("expected the creates task, got {other:?}"),
        }
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::StructCreate { from, to }
                    if from == "foo/plan.phase-01.task-1"
                        && to == "github.com/x/y.Gateway"
            )),
            "the creates edge targets the absent planned destination"
        );

        // A creates edge against a DB `status: planned` node is accepted: the
        // planned-node universe is the DB's planned nodes UNION the
        // `Record::PlannedNode` records — here the planned FQN was written
        // through (re-ingested `status: planned`) while the records handed to
        // the add carry no PlannedNode record, so the DB half must count.
        let mut with_planned = records.clone();
        with_planned.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        write_through(&apg_root, "foo", &with_planned).unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            2,
            "T2",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "creates", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructCreate { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Gateway"
        )));

        // A creates edge against real scanned code is refused before any Task
        // or operation-edge record lands: `github.com/x/y.Store` is a real
        // Struct in the fixture DB.
        let before = records.len();
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            3,
            "T3",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "creates", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("already resolves to scanned code"),
            "{err}"
        );
        assert_eq!(records.len(), before, "a refused creates leaves no record");

        // A `modifies` of the still-planned FQN is accepted: the planned node is
        // licensed at verify by another task's earlier `creates` of the same
        // FQN (the creates above), so the operation edge lands on the task.
        let mut modified = records.clone();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut modified,
            1,
            4,
            "T4",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "modifies", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        assert!(
            modified.iter().any(|r| matches!(
                r,
                Record::StructModify { from, to }
                    if from == "foo/plan.phase-01.task-4"
                        && to == "github.com/x/y.Gateway"
            )),
            "the modifies edge lands on the planned destination"
        );

        // A `deletes` of the planned FQN is still refused — only a creates
        // builds a planned node, and deletes targets existing scanned code only.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            3,
            "T3",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "deletes", "github.com/x/y.Gateway", "")],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("is a planned node, not scanned code"), "{msg}");
        assert_eq!(records.len(), before, "a refused deletes leaves no record");

        // A task with an empty operation edge set is a valid target-less
        // activity in the scratch project worktree: only its Task, assigned-to
        // and implements records and its phase Contains record land, with no
        // operation edge at all.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            3,
            "T3",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[],
        )
        .unwrap();
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Task { fqn, title, .. }
                    if fqn == "foo/plan.phase-01.task-3" && title == "T3"
            )),
            "the target-less task lands"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Contains { from, to, .. }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-3"
            )),
            "the target-less task keeps its phase Contains edge"
        );
        assert_eq!(
            records.len(),
            before + 4,
            "a target-less task adds only its Task + assigned-to + implements + Contains records, no operation edge"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_creates_refuses_real_scanned_code() {
        let (apg_root, repo, _wt) = fixture("verb-creates-real");
        author_component(&apg_root, "implementer");
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
            completion: None,
        }];

        // `github.com/x/y.Store` is a real Struct in the fixture DB — a
        // creates against it is refused before any Task record lands.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "creates", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("already resolves to scanned code"),
            "{err}"
        );
        assert!(
            records.iter().all(
                |r| !matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1")
            ),
            "a refused creates must not leave a partial Task record"
        );

        testutil::remove(&repo);
    }

    /// Strict-surface repro: the plan's own `status: planned` placeholder must
    /// NOT be silently re-declared. Re-declaring the SAME FQN is refused,
    /// naming the retirement of planned updates plus the grouped removal
    /// (`apg plan planned rm foo /todo/app.ts` — the project is derived from
    /// the plan FQNs); the parent correction the old upsert performed now goes
    /// through `plan_update_planned_at`, which repoints the parent `Contains`
    /// edge in place.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_planned_redeclares_own_placeholder_with_corrected_parent() {
        let (apg_root, repo, _wt) = fixture("planned-redeclare");
        write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();

        // First declaration: a planned File whose parent is an UnresolvedTarget
        // (not code — and not a valid Contains pair, so no DB edge is ever
        // merged for it). The write-through re-ingests the placeholder as a
        // `status: planned` File row.
        plan_add_planned_at(
            &apg_root,
            &mut records,
            "file",
            "/todo/app.ts",
            "app.ts",
            Some("github.com/x/y.Missing"),
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();

        // Re-declaring the SAME FQN is refused (no implicit upsert), naming the
        // planned-update retirement and the grouped rm follow-up, and the
        // on-disk store is byte-identical.
        let before = store_snapshot(&apg_root);
        let err = plan_add_planned_at(
            &apg_root,
            &mut records,
            "file",
            "/todo/app.ts",
            "app.ts",
            Some("github.com/x/y"),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already declared"), "{msg}");
        assert!(
            msg.contains("updating a planned node is retired"),
            "the retirement wording: {msg}"
        );
        assert!(
            msg.contains("apg plan planned rm foo /todo/app.ts"),
            "full grouped rm command with the derived project: {msg}"
        );
        assert!(
            !msg.contains("apg plan planned update"),
            "the hint must never advertise a retired planned update: {msg}"
        );
        assert!(!msg.contains("update  "), "no empty project segment: {msg}");
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "a refused planned re-declaration must not touch the plan store"
        );

        // The parent correction goes through the update core, which repoints
        // the parent Contains edge in place (set-semantics for parent).
        plan_update_planned_at(
            &apg_root,
            &mut records,
            "/todo/app.ts",
            None,
            None,
            Some("github.com/x/y"),
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();

        // Plan records: one PlannedNode at the FQN with the corrected parent,
        // and exactly one Contains record to it (the old parent edge was
        // repointed, not duplicated).
        let recs = load_plan(&apg_root, "foo").unwrap();
        let parents: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::PlannedNode { fqn, parent, .. } if fqn == "/todo/app.ts" => {
                    Some(parent.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            parents,
            vec!["github.com/x/y"],
            "the planned record carries the corrected parent"
        );
        let contains: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Contains { from, to, .. } if to == "/todo/app.ts" => Some(from.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            contains,
            vec!["github.com/x/y"],
            "exactly the corrected parent Contains edge"
        );

        // DB: the placeholder is still a `status: planned` File (not real
        // code), and the corrected parent's Contains edge is the only one.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let out = db
            .q("MATCH (n:File {fqn: '/todo/app.ts'}) RETURN n.status")
            .unwrap();
        assert!(out.contains("planned"), "DB placeholder row: {out}");
        let out = db
            .q("MATCH (p)-[:Contains]->(f:File {fqn: '/todo/app.ts'}) RETURN p.fqn")
            .unwrap();
        assert!(
            out.contains("github.com/x/y"),
            "DB corrected parent edge: {out}"
        );
        assert!(
            !out.contains("github.com/x/y.Missing"),
            "no stale parent edge: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    /// Positive control: a FQN that IS real scanned code is still refused,
    /// with the existing message wording.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_planned_refuses_real_scanned_code() {
        let (apg_root, repo, _wt) = fixture("planned-real");
        let _path = write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();

        // `github.com/x/y.Store` is a real Struct in the fixture DB — planning
        // over it is refused before any record lands.
        let err = plan_add_planned_at(
            &apg_root,
            &mut records,
            "struct",
            "github.com/x/y.Store",
            "Store",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("already resolves to a `Struct` code node"),
            "{err}"
        );
        assert!(
            records.iter().all(
                |r| !matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Store")
            ),
            "a refused planned node must not leave a record"
        );

        testutil::remove(&repo);
    }

    /// An FQN that matches only an `UnresolvedTarget` is not code: the planned
    /// declaration lands (the old `code_label` probe counted the unresolved
    /// row and refused).
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_planned_ignores_unresolved_targets() {
        let (apg_root, repo, _wt) = fixture("planned-unresolved");
        let _path = write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();

        plan_add_planned_at(
            &apg_root,
            &mut records,
            "function",
            "github.com/x/y.Missing",
            "Missing",
            None,
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        assert!(records.iter().any(
            |r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Missing")
        ));

        testutil::remove(&repo);
    }

    /// The verb contract for the two existing-code verbs: both refuse an FQN
    /// that does not resolve in the scanned graph; `modifies` accepts a still
    /// planned FQN (licensed at verify by an earlier `creates`), `deletes`
    /// refuses it (only real scanned code may be deleted), and both land on
    /// real scanned code.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_modifies_deletes_require_real_scanned_code() {
        let (apg_root, repo, _wt) = fixture("verb-modifies");
        author_component(&apg_root, "implementer");
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
            completion: None,
        }];

        // modifies/deletes with an unresolvable (drift) FQN are refused.
        for verb in ["modifies", "deletes"] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                Some(IMPLEMENTS),
                &[task_op("struct", verb, "github.com/x/y.Nope", "")],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
        }
        // A still-planned FQN: `modifies` is accepted — the planned node is
        // licensed at verify by another task's earlier `creates` of the same
        // FQN — while `deletes` targets real scanned code only and is refused.
        // The skeleton boundary reads the phase from the on-disk store: land it
        // and issue the seam before the first task add.
        write_through(&apg_root, "foo", &phase_definitions(&records)).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let mut with_planned = records.clone();
        with_planned.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut with_planned,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "modifies", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        assert!(with_planned.iter().any(|r| matches!(
            r,
            Record::StructModify { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Gateway"
        )));
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut with_planned,
            1,
            2,
            "T2",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "deletes", "github.com/x/y.Gateway", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("is a planned node, not scanned code"),
            "{err}"
        );

        // modifies/deletes with a real scanned FQN are accepted; the operation
        // edge lands on the task record.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "modifies", "github.com/x/y.Store", "")],
        )
        .unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            2,
            "T2",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "deletes", "github.com/x/y.Store", "")],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructModify { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Store"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructDelete { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Store"
        )));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_renames_moves_validate_source_and_new_fqn() {
        let (apg_root, repo, wt) = fixture("verb-rename");
        author_component(&apg_root, "implementer");
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
            completion: None,
        }];
        let before = records.len();

        // A renames/moves source that does not resolve in the scanned graph is
        // refused for both verbs.
        for verb in ["renames", "moves"] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                Some(IMPLEMENTS),
                &[task_op(
                    "struct",
                    verb,
                    "github.com/x/y.Nope",
                    "github.com/x/y.Gateway",
                )],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
        }
        // A rename without the destination is refused.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "renames", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(err.to_string().contains("requires --target"), "{err}");

        // A destination that already resolves to scanned code is refused before
        // any record lands — both against another real node and against the
        // source itself.
        for (verb, to) in [
            ("renames", "src/store.go"),
            ("moves", "github.com/x/y.Store"),
        ] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                Some(IMPLEMENTS),
                &[task_op("struct", verb, "github.com/x/y.Store", to)],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("must not collide with existing code"),
                "{verb}: {err}"
            );
        }
        assert_eq!(
            records.len(),
            before,
            "a refused rename/move leaves no record"
        );

        // A renames/moves whose source is real and whose destination is absent
        // from the scanned graph is accepted: the per-kind operation edge points
        // at the source, and a `target` destination edge carries the new FQN.
        // The skeleton boundary reads the phase from the on-disk store: land it
        // and issue the seam before the first task add.
        write_through(&apg_root, "foo", &phase_definitions(&records)).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op(
                "struct",
                "renames",
                "github.com/x/y.Store",
                "github.com/x/y.Store2",
            )],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructRename { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Store"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from == "foo/plan.phase-01.task-1"
                    && to == "github.com/x/y.Store2"
        )));

        // A planned destination is accepted too: the plan's planned-node
        // universe admits a `Record::PlannedNode` — only real scanned code is
        // refused as a destination.
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            2,
            "T2",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op(
                "struct",
                "moves",
                "github.com/x/y.Store",
                "github.com/x/y.Gateway",
            )],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::StructMove { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Store"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from == "foo/plan.phase-01.task-2"
                    && to == "github.com/x/y.Gateway"
        )));

        // The operation edge and the destination edge both survive a write
        // round-trip — the destination must not be dropped.
        write_through(&apg_root, "foo", &records).unwrap();
        let reloaded = load_plan(&apg_root, "foo").unwrap();
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::StructRename { from, to }
                if from.as_str() == "foo/plan.phase-01.task-1"
                    && to.as_str() == "github.com/x/y.Store"
        )));
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from.as_str() == "foo/plan.phase-01.task-1"
                    && to.as_str() == "github.com/x/y.Store2"
        )));
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::StructMove { from, to }
                if from.as_str() == "foo/plan.phase-01.task-2"
                    && to.as_str() == "github.com/x/y.Store"
        )));
        assert!(reloaded.iter().any(|r| matches!(
            r,
            Record::Target { from, to }
                if from.as_str() == "foo/plan.phase-01.task-2"
                    && to.as_str() == "github.com/x/y.Gateway"
        )));

        // ...and both render, the destination folded in as the `->` arrow.
        let rendered = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &wt);
        assert!(
            rendered.status.success(),
            "render must succeed: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        let stdout = String::from_utf8_lossy(&rendered.stdout);
        for needle in [
            "struct rename `github.com/x/y.Store` -> `github.com/x/y.Store2`",
            "struct move `github.com/x/y.Store` -> `github.com/x/y.Gateway`",
        ] {
            assert!(
                stdout.contains(needle),
                "render must keep the destination (`{needle}`):\n{stdout}"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_invalid_verbs_and_flag_combinations_refused() {
        let (apg_root, repo, _wt) = fixture("verb-flags");
        author_component(&apg_root, "implementer");
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: "P1".to_string(),
            deliverable: "D".to_string(),
            status: "pending".to_string(),
            completion: None,
        }];

        // Unknown verb refused.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "explodes", "github.com/x/y.Store", "")],
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid task verb"), "{err}");

        // An operation edge without a target FQN is meaningless — refused.
        for verb in ["modifies", "deletes", "renames", "moves"] {
            let err = plan_add_task_at(
                &apg_root,
                "foo",
                &mut records,
                1,
                1,
                "T",
                &assigned_agent(),
                Some(IMPLEMENTS),
                &[task_op("struct", verb, "", "github.com/x/y.Gateway")],
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("requires a target FQN"),
                "{verb}: {err}"
            );
        }

        // --target is only valid for renames/moves.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op(
                "struct",
                "creates",
                "github.com/x/y.Gateway",
                "github.com/x/y.Gateway2",
            )],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("only valid for renames/moves"),
            "{err}"
        );

        // A target-less activity (no operation edge) still authors.
        // The skeleton boundary reads the phase from the on-disk store: land it
        // and issue the seam before the first task add.
        write_through(&apg_root, "foo", &phase_definitions(&records)).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[],
        )
        .unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"
        )));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn task_verb_old_format_records_default_to_creates() {
        // A task record authored before the verb model (no verb/target keys)
        // parses with the default verb `creates` and no target — the transient
        // plan store is forward-compatible with old-format tasks.
        let dir = std::env::temp_dir().join(format!("apg-plan-verb-parse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"task","fqn":"foo/plan.phase-01.task-1","title":"T","kind":"source","tier":"","status":"pending"}"#,
        )
        .unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        match &recs[0] {
            Record::Task { status, .. } => {
                assert_eq!(status, "pending");
            }
            other => panic!("expected a task record, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_task_rejects_nonexistent_phase() {
        let (apg_root, repo, _wt) = fixture("task-no-phase");
        author_component(&apg_root, "implementer");
        write_plan(&apg_root); // plan has phase-01 only

        let mut records = load_plan(&apg_root, "foo").unwrap();
        // A task under phase 02 (not authored) is rejected before any write.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            2,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("no such phase"), "{err}");
        assert!(
            records.iter().all(
                |r| !matches!(r, Record::Task { fqn, .. } if fqn.starts_with("foo/plan.phase-02"))
            ),
            "a rejected task must not leave a partial Task record"
        );

        testutil::remove(&repo);
    }

    /// E2E, CLI: a task names exactly one `implements` Component. `apg plan task
    /// add …` refuses an absent, an empty and a repeated `--implements`, `apg
    /// plan task update …` refuses to clear the claim, and exactly one real
    /// Component — authored into this scenario's own worktree — is accepted and
    /// replaces the stored claim.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_task_implements_is_exactly_one_through_the_cli() {
        const OTHER: &str = "solution.component.reviewer";
        let (apg_root, repo, wt) = fixture("task-implements");
        author_component(&apg_root, "implementer");
        author_component(&apg_root, "reviewer");
        // The phase-add boundary reads the tier chain: issue the seam before
        // the phase add, then again once the phase is on disk for the first
        // task add.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        let out = testutil::spawn_apg(
            &[
                "plan",
                "phase",
                "add",
                "foo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
            &wt,
        );
        assert!(
            out.status.success(),
            "phase add: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // The task-authoring argvs: the verb's positionals plus one repeatable
        // `--implements` per supplied value.
        fn argv<'a>(verb: &'a str, implements: &[&'a str]) -> Vec<&'a str> {
            let mut args = vec!["plan", "task", verb, "foo", "1", "1", "--title", "T"];
            for value in implements {
                args.push("--implements");
                args.push(value);
            }
            args
        }
        let add_task = |implements: &[&str]| {
            let mut args = argv("add", implements);
            args.push("--assigned-to");
            args.push("agent.implementer");
            testutil::spawn_apg(&args, &wt)
        };

        // Absent: a task implements exactly one Component.
        let out = add_task(&[]);
        assert!(
            !out.status.success(),
            "an absent --implements must be refused"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("implements exactly one Component"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Empty: an empty value names no Component.
        let out = add_task(&[""]);
        assert!(
            !out.status.success(),
            "an empty --implements must be refused"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("implements exactly one Component"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Repeated: two Components are one too many.
        let out = add_task(&[IMPLEMENTS, OTHER]);
        assert!(
            !out.status.success(),
            "a repeated --implements must be refused"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("pass --implements <component-fqn> once (got 2)"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !specs::plan_store_dir(&apg_root)
                .join("tasks-1.jsonl")
                .exists(),
            "every refused task add must leave no task definition"
        );

        // Exactly one real Component: accepted, and the claim lands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let out = add_task(&[IMPLEMENTS]);
        assert!(
            out.status.success(),
            "exactly one --implements must be accepted: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let claims = |root: &Path| -> Vec<String> {
            load_plan(root, "foo")
                .unwrap()
                .into_iter()
                .filter_map(|r| match r {
                    Record::Implements { from, to } if from == "foo/plan.phase-01.task-1" => {
                        Some(to)
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(claims(&apg_root), vec![IMPLEMENTS.to_string()]);

        // Cleared: an update may neither empty nor clear the claim.
        let before = store_snapshot(&apg_root);
        let out = testutil::spawn_apg(&argv("update", &[""]), &wt);
        assert!(
            !out.status.success(),
            "an empty --implements on update must be refused"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("implements exactly one Component"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = testutil::spawn_apg(&argv("update", &[IMPLEMENTS, OTHER]), &wt);
        assert!(
            !out.status.success(),
            "a repeated --implements on update must be refused"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("pass --implements <component-fqn> once (got 2)"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "a refused implements change must leave the store byte-identical"
        );

        // Exactly one real Component replaces the stored claim.
        let out = testutil::spawn_apg(&argv("update", &[OTHER]), &wt);
        assert!(
            out.status.success(),
            "a one-Component update must be accepted: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(claims(&apg_root), vec![OTHER.to_string()]);

        testutil::remove(&repo);
    }

    /// E2E: `apg plan <group> add` resolves the NAMED project's worktree root
    /// for every side effect — the spec lock and the assignment/operation
    /// validation universes — not the cwd checkout's.
    ///
    /// Two worktrees: `foo` carries the only DB (with the `agent.implementer`
    /// roster and the `github.com/x/y` code universes); `bar` carries neither.
    /// Authoring `foo`'s plan from inside `bar`'s worktree must therefore
    /// succeed — under the old cwd-root resolution the assignment would read
    /// bar's empty Agent roster as drift, and the operation target would read
    /// bar's absent scanned graph as drift.
    #[test]
    #[ignore = "e2e tier: real I/O (two worktrees/plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_validates_and_writes_the_named_projects_root_not_the_cwd() {
        let repo = Repo::new("plan-add-named-root");
        let foo_wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let foo_apg = foo_wt.join(specs::LAYOUT);
        db_at(&foo_wt);
        author_component(&foo_apg, "implementer");
        testutil::write_scan_meta(
            &foo_apg,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        // A second, DB-less project worktree — the cwd the authoring runs from.
        let bar_wt = repo.start_project("bar");
        register_project(&repo, "bar");
        // The phase-add boundary reads foo's tier chain: issue the seam before
        // the add, then again once foo's phase is on disk for the first task.
        testutil::issue_plan_stamps(&foo_apg, "foo").unwrap();

        let phase = testutil::spawn_apg(
            &[
                "plan",
                "phase",
                "add",
                "foo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
            &bar_wt,
        );
        assert!(
            phase.status.success(),
            "phase add must write foo's store from bar: {}",
            String::from_utf8_lossy(&phase.stderr)
        );

        // The Agent roster and the operation target live in foo's DB only: from
        // bar they must still resolve against the named project's graph.
        testutil::issue_plan_stamps(&foo_apg, "foo").unwrap();
        let task = testutil::spawn_apg(
            &[
                "plan",
                "task",
                "add",
                "foo",
                "1",
                "1",
                "--title",
                "T",
                "--assigned-to",
                "agent.implementer",
                "--implements",
                IMPLEMENTS,
                "--module-modify",
                "github.com/x/y",
            ],
            &bar_wt,
        );
        assert!(
            task.status.success(),
            "task add must validate against foo's graph from bar: {}",
            String::from_utf8_lossy(&task.stderr)
        );

        // The records landed in foo's store, not the cwd's.
        assert!(
            specs::plan_store_dir(&foo_apg).exists(),
            "the named project's store must hold the authored plan"
        );
        let records = store::load_store(&foo_apg, "foo").unwrap();
        assert!(
            records.iter().any(
                |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1")
            ),
            "the task must be in foo's store"
        );
        assert!(
            !specs::plan_store_dir(&bar_wt.join(specs::LAYOUT)).exists(),
            "the cwd project's store must stay untouched"
        );

        testutil::remove(&repo);
    }

    /// `apg plan link` is retired along with `plan_link_at`; the set-semantics
    /// now live in `plan_update_phase_at`, which refuses an absent phase before
    /// any write — the plan store stays untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_link_rejects_nonexistent_phase() {
        let (apg_root, repo, _wt) = fixture("link-no-phase");
        write_plan(&apg_root); // plan has phase-01 only
        let before = store_snapshot(&apg_root);

        let err = plan_update_phase_at(
            "foo",
            &mut load_plan(&apg_root, "foo").unwrap(),
            2,
            Some("ghost"),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a phase of `foo`"), "{err}");
        // The store is untouched (no partial write).
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "an absent-phase update must not touch the plan store"
        );

        testutil::remove(&repo);
    }

    /// Int (fixture repo/branch DB): `apg plan phase|task|planned add` refuses
    /// an existing entity, naming the full follow-up commands (`apg plan phase
    /// update foo 1` / `apg plan phase rm foo 1` for the phase arm, and the
    /// retirement plus `apg plan planned rm foo /todo/app.ts` for the planned
    /// arm, whose project is derived from the plan FQNs), leaving the existing
    /// Contains/Reviews edges intact and the plan store untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_subentities_refuse_existing_and_preserve_edges() {
        let (apg_root, repo, _wt) = fixture("add-refuse-existing");
        author_component(&apg_root, "implementer");
        write_plan(&apg_root);
        let mut records = load_plan(&apg_root, "foo").unwrap();
        records.push(Record::PlannedNode {
            fqn: "/todo/app.ts".into(),
            kind: "file".into(),
            name: "app.ts".into(),
            parent: "github.com/x/y".into(),
        });
        records.push(Record::Contains {
            from: "github.com/x/y".into(),
            to: "/todo/app.ts".into(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        write_through(&apg_root, "foo", &records).unwrap();
        let before = store_snapshot(&apg_root);

        // Re-adding the existing phase is refused, naming update/rm.
        let err = plan_add_phase_at(
            &apg_root,
            "foo",
            &mut records,
            "foo/plan",
            1,
            "P1b",
            "D",
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(
            err.to_string().contains("apg plan phase update foo 1"),
            "{err}"
        );
        assert!(err.to_string().contains("apg plan phase rm foo 1"), "{err}");
        assert_eq!(store_snapshot(&apg_root), before);

        // Re-adding the existing task is refused; its phase Contains edge and
        // incident Reviews edge survive.
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T2",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(
            err.to_string().contains("apg plan task update foo 1 1"),
            "{err}"
        );
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Reviews { from, to }
                if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
        )));

        // Re-adding the existing planned node is refused; its parent Contains
        // edge survives.
        let err = plan_add_planned_at(
            &apg_root,
            &mut records,
            "file",
            "/todo/app.ts",
            "app.ts",
            Some("github.com/x/y"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("already declared"), "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("updating a planned node is retired"),
            "the retirement wording: {msg}"
        );
        assert!(
            msg.contains("apg plan planned rm foo /todo/app.ts"),
            "full grouped rm command with the derived project: {msg}"
        );
        assert!(
            !msg.contains("apg plan planned update"),
            "the hint must never advertise a retired planned update: {msg}"
        );
        assert!(!msg.contains("update  "), "no empty project segment: {msg}");
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "github.com/x/y" && to == "/todo/app.ts"
        )));
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "every refused add leaves the plan store untouched"
        );

        testutil::remove(&repo);
    }

    /// Int: `apg plan link` is retired (unknown subcommand); `apg plan phase
    /// update <project> <n> --prereq` replaces only that phase's outgoing Gates
    /// edges (set-semantics), leaving other phases and incoming edges intact.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_link_retired_and_update_phase_sets_gate_edges() {
        let (apg_root, repo, wt) = fixture("link-retired");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-04".into(),
                number: 4,
                title: "P4".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),

                status: "pending".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
            // A second outgoing gate on phase-01: the passed set replaces both.
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-04".into(),
            },
            // A later phase gating phase-01: an incoming edge, must survive.
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-01".into(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // `apg plan link` is retired at dispatch: an unknown subcommand.
        let err = cmd_plan(&["link".to_string(), "foo".to_string(), "1".to_string()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown apg plan subcommand: link"),
            "{err}"
        );

        // The update-phase arm folds link's set-semantics through cmd_plan.
        with_cwd(&wt, || {
            cmd_plan(&[
                "phase".to_string(),
                "update".to_string(),
                "foo".to_string(),
                "1".to_string(),
                "--prereq".to_string(),
                "2".to_string(),
            ])
        })
        .unwrap();

        let recs = load_plan(&apg_root, "foo").unwrap();
        let gates: Vec<&str> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            gates,
            vec!["foo/plan.phase-02"],
            "the passed --prereq replaces phase-01's outgoing gate set"
        );
        // Incoming gate + the task Contains edge survive the set-semantics
        // rewrite.
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-03" && to == "foo/plan.phase-01"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Contains { from, to, .. }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
        )));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn apply_gate_rejects_unresolved_target_as_unrealized() {
        let (apg_root, repo, _wt) = fixture("apply-unresolved");

        // The planned node's FQN matches an UnresolvedTarget node in the graph
        // (an unresolved reference, NOT real code) — the gate must block.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Missing".to_string(),
                kind: "struct".to_string(),
                name: "Missing".to_string(),
                parent: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "resolved".to_string(),
                disposition: String::new(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(err.to_string().contains("not realized"), "{err}");
        assert!(err.to_string().contains("github.com/x/y.Missing"), "{err}");

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Change-set delta coverage in plan verify: only the merge-base durable-
    // spec delta's `implemented-by` claims (added, re-pointed/changed or
    // removed) must be touched by at least one plan task (SPEC §5); an
    // unchanged pre-existing claim is exempt. These fixture tests author NO
    // pre-existing spec, so the whole branch spec IS the delta — the
    // traceability for the law's clause 5 ("no pre-existing spec degenerates
    // correctly: the whole spec is the delta",
    // requirements.requirement.plan-coverage-scoped-to-change-set-delta).
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_holds_when_every_implemented_by_fqn_is_touched() {
        // One solution node whose implemented-by FQNs are a real scanned
        // Module (covered by a modifies task) and an absent FQN (covered by a
        // creates task — the planned-node case: a creates over a still-absent
        // FQN counts exactly like a modifies over real code). The fixture has
        // NO pre-existing spec, so the whole branch spec is the delta (law
        // clause 5): the node is an ADDED claim, in scope; an unchanged
        // pre-existing claim would instead be exempt.
        let (apg_root, repo, wt) = fixture("coverage-ok");
        // A whole-model-valid base (SPEC §4) so the branch passes `apg spec
        // lint`; the fixture's own node plugs into its Component/Service/Role
        // spine.
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "payments",
            &[
                ("implemented-by", "github.com/x/y"),
                ("implemented-by", "github.com/x/y.Gateway"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution node");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // task-1 modifies the real scanned Module; task-2 creates the still-absent
        // Gateway. Each task is its title+status record plus its operation edge.
        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "T2".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::ModuleCreate {
            from: "foo/plan.phase-01.task-2".to_string(),
            to: "github.com/x/y.Gateway".to_string(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // Every implemented-by FQN is touched -> the bridge is complete.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_refuses_when_an_implemented_by_fqn_is_untouched() {
        // Two branch-added solution nodes; the plan touches only the real
        // scanned Module — the container's absent Gateway FQN is uncovered, so
        // verify refuses, naming the FQN, its solution node, and the matching
        // creates suggestion.
        let (apg_root, repo, wt) = fixture("coverage-gap");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "api",
            &[
                ("implemented-by", "github.com/x/y.Gateway"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "checkout",
            &[
                ("implemented-by", "github.com/x/y"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution nodes");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.component.api"), "{msg}");
        assert!(msg.contains("github.com/x/y.Gateway"), "{msg}");
        assert!(
            msg.contains("--verb creates --fqn github.com/x/y.Gateway"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_renames_moves_destination_counts() {
        // A branch-added node whose renames task destination equals the
        // implemented-by FQN touches it (the new_fqn half of the pair) — the
        // bridge holds under branch-delta scoping.
        let (apg_root, repo, wt) = fixture("coverage-rename");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "checkout",
            &[
                ("implemented-by", "github.com/x/y.Store2"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution node");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        // A renames edge to the live Module source plus the `target` destination
        // equal to the claim — the destination half of the pair covers it.
        records.extend(task_recs(
            "module",
            "renames",
            "github.com/x/y",
            "github.com/x/y.Store2",
        ));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);

        // The destination half only counts when the task actually carries an
        // operation edge: a target-less task (record alone, no `<kind>_<verb>`
        // and no `target` destination) touches nothing, so the same
        // branch-added claim stays uncovered and verify refuses, naming the
        // solution node, the claim and the creates suggestion. A fresh fixture
        // gives this scenario its own independent merge-base delta.
        let (apg_root, repo, wt) = fixture("coverage-rename-targetless");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "checkout",
            &[
                ("implemented-by", "github.com/x/y.Store2"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution node");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-1".to_string(),
            title: "T1".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.component.checkout"), "{msg}");
        assert!(msg.contains("github.com/x/y.Store2"), "{msg}");
        assert!(
            msg.contains("--verb creates --fqn github.com/x/y.Store2"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_trivially_holds_with_no_solution_nodes() {
        // No solution-layer node files at all — the branch delta is empty, so
        // coverage is a no-op and verify passes on the other gates alone. (The
        // fixture has no pre-existing spec, so the whole branch spec — here
        // empty — is the delta.)
        let (apg_root, repo, _wt) = fixture("coverage-empty");
        let _path = write_plan(&apg_root);
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_exempts_solution_node_without_implemented_by_edge() {
        // A branch-delta solution node with NO implemented-by edge stays
        // exempt — the rule is over the node's implemented-by FQNs, and with
        // none there is nothing to touch. The gap is surfaced as a `no_claims`
        // warning (no code claims the node), never a blocker: verify PASSES.
        // (The report content is pinned by the task-4/task-10/task-11 unit
        // tests.)
        let (apg_root, repo, wt) = fixture("coverage-no-claim");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "payments",
            &[
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution node");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let records = bare_plan();
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_supplies_merge_base_delta_on_a_cardinality_valid_model() {
        // `plan_verify_at` computes the MERGE-BASE delta against the repo's
        // default branch and hands it to coverage_check, and it also runs the
        // whole-model durable-spec lint first — so the model under test is a
        // cardinality-valid spine, not the old spine-free collection. An
        // UNCHANGED pre-existing claim (committed on `main` BEFORE the branch)
        // is exempt and forces no gap, while the branch's added claim must be
        // touched by a plan task.
        let repo = Repo::new("verify-merge-base-delta");
        // A whole-model-valid base plus one pre-existing claim on `main` before
        // the branch is cut: the claim is UNCHANGED on the branch, so it sits
        // outside the merge-base delta and must force no gap.
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded requirements stay UNCHANGED in
        // the merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "legacy",
                &[
                    ("implemented-by", "github.com/x/y.Store"),
                    ("realises", "domain.service.place-order"),
                    ("is-role", "solution.role.application-service"),
                ],
            ),
        )
        .unwrap();
        repo.commit_all("author the pre-existing valid model with an unchanged claim");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // One branch-added component with a claim that must be touched; it plugs
        // into the valid model's Service/Role spine.
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "fresh",
            &[
                ("implemented-by", "github.com/x/y"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author the branch component");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // Green: the branch-added claim is touched; the pre-existing unchanged
        // claim is exempt from the merge-base delta.
        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        // Claim refusal: drop the touching task -> the branch-added claim is a
        // gap, named with its solution node; the unchanged pre-existing claim is
        // still not named (it is outside the merge-base delta).
        let records = bare_plan();
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.component.fresh"), "{msg}");
        assert!(msg.contains("github.com/x/y"), "{msg}");
        // The unchanged pre-existing claim is not named.
        assert!(!msg.contains("legacy"), "{msg}");
        assert!(!msg.contains("github.com/x/y.Store"), "{msg}");

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // The stamp gate of plan verify: the aggregate required stamp-name set
    // (each tier's lint/review pair, the global review when the branch's global
    // delta is touched, and the plan boundary while a phase is open) must hold
    // a present, current stamp. A branch carrying the cardinality-valid spine
    // still refuses naming every missing name, passes once the aggregate stamps
    // are issued, and refuses naming a name stale once the spec moves under it
    // — the read-only gate that replaced the retired live spec-lint stage.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn verify_passes_a_clean_branch_under_the_spec_lint_gate() {
        // The positive control for `plan_verify_at`'s stamp gate:
        // `testutil::valid_model()` is the cardinality-valid spine the layers
        // unit tier pins, so a branch carrying it — plus the aggregate stamps
        // `issue_plan_stamps` issues — passes. A spec edit after stamping moves
        // the `lint:<tier>` content sha, so the same call refuses naming it
        // stale until it is re-issued.
        let (apg_root, repo, wt) = fixture("verify-spec-lint");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author the lint-clean model");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let records = bare_plan();
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // No `lint:<tier>` stamp exists yet: verify refuses, naming the tier
        // among the missing required names with the issue hint.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("required stamp evidence is incomplete"),
            "{msg}"
        );
        assert!(msg.contains("missing:"), "{msg}");
        assert!(msg.contains("lint:requirements"), "{msg}");

        // The aggregate stamps clear the gate — the positive subject.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        // Move the spec under its `lint:requirements` stamp: the recorded sha no
        // longer recomputes, so verify names it stale with the re-issue hint.
        for mut node in testutil::valid_model() {
            if node.layer == "requirements" && node.node_type == "requirement" {
                node.body.push_str(" (edited after stamping)");
            }
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("stale (the content changed since the stamp was issued):"),
            "{msg}"
        );
        assert!(msg.contains("lint:requirements"), "{msg}");
        assert!(msg.contains("a stale stamp must be re-issued"), "{msg}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn verify_refuses_a_missing_required_stamp_naming_it() {
        // No stamp has ever been issued: the one refusal names every missing
        // required name, the plan boundary's own included, beside the hint.
        let (apg_root, repo, _wt) = fixture("stamp-missing");
        let _path = write_plan(&apg_root);

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("required stamp evidence is incomplete"),
            "{msg}"
        );
        assert!(msg.contains("missing:"), "{msg}");
        assert!(msg.contains("lint:requirements"), "{msg}");
        assert!(msg.contains("review:plan-phase-1"), "{msg}");
        assert!(
            msg.contains("issue each required stamp with `apg plan stamp foo <name>`"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn verify_refuses_a_stale_required_stamp_with_the_reissue_hint() {
        // Correct stamps pass; a spec edit after they are issued leaves the
        // recorded shas behind the working tree, so the refusal names the moved
        // required name stale — never missing — and carries the re-issue hint.
        let (apg_root, repo, wt) = fixture("stamp-stale");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author the model");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let records = bare_plan();
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        // Rewrite a domain node's body under its stamp: the domain tier's sha
        // moves while every required name stays issued.
        for mut node in testutil::valid_model() {
            if node.layer == "domain" && node.node_type == "entity" {
                node.body.push_str(" (edited after stamping)");
            }
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("stale (the content changed since the stamp was issued):"),
            "{msg}"
        );
        assert!(msg.contains("review:domain"), "{msg}");
        assert!(msg.contains("a stale stamp must be re-issued"), "{msg}");
        assert!(!msg.contains("missing:"), "{msg}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn verify_drops_a_completed_phases_plan_stamp_from_the_required_set() {
        // Two phases; complete phase 1. The required set the gate derives drops
        // its `review:plan-phase-1` while the still-pending phase 2 keeps its own
        // per-phase name beside the plan boundary's names.
        let (apg_root, repo, _wt) = fixture("stamp-complete-drop");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D1".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T1".to_string(),
                status: "started".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // The `write_plan_jsonl` seed already issued phase 1's
        // `review:implementation-phase-1` stamp (through
        // `testutil::issue_implementation_phase_stamps`), so completing the task
        // derives completion; a completed phase keeps the stamp evidence it
        // completed with.
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        // Completion is derived: the phase's current verdict holds from its
        // non-empty task set, every task done or cancelled, its valid stamp and
        // zero open Feedback.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&apg_root).unwrap();
        assert!(
            phase_completion(&recs, &BTreeSet::new(), &stamps, 1).is_ok(),
            "the done task's phase is derived complete"
        );

        // The done assertion stored phase 1's terminal latch, so its definition
        // is frozen: an update is refused naming the terminal phase.
        let err = plan_update_phase_at("foo", &mut recs, 1, Some("P1b"), None, None).unwrap_err();
        assert!(err.to_string().contains("complete (terminal)"), "{err}");

        // The helper derives the set through the gate's own
        // `required_stamp_names`: exactly the reduced set is issued.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let store = apg::artifacts::stamp::store::StampStore::open(&apg_root)
            .unwrap()
            .expect("the helper must create the stamp log");
        let names: Vec<String> = store
            .events::<apg::artifacts::stamp::event::StampEvent>()
            .unwrap()
            .into_iter()
            .filter_map(|(_, event)| match event {
                apg::artifacts::stamp::event::StampEvent::StampIssued { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert!(
            !names.iter().any(|name| name == "review:plan-phase-1"),
            "a completed phase contributes no per-phase name: {names:?}"
        );
        assert!(
            names.iter().any(|name| name == "review:plan-phase-2"),
            "the remaining phase keeps its live name: {names:?}"
        );
        assert!(
            names.iter().any(|name| name == "review:plan-skeleton"),
            "the plan boundary stays required while a phase is open: {names:?}"
        );

        // The reduced set is sufficient: verify is green.
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    /// The stamp gate's required-name set keys each phase's openness on the
    /// completion predicate — a non-empty task set, every task `done` or
    /// cancelled, a valid `review:implementation-phase-<n>` stamp and zero open
    /// Feedback (every phase here stays `pending`): a cancelled-out
    /// phase is derived complete, so it latches and contributes no per-phase
    /// name, a zero-task phase always keeps its own (a phase with no task set is
    /// never complete), and the stored latch short-circuits the derived verdict
    /// — an open `Feedback` written straight to the store after the latch cannot
    /// bring that name back, and resolving it keeps the phase latched. The plan
    /// boundary's names follow the same predicate; the all-latched boundary arm
    /// belongs to the phase-2 stamp gate.
    ///
    /// The final clause reads the branch DB's projected `PlanPhase.completion`
    /// cell across `apg review resolve`: the re-projection lands in that one
    /// write's own invocation, with no rescan, and phase 1 reads its latched
    /// `true` before the resolve as well as after it.
    ///
    /// It also pins the gate's green report line — `Phase completion
    /// (derived): …` — over the same two phases: the cancelled-out phase
    /// complete, the zero-task phase incomplete.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn verify_required_names_follow_the_derived_phase_completion() {
        let (apg_root, repo, wt) = fixture("stamp-derived-set");
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");

        // Phase 1 is cancelled out — its one task is terminal under the
        // `review:implementation-phase-1` stamp `write_through_green` issues —
        // while phase 2 has no tasks.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D1".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T1".to_string(),
                status: "cancelled".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
        ];
        write_through_green(&apg_root, "foo", &records).unwrap();

        // The gate's own required set over the records `apg plan verify` hands
        // it: `required_stamp_names` is exactly that derivation, fed the plan
        // store's folded read (`progress.jsonl` included).
        let required = |apg_root: &Path| -> BTreeSet<String> {
            let records = load_plan(apg_root, "foo").unwrap();
            apg::artifacts::stamp::gate::required_stamp_names(&records, false)
                .into_keys()
                .collect()
        };

        let names = required(&apg_root);
        assert!(
            !names.contains("review:plan-phase-1"),
            "a cancelled-out phase the predicate reports complete drops its per-phase name: {names:?}"
        );
        assert!(
            names.contains("review:plan-phase-2"),
            "a zero-task phase is never complete, so it keeps its per-phase name: {names:?}"
        );
        assert!(
            names.contains("review:plan-skeleton") && names.contains("review:plan-holistic"),
            "the plan boundary stays required while a phase is open: {names:?}"
        );

        // On green the gate's own report line names each phase's derived
        // verdict: the cancelled-out phase complete, the zero-task phase not.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let out = testutil::spawn_apg(&["plan", "verify", "foo"], &wt);
        assert!(
            out.status.success(),
            "verify over the derived-complete plan: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(
                "Phase completion (derived): phase 1 complete; phase 2 incomplete (phase 2 has no tasks — a phase whose task set is empty is never complete)."
            ),
            "the report line must name the complete phase and the zero-task incomplete phase:\n{stdout}"
        );

        // An unresolved Feedback written straight to the store after phase 1
        // latched cannot reopen it: the stored latch short-circuits the derived
        // verdict, so the name stays dropped although the item is open.
        let mut records = load_plan(&apg_root, "foo").unwrap();
        records.push(Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "rework the cancelled task".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        records.push(Record::Reviews {
            from: "foo/feedback-1".to_string(),
            to: "foo/plan.phase-01".to_string(),
        });
        write_through_green(&apg_root, "foo", &records).unwrap();

        let names = required(&apg_root);
        assert!(
            !names.contains("review:plan-phase-1"),
            "a latched phase keeps its per-phase name dropped even under an open Feedback: {names:?}"
        );

        // The verdict the branch DB already carries: phase 1 reads its stored
        // latch `true` (an open item cannot reopen a latched phase), phase 2
        // stays incomplete.
        assert_eq!(
            db_completion_cells(&db_path),
            vec![
                ("1".to_string(), "true".to_string()),
                ("2".to_string(), "false".to_string())
            ],
            "the projection must carry phase 1's stored latch before the resolve"
        );

        // `apg review resolve` of the last blocking item — the same invocation,
        // no scan — keeps phase 1 complete...
        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-1", "foo", "resolved", None)
            .unwrap();
        assert_eq!(
            db_completion_cells(&db_path),
            vec![
                ("1".to_string(), "true".to_string()),
                ("2".to_string(), "false".to_string())
            ],
            "resolving the phase's last blocking item keeps its stored latch projected complete in the same invocation"
        );

        // ... and the required-name set follows the predicate: phase 1 stays
        // dropped while the zero-task phase keeps the boundary names alive.
        let names = required(&apg_root);
        assert!(
            !names.contains("review:plan-phase-1"),
            "the latched phase keeps its per-phase name dropped: {names:?}"
        );
        assert!(
            names.contains("review:plan-phase-2"),
            "the zero-task phase keeps its per-phase name: {names:?}"
        );
        assert!(
            names.contains("review:plan-skeleton"),
            "a phase is still open, so the boundary stays required: {names:?}"
        );

        // A third phase the predicate would latch — a non-empty task set, every
        // task done or cancelled and a valid phase stamp — written beside an
        // open Feedback that names it: its zero-open-Feedback condition fails,
        // its live verdict is derived-incomplete, so the store keeps no latch
        // on it, it keeps its per-phase name, and the plan boundary's names
        // stay required beside the zero-task phase's.
        let mut records = load_plan(&apg_root, "foo").unwrap();
        records.push(Record::PlanPhase {
            fqn: "foo/plan.phase-03".to_string(),
            number: 3,
            title: "P3".to_string(),
            deliverable: "D3".to_string(),
            status: "pending".to_string(),
            completion: None,
        });
        records.push(Record::Task {
            fqn: "foo/plan.phase-03.task-1".to_string(),
            title: "T3".to_string(),
            status: "done".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-03".to_string(),
            to: "foo/plan.phase-03.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Feedback {
            fqn: "foo/feedback-2".to_string(),
            body: "rework the third phase".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        records.push(Record::Reviews {
            from: "foo/feedback-2".to_string(),
            to: "foo/plan.phase-03".to_string(),
        });
        write_through_green(&apg_root, "foo", &records).unwrap();

        assert!(
            load_plan(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r,
                    Record::PlanPhase {
                        number: 3,
                        completion: None,
                        ..
                    }
                )),
            "the live verdict is derived-incomplete, so the store keeps no latch on phase 3"
        );
        let names = required(&apg_root);
        assert!(
            names.contains("review:plan-phase-3"),
            "the open Feedback leaves the phase unlatched, so its per-phase name stays: {names:?}"
        );
        assert!(
            names.contains("review:plan-phase-2"),
            "the zero-task phase stays unlatched: {names:?}"
        );
        assert!(
            names.contains("review:plan-skeleton") && names.contains("review:plan-holistic"),
            "the plan boundary stays required while one phase lacks the latch: {names:?}"
        );

        // Resolving that phase's item through the reviewer path re-derives the
        // latch in the same invocation, with no scan: the phase latches, drops
        // its per-phase name, and the plan boundary stays required because the
        // zero-task phase is still unlatched.
        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-2", "foo", "resolved", None)
            .unwrap();
        assert!(
            load_plan(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r,
                    Record::PlanPhase {
                        number: 3,
                        completion: Some(true),
                        ..
                    }
                )),
            "resolving the phase's last blocking item latches it in the same invocation"
        );
        let names = required(&apg_root);
        assert!(
            !names.contains("review:plan-phase-3"),
            "the newly latched phase drops its per-phase name: {names:?}"
        );
        assert!(
            names.contains("review:plan-phase-2"),
            "the zero-task phase is still unlatched, so its per-phase name stays: {names:?}"
        );
        assert!(
            names.contains("review:plan-skeleton") && names.contains("review:plan-holistic"),
            "the zero-task phase keeps the plan boundary required: {names:?}"
        );

        // With the zero-task phase gone every remaining phase is complete, so
        // the plan boundary's own names drop out too.
        let records: Vec<Record> = load_plan(&apg_root, "foo")
            .unwrap()
            .into_iter()
            .filter(|r| !matches!(r, Record::PlanPhase { number: 2, .. }))
            .collect();
        assert!(
            records
                .iter()
                .any(|r| matches!(r, Record::PlanPhase { number: 1, .. })),
            "phase 1 is the surviving latched phase"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::PlanPhase {
                    number: 3,
                    completion: Some(true),
                    ..
                }
            )),
            "phase 3 is the other surviving phase, and it carries its latch"
        );
        write_through_green(&apg_root, "foo", &records).unwrap();

        let names = required(&apg_root);
        assert!(!names.contains("review:plan-phase-1"), "{names:?}");
        assert!(
            !names.contains("review:plan-skeleton") && !names.contains("review:plan-holistic"),
            "once every phase is complete the plan boundary names drop out: {names:?}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn verify_appends_no_stamp_event_and_leaves_open_feedback_untouched() {
        let (apg_root, repo, _wt) = fixture("stamp-read-only");
        let _path = write_plan(&apg_root);

        let event_count = |apg_root: &Path| -> usize {
            apg::artifacts::stamp::store::StampStore::open(apg_root)
                .unwrap()
                .map(|store| {
                    store
                        .events::<apg::artifacts::stamp::event::StampEvent>()
                        .unwrap()
                        .len()
                })
                .unwrap_or(0)
        };

        // A refusing verify (no stamp issued yet) appends no stamp event.
        let before_refusal = event_count(&apg_root);
        assert!(plan_verify_at(&apg_root, "foo").is_err());
        assert_eq!(event_count(&apg_root), before_refusal);

        // The aggregate stamps are the fixture's one write; a passing verify
        // appends no event either.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let before_pass = event_count(&apg_root);
        assert!(plan_verify_at(&apg_root, "foo").is_ok());
        assert_eq!(event_count(&apg_root), before_pass);

        // An open Feedback refuses verify, and the refusal leaves the item open
        // and the plan store byte-identical.
        let mut records = load_plan(&apg_root, "foo").unwrap();
        records.push(Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "open".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        records.push(Record::Reviews {
            from: "foo/feedback-1".to_string(),
            to: "foo/plan.phase-01".to_string(),
        });
        write_through(&apg_root, "foo", &records).unwrap();
        let snapshot = store_snapshot(&apg_root);
        let before_open_refusal = event_count(&apg_root);
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unresolved review feedback"), "{msg}");
        assert!(msg.contains("foo/feedback-1"), "{msg}");
        assert_eq!(event_count(&apg_root), before_open_refusal);
        assert_eq!(
            store_snapshot(&apg_root),
            snapshot,
            "verify must not rewrite the plan store"
        );
        let after = load_plan(&apg_root, "foo").unwrap();
        assert!(
            after.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, status, .. } if fqn == "foo/feedback-1" && status == "open"
            )),
            "verify must leave the open Feedback state unchanged"
        );

        testutil::remove(&repo);
    }

    /// An item the event log opened blocks while its folded status is `open`
    /// or `actioned`: `apg review add` files it open and appends its
    /// `feedback-opened` event, a coordinator's action appends the
    /// `feedback-actioned` one, and the fold — never the transient mirror — is
    /// what the gate decides on. Both statuses are named by FQN in the one
    /// refusal, with every stamp issued so the feedback arm is the only blocker.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_blocks_an_open_and_actioned_event_item_naming_it() {
        let (apg_root, repo, _wt) = fixture("feedback-event-open");
        let target = "foo/plan.phase-01";
        let item = "foo/feedback-1";
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        let p = apg::artifacts::parse_args(&[
            target.to_string(),
            "--body".to_string(),
            "needs rework".to_string(),
        ]);
        apg::review_cmd::apply_review_add(&apg_root, &p).unwrap();

        let blocks = |label: &str| {
            let err = plan_verify_at(&apg_root, "foo").unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("unresolved review feedback: {item} —")),
                "the {label} item must be the blocker verify names by FQN: {msg}"
            );
            assert!(
                !msg.contains("required stamp evidence is incomplete"),
                "every stamp is issued, so the feedback arm is the only blocker: {msg}"
            );
        };

        blocks("open");
        apg::review_cmd::set_feedback_at(&apg_root, item, "foo", "actioned", None).unwrap();
        blocks("actioned");

        testutil::remove(&repo);
    }

    /// A resolved Feedback item is terminal at the sha that resolved it: the
    /// gate judges derived status only, so an item resolved against the
    /// reviewed phase's content sha keeps passing verify after the phase
    /// definition moves under the recorded resolve sha — no re-resolve is
    /// requested. The opened and resolved shas stay on the event log as audit
    /// evidence, and a passing verify is read-only: it appends no stamp event
    /// and leaves the log byte-unchanged.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/transient mirrors/stamp log/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_blocks_a_resolve_behind_the_moved_target_and_passes_once_re_resolved() {
        let (apg_root, repo, _wt) = fixture("feedback-event-sha");
        let target = "foo/plan.phase-01";
        let item = "foo/feedback-1";
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // The reviewed target's content sha over the fixture worktree — the
        // same fold `apg review add` and `set_feedback_at` resolve.
        let target_sha = || -> String {
            use apg::artifacts::stamp::identity::WorktreeContent;
            use apg::artifacts::stamp::relevant_set::feedback_target_sha;
            use apg::git::{RepoStatusSource, StatusSource};
            let git = git2::Repository::discover(&apg_root).unwrap();
            let status = RepoStatusSource::scan(&git).capture().unwrap();
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            feedback_target_sha(target, &apg_root, "foo", &content, &BTreeMap::new()).unwrap()
        };

        // File the item open, then resolve it against the target's current
        // content — the opened and resolve events record that content sha.
        let p = apg::artifacts::parse_args(&[
            target.to_string(),
            "--body".to_string(),
            "rework the phase".to_string(),
        ]);
        apg::review_cmd::apply_review_add(&apg_root, &p).unwrap();
        apg::review_cmd::set_feedback_at(&apg_root, item, "foo", "resolved", None).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a resolve at the target's current content sha must pass"
        );
        let resolve_time_sha = target_sha();

        // Move the reviewed definition through the store's own update helper —
        // never `save_store` over a fresh record set, which would rewrite the
        // plans-tier companion where the item and its Reviews edge live.
        let mut records = load_plan(&apg_root, "foo").unwrap();
        plan_update_phase_at(
            "foo",
            &mut records,
            1,
            Some("P1 (renamed after the resolve)"),
            None,
            None,
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        // The edit staled the plan stamps; restore them, and re-issue the
        // phase's `review:implementation-phase-1` stamp, so every other gate
        // is green and the feedback arm is the only subject.
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // Every read is the log on disk, never a value captured off a write.
        let log = || -> Vec<(u64, apg::artifacts::stamp::event::StampEvent)> {
            let store = apg::artifacts::stamp::store::StampStore::open(&apg_root)
                .unwrap()
                .expect("the stamp log exists");
            store.events().unwrap()
        };
        let feedback_shas = |events: &[(u64, apg::artifacts::stamp::event::StampEvent)],
                             opened: bool|
         -> Vec<String> {
            events
                .iter()
                .filter_map(|(_, event)| match event {
                    apg::artifacts::stamp::event::StampEvent::FeedbackOpened { sha, feedback }
                        if opened && feedback == item =>
                    {
                        Some(sha.clone())
                    }
                    apg::artifacts::stamp::event::StampEvent::FeedbackResolved {
                        sha,
                        feedback,
                    } if !opened && feedback == item => Some(sha.clone()),
                    _ => None,
                })
                .collect()
        };
        let opened_shas = feedback_shas(&log(), true);
        let resolve_shas = feedback_shas(&log(), false);
        assert_eq!(opened_shas.len(), 1, "one opened event so far");
        assert_eq!(resolve_shas.len(), 1, "one resolve event so far");
        assert_eq!(
            opened_shas[0], resolve_shas[0],
            "the resolve was recorded against the target's current content sha"
        );
        assert_eq!(
            resolve_shas[0], resolve_time_sha,
            "the recorded resolve sha is the reviewed phase's definition sha at resolve time"
        );

        // The phase definition moved under the recorded resolve sha: the
        // recorded sha is no longer the target's current sha, yet the resolved
        // item is terminal — verify passes and appends nothing to the log.
        assert_ne!(
            target_sha(),
            resolve_shas[0],
            "the phase definition edit must move the target's content sha"
        );
        let stamp_log = apg::artifacts::stamp::store::store_path(&apg_root);
        let before_events = log().len();
        let before_bytes = std::fs::read(&stamp_log).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a resolved item is terminal at the sha that resolved it, even after the reviewed phase definition moved"
        );
        assert_eq!(
            log().len(),
            before_events,
            "a passing verify appends no stamp event"
        );
        assert_eq!(
            std::fs::read(&stamp_log).unwrap(),
            before_bytes,
            "a passing verify leaves the stamp log byte-unchanged"
        );
        assert_eq!(
            feedback_shas(&log(), true),
            opened_shas,
            "the opened sha stays on the event log as audit evidence"
        );
        assert_eq!(
            feedback_shas(&log(), false),
            resolve_shas,
            "the resolved sha stays on the event log as audit evidence"
        );

        testutil::remove(&repo);
    }

    /// A resolved task-targeted Feedback item is terminal: the gate judges
    /// derived status only, and a task target's content sha folds its task
    /// definition alone — never a code file the task's operation edges name.
    /// The item is resolved against the task target's current content sha;
    /// a later commit then touches `src/store.go`, the File the task's
    /// `file modify` operation edge names. The task target's sha stays put,
    /// and verify passes without re-resolving.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/transient mirrors/stamp log/db.lbug/git); run via cargo test-e2e"]
    fn resolved_plan_task_feedback_stays_terminal_after_a_touched_file_commit() {
        let (apg_root, repo, wt) = fixture("feedback-task-touched-file");
        let target = "foo/plan.phase-01.task-1";
        let item = "foo/feedback-1";

        // The plan: phase-01 owns task-1, whose `file modify` operation edge
        // names the fixture's scanned File `src/store.go`.
        let mut records = bare_plan();
        records.extend(task_recs("file", "modifies", "src/store.go", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: target.to_string(),
            properties: layers::NodeProperties::default(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        assert!(
            load_plan(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r,
                    Record::FileModify { from, to } if from == target && to == "src/store.go"
                )),
            "the task's operation edge must name src/store.go"
        );
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // The reviewed task target's content sha over the fixture worktree —
        // the same fold `apg review add` and `set_feedback_at` resolve.
        let target_sha = || -> String {
            use apg::artifacts::stamp::identity::WorktreeContent;
            use apg::artifacts::stamp::relevant_set::feedback_target_sha;
            use apg::git::{RepoStatusSource, StatusSource};
            let git = git2::Repository::discover(&apg_root).unwrap();
            let status = RepoStatusSource::scan(&git).capture().unwrap();
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            feedback_target_sha(target, &apg_root, "foo", &content, &BTreeMap::new()).unwrap()
        };

        // File the item open on the task, then resolve it against the task
        // target's current content.
        let p = apg::artifacts::parse_args(&[
            target.to_string(),
            "--body".to_string(),
            "rework the task".to_string(),
        ]);
        apg::review_cmd::apply_review_add(&apg_root, &p).unwrap();
        apg::review_cmd::set_feedback_at(&apg_root, item, "foo", "resolved", None).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a resolve at the task target's current content sha must pass"
        );
        let resolve_time_sha = target_sha();

        // A later commit touches the code file the task's operation edge names.
        // Re-anchor the branch scan to the new HEAD so the graph stays fresh,
        // and re-issue the stamps the code change staled, so the feedback arm
        // is the only subject.
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(
            wt.join("src/store.go"),
            "package store\n\nfunc touched() {}\n",
        )
        .unwrap();
        let sha = wt_commit_paths(&wt, &["src/store.go"], "touch the file the task targets");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // The touched file leaves the task target's plan-definition sha
        // unchanged, and the resolved item stays terminal: verify passes.
        assert_eq!(
            target_sha(),
            resolve_time_sha,
            "the task target's content sha folds its task definition alone, not the touched code file"
        );
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a resolved task-targeted item is terminal after a commit touches a code file the task's operation edges name"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Merge-base delta coverage: the base is merge-base(branch, default) —
    // never the default tip — and a removed edge/node or a re-pointed edge is
    // scoped by the REAL git diff against that base.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_uses_merge_base_not_the_default_tip() {
        // The delta base is merge-base(branch, default), NOT the default tip:
        // a durable-spec commit that lands on the default branch AFTER the
        // project branch is cut is not pulled into this change-set's scope. The
        // post-cut `main`-only solution node is absent from the branch AND from
        // the merge-base, so its claim forces no task — a default-TIP base
        // would treat it as a REMOVED claim and refuse.
        let repo = Repo::new("verify-merge-base");
        // A whole-model-valid base (SPEC §4) so the branch passes the lint gate.
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded requirements stay UNCHANGED in
        // the merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        // A baseline node on `main` BEFORE the branch is cut (part of the
        // merge-base, unchanged on the branch -> exempt).
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "base",
                &[
                    ("implemented-by", "github.com/x/y.Base"),
                    ("realises", "domain.service.place-order"),
                    ("is-role", "solution.role.application-service"),
                ],
            ),
        )
        .unwrap();
        repo.commit_all("author the baseline solution node");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // A post-cut commit on the DEFAULT branch: `main` now carries a
        // solution node the branch does NOT have.
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "main-only",
                &[
                    ("implemented-by", "github.com/x/y.MainOnly"),
                    ("realises", "domain.service.place-order"),
                    ("is-role", "solution.role.application-service"),
                ],
            ),
        )
        .unwrap();
        repo.commit_all("advance main after the branch cut");

        // The branch carries one node whose claim IS touched, so the delta is
        // non-empty and verify is not passing on a vacuous empty delta.
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "branch",
            &[
                ("implemented-by", "github.com/x/y.Branch"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/component/branch.json"],
            "author the branch solution node",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("struct", "modifies", "github.com/x/y.Branch", ""));
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // The branch claim is covered and the post-cut `main`-only node is NOT
        // in the merge-base delta -> green.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        // Sanity: drop the branch touch -> ONLY the branch claim is a gap; the
        // `main`-only node is never named, proving the base is the merge-base.
        let records = bare_plan();
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("solution.component.branch"), "{msg}");
        assert!(msg.contains("github.com/x/y.Branch"), "{msg}");
        assert!(!msg.contains("main-only"), "{msg}");
        assert!(!msg.contains("github.com/x/y.MainOnly"), "{msg}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_removed_implemented_by_edge_requires_a_task() {
        // The REAL merge-base git diff drives the delta: one test covers all
        // three shapes — (a) a REMOVED implemented-by edge, (b) a REMOVED
        // solution node (its node file deleted on the branch — a distinct diff
        // path from removing one edge), and (c) a RE-POINTED implemented-by
        // edge on a node that existed on `main` (so BOTH the old and the new
        // code FQN are in scope). Each refuses (naming the owning solution node
        // and the lost FQN) when no task touches it, and passes with a task.
        let repo = Repo::new("verify-removed-claim");
        // A whole-model-valid base (SPEC §4) so the branch passes the lint gate.
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded requirements stay UNCHANGED in
        // the merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        // Author the three baseline nodes on `main` BEFORE the branch is cut.
        let base = |node_type: &str, name: &str, code: &str| {
            layers::write_node(
                &repo.apg_root(),
                &nf(
                    "solution",
                    node_type,
                    name,
                    &[
                        ("implemented-by", code),
                        ("realises", "domain.service.place-order"),
                        ("is-role", "solution.role.application-service"),
                    ],
                ),
            )
            .unwrap();
        };
        base("component", "edge-removed", "github.com/x/y.EdgeCode");
        base("component", "node-removed", "github.com/x/y.NodeCode");
        base("component", "repointed", "github.com/x/y.OldCode");
        repo.commit_all("author the baseline solution nodes");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // (a) remove the edge (keep the node); (b) delete the node file;
        // (c) re-point the edge to a new code FQN.
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "edge-removed",
            &[
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        std::fs::remove_file(apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Solution,
            "component",
            "node-removed",
        ))
        .unwrap();
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "repointed",
            &[
                ("implemented-by", "github.com/x/y.NewCode"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(
            &wt,
            &[
                "apg/layers/solution/component/edge-removed.json",
                "apg/layers/solution/component/node-removed.json",
                "apg/layers/solution/component/repointed.json",
            ],
            "remove an edge, remove a node, re-point an edge",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // No task -> every removed/added claim is a gap; assert each lost FQN
        // and its owning solution node is named.
        let records = bare_plan();
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        for (solution, code) in [
            ("solution.component.edge-removed", "github.com/x/y.EdgeCode"),
            ("solution.component.node-removed", "github.com/x/y.NodeCode"),
            ("solution.component.repointed", "github.com/x/y.OldCode"),
            ("solution.component.repointed", "github.com/x/y.NewCode"),
        ] {
            assert!(msg.contains(solution), "{solution} not named in: {msg}");
            assert!(msg.contains(code), "{code} not named in: {msg}");
        }

        // A `renames` task covering BOTH re-pointed ends (source `OldCode`,
        // destination `NewCode`) plus `deletes` tasks over the two removed
        // claims -> green.
        let mut records = bare_plan();
        for (task, verb, target, new_fqn) in [
            ("task-1", "deletes", "github.com/x/y.EdgeCode", ""),
            ("task-2", "deletes", "github.com/x/y.NodeCode", ""),
            (
                "task-3",
                "renames",
                "github.com/x/y.OldCode",
                "github.com/x/y.NewCode",
            ),
        ] {
            let fqn = format!("foo/plan.phase-01.{task}");
            records.push(Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: fqn.clone(),
                properties: layers::NodeProperties::default(),
            });
            records.push(Record::Task {
                fqn: fqn.clone(),
                title: "T".to_string(),
                status: "pending".to_string(),
            });
            // The coverage source is the per-kind operation edge, not a task
            // field (SCHEMA.md task edges).
            match verb {
                "deletes" => records.push(Record::StructDelete {
                    from: fqn.clone(),
                    to: target.to_string(),
                }),
                "renames" => records.push(Record::StructRename {
                    from: fqn.clone(),
                    to: target.to_string(),
                }),
                _ => {}
            }
            if matches!(verb, "renames" | "moves") {
                records.push(Record::Target {
                    from: fqn,
                    to: new_fqn.to_string(),
                });
            }
        }
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-5 (coverage tests): the task-text audit gaps — the green path
    // across MULTIPLE solution nodes, both halves of a renames/moves pair as
    // touches, and a refusal that names ONLY the uncovered node.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_holds_across_multiple_solution_nodes() {
        // The green end-to-end path through plan_verify_at across MULTIPLE
        // branch-delta solution nodes (two components; one real FQN, one
        // still-absent FQN), not just several FQNs on a single node: verify
        // returns its green verdict. (The derived report content — no gaps,
        // no no-claims warnings — is pinned by the unit coverage tests.)
        let (apg_root, repo, wt) = fixture("coverage-multi-ok");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "api",
            &[
                ("implemented-by", "github.com/x/y.Gateway"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "checkout",
            &[
                ("implemented-by", "github.com/x/y"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution nodes");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        // task-1 modifies the real scanned Module; task-2 creates the still-absent
        // Gateway. Each task is its title+status record plus its operation edge.
        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "T2".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::ModuleCreate {
            from: "foo/plan.phase-01.task-2".to_string(),
            to: "github.com/x/y.Gateway".to_string(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // Every branch-delta solution node's every implemented-by FQN is
        // touched -> green.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn coverage_refusal_names_only_the_uncovered_solution() {
        // Mixed coverage across two branch-added nodes: the component's real
        // FQN is covered by a modifies task, the other component's absent FQN
        // is not. The refusal names the uncovered node/FQN only — the covered
        // node and its claim appear nowhere in the message (no false positives
        // for a partially-covered bridge).
        let (apg_root, repo, wt) = fixture("coverage-mixed-names");
        for node in testutil::valid_model() {
            layers::write_node(&apg_root, &node).unwrap();
        }
        reproject_layers(&apg_root);
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "api",
            &[
                ("implemented-by", "github.com/x/y.Gateway"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "checkout",
            &[
                ("implemented-by", "github.com/x/y"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(&wt, &["apg/layers"], "author solution nodes");
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.extend(task_recs("module", "modifies", "github.com/x/y", ""));
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("solution.component.api"), "{msg}");
        assert!(msg.contains("github.com/x/y.Gateway"), "{msg}");
        // The covered component and its claim are NOT named.
        assert!(!msg.contains("solution.component.checkout"), "{msg}");
        assert!(
            !msg.contains("--verb modifies --fqn github.com/x/y"),
            "{msg}"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-6 (claimed-code reconciliation): a `deletes` that removes code a
    // SURVIVING `implemented-by` claim still names must reconcile or repoint
    // that claim in the same change-set (requirement
    // claimed-code-is-reconciled-before-removal). The pre-existing (unchanged)
    // claim keeps the added/removed-claim arm inert, so the deletion-drift arm
    // is unambiguously the subject.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn delete_of_claimed_code_refuses_without_reconciliation() {
        // A solution node committed on `main` carries an implemented-by claim the
        // branch never touches — an UNCHANGED, surviving claim, exempt from the
        // added/removed-claim arm. A plan task `deletes` that claimed code and
        // the change-set leaves the claim in place: `plan verify` refuses with
        // the deletion-drift message, naming the solution node and the deleted
        // FQN.
        let repo = Repo::new("verify-delete-unreconciled");
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded requirements stay UNCHANGED in
        // the merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "deleted-owner",
                &[
                    ("implemented-by", "github.com/x/y"),
                    ("realises", "domain.service.place-order"),
                    ("is-role", "solution.role.application-service"),
                ],
            ),
        )
        .unwrap();
        repo.commit_all("author the pre-existing solution node");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );

        // task-1 deletes the claimed code; no claim reconciliation follows.
        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "deletes", "github.com/x/y", ""));
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("still claims code"), "{msg}");
        assert!(msg.contains("solution.component.deleted-owner"), "{msg}");
        assert!(msg.contains("github.com/x/y"), "{msg}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn delete_of_claimed_code_passes_when_the_claim_is_removed_or_repointed() {
        // Leg (a) — the same change-set REMOVES the surviving claim: the
        // `deletes` target is no longer claimed, so the deletion-drift arm is
        // clean. The removed claim is touched by the `deletes` task, so the
        // added/removed-claim arm is also satisfied.
        let repo = Repo::new("verify-delete-removed");
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded requirements stay UNCHANGED in
        // the merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "deleted-owner",
                &[
                    ("implemented-by", "github.com/x/y"),
                    ("realises", "domain.service.place-order"),
                    ("is-role", "solution.role.application-service"),
                ],
            ),
        )
        .unwrap();
        repo.commit_all("author the pre-existing solution node");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // Rewrite the node with no claim: the claim is removed (the spine edges
        // stay, so the model is still cardinality-valid).
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "deleted-owner",
            &[
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/component/deleted-owner.json"],
            "reconcile the claim",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "deletes", "github.com/x/y", ""));
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());
        testutil::remove(&repo);

        // Leg (b) — REPOINT the claim at replacement code in the same
        // change-set. A task touches the new code (satisfying the added-claim
        // arm) and the `deletes` of the old code no longer matches a surviving
        // claim, so the deletion-drift arm is clean.
        let repo = Repo::new("verify-delete-repointed");
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded requirements stay UNCHANGED in
        // the merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "solution",
                "component",
                "deleted-owner",
                &[
                    ("implemented-by", "github.com/x/y"),
                    ("realises", "domain.service.place-order"),
                    ("is-role", "solution.role.application-service"),
                ],
            ),
        )
        .unwrap();
        repo.commit_all("author the pre-existing solution node");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);

        // Re-point the claim at replacement code (`github.com/x/y.Store` is a
        // real scanned Struct in the fixture graph); the spine edges stay.
        write_node_file(
            &apg_root,
            "solution",
            "component",
            "deleted-owner",
            &[
                ("implemented-by", "github.com/x/y.Store"),
                ("realises", "domain.service.place-order"),
                ("is-role", "solution.role.application-service"),
            ],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/solution/component/deleted-owner.json"],
            "repoint the claim at replacement code",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");

        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "deletes", "github.com/x/y", ""));
        // task-2 modifies the replacement code the re-pointed claim names.
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "T2".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::StructModify {
            from: "foo/plan.phase-01.task-2".to_string(),
            to: "github.com/x/y.Store".to_string(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-4 (claimed-code reconciliation, durable Note `details`): a
    // `deletes` that removes code a SURVIVING durable Note `details` claim
    // still names must reconcile or repoint that `details` edge in the same
    // change-set. The refusal names the Note FQN and the `details` edge — not
    // the solution-node `implemented-by` arm — and verify passes once the
    // claim is repointed at live replacement code.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn delete_of_details_claimed_code_refuses_without_reconciliation_and_passes_when_reconciled() {
        const NOTE: &str = "implementation.note.drift-note";
        let repo = Repo::new("verify-delete-details-unreconciled");
        // Canonical in-edge order, so the base and the branch's re-projected
        // tree are byte-identical and the seeded nodes stay UNCHANGED in the
        // merge-base delta.
        for mut node in testutil::valid_model() {
            node.in_edges
                .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
            layers::write_node(&repo.apg_root(), &node).unwrap();
        }
        // A durable Note on `main` claims `github.com/x/y` through `details`.
        layers::write_node(
            &repo.apg_root(),
            &nf(
                "implementation",
                "note",
                "drift-note",
                &[("details", "github.com/x/y")],
            ),
        )
        .unwrap();
        repo.commit_all("author the pre-existing details claim");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        let apg_root = wt.join(specs::LAYOUT);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );

        // task-1 deletes the details-claimed code; the Note's `details` edge is
        // left in place.
        let mut records = bare_plan();
        records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
            properties: layers::NodeProperties::default(),
        });
        records.extend(task_recs("module", "deletes", "github.com/x/y", ""));
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coverage incomplete"), "{msg}");
        assert!(msg.contains("still claims code"), "{msg}");
        assert!(msg.contains(NOTE), "{msg}");
        assert!(msg.contains("github.com/x/y"), "{msg}");
        assert!(msg.contains("`details` edge"), "{msg}");
        assert!(!msg.contains("implemented-by"), "{msg}");

        // Reconcile: repoint the `details` edge at live replacement code
        // (`github.com/x/y.Store`) in the same change-set. The claim no longer
        // names the deleted FQN, so the deletion-drift arm is clean.
        write_node_file(
            &apg_root,
            "implementation",
            "note",
            "drift-note",
            &[("details", "github.com/x/y.Store")],
        );
        let sha = wt_commit_paths(
            &wt,
            &["apg/layers/implementation/note/drift-note.json"],
            "repoint the details claim at replacement code",
        );
        testutil::write_scan_meta(&apg_root, Some(&sha), true, "2026-09-07T00:00:00Z");
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(plan_verify_at(&apg_root, "foo").is_ok());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn scoped_review_feedback_routes_and_gates_by_scope() {
        // Scoped-review routing (structural vs phase): feedback on the Plan
        // FQN is the structural scope, feedback on a PlanPhase is the phase
        // scope. The derived completion verdict only checks its phase's scope;
        // the apply gate checks every scope — so structural feedback does not
        // block a phase's completion verdict but blocks apply.
        let (apg_root, repo, _wt) = fixture("scoped-review");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            // The phase's task set is its `Contains` edge — the same derivation
            // every helper reads; without it the phase is zero-task and the
            // completion verdict would refuse for that reason instead of the
            // feedback.
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            // Structural scope: an open review on the Plan node itself.
            Record::Feedback {
                fqn: "foo/feedback-structural".to_string(),
                body: "breakdown issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-structural".to_string(),
                to: "foo/plan".to_string(),
            },
            // Phase scope: an open review on the phase.
            Record::Feedback {
                fqn: "foo/feedback-phase".to_string(),
                body: "phase issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-phase".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // Phase completion is blocked by the PHASE-scope feedback but NOT the
        // structural (Plan-scope) feedback — the verdict routes by scope.
        // So: resolve the phase feedback, leave the structural open.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        for r in &mut recs {
            if let Record::Feedback { fqn, status, .. } = r
                && fqn == "foo/feedback-phase"
            {
                *status = "resolved".to_string();
            }
        }
        write_through(&apg_root, "foo", &recs).unwrap();
        // Build the blocking set from the in-memory records (not the reloaded
        // latch) so the open structural item is genuinely passed in and the
        // scope-routing arm of the verdict is exercised.
        let blocking: BTreeSet<String> = recs
            .iter()
            .filter_map(|r| match r {
                Record::Feedback { fqn, status, .. } if status != "resolved" => Some(fqn.clone()),
                _ => None,
            })
            .collect();
        assert!(
            blocking.contains("foo/feedback-structural"),
            "the structural feedback must be in the blocking set: {blocking:?}"
        );
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&apg_root).unwrap();
        assert!(
            phase_completion(&recs, &blocking, &stamps, 1).is_ok(),
            "structural (Plan-scope) feedback must not block phase completion"
        );
        // Completion derives from a non-empty task set, every task being
        // done/cancelled, a valid `review:implementation-phase-<n>` stamp and
        // zero open Feedback on the phase or its tasks; resolving is not a
        // definition input, so the stamp holds and verify fails on the
        // structural feedback, not the gate.

        // Apply is blocked by the STRUCTURAL feedback — every scope must be
        // green at the coherence gate.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(
            err.to_string().contains("unresolved review feedback"),
            "{err}"
        );
        assert!(err.to_string().contains("foo/feedback-structural"), "{err}");

        testutil::remove(&repo);
    }

    /// The coherence gate spans every feedback scope under
    /// `feedback-follows-its-target`, in four arms:
    ///
    /// 1. A forced plan-family cascade deletes the Feedback reviewing the
    ///    removed target together with its `Reviews` edge — the item does not
    ///    survive its target — so verify passes with none outstanding. It runs
    ///    while the phase is still unlatched (one task done, one started): the
    ///    forced removal and the re-review after it must reach their own guards,
    ///    and the second task is then finished to store the phase's latch.
    /// 2. The derived completion verdict stays phase-scoped — it reads only the
    ///    plan store, so an open Feedback outside its phase/tasks does not gate
    ///    it.
    /// 3. That same open item in the requirements tier mirror does block
    ///    verify, named by FQN, and a reviewer's resolution clears the gate.
    /// 4. A retained item the law does not police (the crash window: an open or
    ///    actioned Feedback whose reviewed target the store no longer holds)
    ///    still blocks verify, named by FQN, until a reviewer resolves it. It is
    ///    filed straight into the store because its target is a latched phase's
    ///    task slot — attaching or reopening an item on a latched target is the
    ///    terminal refusal pinned by `terminal_latch_refuses_plan_writes_…` —
    ///    and only action/resolve, which never reopen it, drive the reviewer
    ///    surface.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_gates_feedback_in_tier_mirrors() {
        let (apg_root, repo, _wt) = fixture("verify-tiers");

        // Plan store: phase 1 owns two tasks — one done, one still started — so
        // it is not derived-complete and carries no latch yet, keeping the
        // forced task cascade below on an unlatched phase. A realized planned
        // node keeps verify free of its own realization blocker.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-2".to_string(),
                title: "guard".to_string(),
                status: "started".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Store".to_string(),
                kind: "struct".to_string(),
                name: "Store".to_string(),
                parent: String::new(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-2".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // A plan-family review item dies with its target: the forced task
        // cascade removes the reviewed task, the Feedback that reviewed it and
        // that Feedback's Reviews edge — nothing is retained to keep blocking.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-orphan".to_string(),
            body: "plan issue".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-orphan".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
        });
        write_through(&apg_root, "foo", &recs).unwrap();

        plan_rm_task_at(&apg_root, "foo", 1, 1, true).unwrap();
        // Removing the task changes the phase's plan content, staling its
        // `review:plan-phase-1` stamp (`issue_plan_stamps` below re-issues it).
        // The phase is still unlatched (task 2 is not terminal), so the derived
        // verdict stays open and verify passes on the emptied cascade.
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(
            !recs.iter().any(|r| matches!(
                r,
                Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"
            )),
            "the reviewed task must be gone"
        );
        assert!(
            !recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-orphan"
            )),
            "the feedback must be deleted with its target, never retained"
        );
        assert!(
            !recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, .. } if from == "foo/feedback-orphan"
            )),
            "the deleted feedback's Reviews edge must be gone too"
        );
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify must pass once the cascade left no feedback outstanding"
        );

        // Finish the remaining task: the phase's non-empty task set is now all
        // done or cancelled, its `review:implementation-phase-1` stamp is valid
        // and zero open Feedback reviews the phase or its tasks, so the phase
        // derives complete and stores its one-way latch; the verdict below
        // reads a terminal phase.
        seed_task_status(&apg_root, "foo/plan.phase-01.task-2", "done");

        // A durable-node review lands in the requirements tier mirror — NOT the
        // plan store, so the old plan-store-only check never saw it.
        let mirror =
            specs::transient_feedback_path(&apg_root, "foo", apg::layers::Layer::Requirements);
        let feedback = vec![
            Record::Feedback {
                fqn: "foo/feedback-durable".to_string(),
                body: "durable issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-durable".to_string(),
                to: "requirements.requirement.timer".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror, "foo", &feedback).unwrap();

        // The derived completion verdict is phase-scoped: the open item in the
        // requirements tier mirror is outside the phase/its tasks, so it does
        // not gate the verdict even though verify still sees it.
        let recs = load_plan(&apg_root, "foo").unwrap();
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&apg_root).unwrap();
        assert!(
            phase_completion(&recs, &BTreeSet::new(), &stamps, 1).is_ok(),
            "phase completion must ignore feedback outside its scope"
        );

        // The coherence gate DOES see it: verify refuses, naming the FQN.
        let err = plan_verify_at(&apg_root, "foo").unwrap_err();
        assert!(
            err.to_string().contains("unresolved review feedback"),
            "{err}"
        );
        assert!(err.to_string().contains("foo/feedback-durable"), "{err}");

        // Resolve it → verify passes.
        let resolved: Vec<Record> = feedback
            .iter()
            .map(|r| match r {
                Record::Feedback {
                    fqn,
                    body,
                    disposition,
                    ..
                } => Record::Feedback {
                    fqn: fqn.clone(),
                    body: body.clone(),
                    status: "resolved".to_string(),
                    disposition: disposition.clone(),
                },
                other => other.clone(),
            })
            .collect();
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror, "foo", &resolved).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify must pass once every tier-mirror Feedback is resolved"
        );

        // The crash window is the one retained case the law does not police: an
        // item whose reviewed target the store does not hold (here a task the
        // store never held) still blocks verify while open or actioned, named by
        // FQN, and clears only when a reviewer resolves it. The item is written
        // straight to the store: its target names the latched phase's task slot,
        // so a reopen (the reject verb) would be refused, while an action and a
        // resolve stay allowed.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-kept".to_string(),
            body: "crash-window issue".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-kept".to_string(),
            to: "foo/plan.phase-01.task-9".to_string(),
        });
        write_through(&apg_root, "foo", &recs).unwrap();

        let blocks = |label: &str| {
            let err = plan_verify_at(&apg_root, "foo").unwrap_err();
            assert!(
                err.to_string().contains("unresolved review feedback"),
                "the {label} item must block verify: {err}"
            );
            assert!(err.to_string().contains("foo/feedback-kept"), "{err}");
        };
        blocks("open");
        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-kept", "foo", "actioned", None)
            .unwrap();
        blocks("actioned");

        apg::review_cmd::set_feedback_at(&apg_root, "foo/feedback-kept", "foo", "resolved", None)
            .unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify must pass once the retained item is resolved"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process): the plan is implicit — the
    /// plan-record arm (`apg plan add <project>`, retired by name) refuses
    /// naming the sub-entity forms, while a sub-entity arm creates the store on
    /// first use even with no requirement node files (the empty spec is a
    /// warning, never a blocker). The legacy `apg/specs/` store is never
    /// created.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_init_works_and_warns_without_spec_jsonl() {
        let (apg_root, repo, wt) = fixture("init-no-spec");

        // The plan-record arm refuses and writes no store.
        let err = with_cwd(&wt, || cmd_plan(&av(&["add", "foo"]))).unwrap_err();
        assert!(err.to_string().contains("a plan is implicit"), "{err}");
        assert!(
            err.to_string().contains("apg plan phase add|update|rm"),
            "{err}"
        );
        assert!(!specs::plan_store_dir(&apg_root).exists());

        // The phase-add boundary reads the tier chain; the seam writes only the
        // stamp log, never the plan store the assertions above police.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // No requirements yet: the phase arm creates the store on first use and
        // surfaces the empty-spec warning (a warning, never a blocker).
        with_cwd(&wt, || {
            cmd_plan(&av(&[
                "phase",
                "add",
                "foo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ]))
        })
        .unwrap();
        assert!(
            specs::plan_store_dir(&apg_root).exists(),
            "the first phase must create the plan store"
        );
        let recs = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            recs.iter().any(|r| matches!(
                r,
                Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
            )),
            "the phase must land in the split store"
        );
        // The legacy spec store is never created or referenced.
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );

        // A second project context creates its own store (the plan is
        // per-worktree), beside a requirement node file in the layers store.
        let wt2 = repo.start_project("bar");
        register_project(&repo, "bar");
        let bar_apg = wt2.join(specs::LAYOUT);
        layers::write_node(
            &bar_apg,
            &layers::NodeFile {
                body: "x".to_string(),
                ..nf("requirements", "requirement", "timer", &[])
            },
        )
        .unwrap();
        testutil::issue_plan_stamps(&bar_apg, "bar").unwrap();
        with_cwd(&wt2, || {
            cmd_plan(&av(&[
                "phase",
                "add",
                "bar",
                "1",
                "--title",
                "B1",
                "--deliverable",
                "D",
            ]))
        })
        .unwrap();
        assert!(specs::plan_store_dir(&bar_apg).exists());
        assert!(
            !bar_apg.join("specs").exists(),
            "apg/specs must never be written"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process): the plan is implicit — the
    /// plan-record arm refuses, writing nothing and leaving a store that holds
    /// feedback alone (the shape a target removal leaves behind) untouched;
    /// the sub-entity arms create the store on first use beside that feedback,
    /// which survives in the plans-tier companion.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process); run via cargo test-e2e"]
    fn plan_add_refuses_only_on_a_plan_record_and_preserves_feedback() {
        let (apg_root, repo, wt) = plan_store_fixture("add-plan-record");
        let companion = specs::plan_jsonl_path(&apg_root, "foo");

        // The plans-tier companion holds one open Feedback plus its Reviews
        // edge to a plan-family FQN the store does not hold.
        let feedback = [
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "retained".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            },
        ];
        specs::write_jsonl(&companion, &feedback).unwrap();

        // The plan-record arm refuses, naming the sub-entity forms, and writes
        // nothing — no store directory appears, the companion is byte-identical.
        let before = std::fs::read(&companion).unwrap();
        let refused = testutil::spawn_apg(&["plan", "add", "foo"], &wt);
        assert!(
            !refused.status.success(),
            "the plan-record arm must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("a plan is implicit"), "{stderr}");
        assert!(stderr.contains("apg plan phase add|update|rm"), "{stderr}");
        assert!(
            !specs::plan_store_dir(&apg_root).exists(),
            "a refused plan-record add must write no store"
        );
        assert_eq!(
            std::fs::read(&companion).unwrap(),
            before,
            "a refused plan-record add must leave the companion byte-identical"
        );

        // A sub-entity arm creates the plan in the split store on first use and
        // keeps the companion's feedback.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let added =
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt);
        assert!(
            added.status.success(),
            "a sub-entity arm must create the store: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        let records = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
            )),
            "the phase must land in the split store: {records:?}"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, body, status, disposition }
                    if fqn == "foo/feedback-1"
                        && body == "retained"
                        && status == "open"
                        && disposition.is_empty()
            )),
            "the seeded Feedback must survive the add: {records:?}"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )),
            "the seeded Reviews edge must survive the store write: {records:?}"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process/stamp log): the phase-add boundary —
    /// a branch whose stamp log holds no current `review:solution` refuses the
    /// phase add, the refusal names that review, and the split store afterwards
    /// holds neither `phase-1.jsonl` under `apg/.trans/plan/` nor its
    /// `tasks-1.jsonl` sibling — while the record the add would have written
    /// carries the zero-padded FQN `foo/plan.phase-01`. The same add lands once
    /// the shared fixture seam records the tier chain.
    ///
    /// The DB-less `plan_store_fixture` is the chosen shape: the phase-add arm
    /// returns tier names alone, so `require_predecessor` opens no
    /// `ArtifactDb`, and `global_delta_touched` needs only the fixture's real
    /// git repo — its base tree carries no `apg/layers/**`, so the delta is
    /// fail-safe true and the seam's rendering also includes `review:global`.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process/stamp log); run via cargo test-e2e"]
    fn plan_phase_add_refuses_without_a_current_solution_review_and_lands_once_stamped() {
        let (apg_root, repo, wt) = plan_store_fixture("phase-add-boundary");
        let store_dir = specs::plan_store_dir(&apg_root);

        // No stamp log yet: the add refuses, naming the solution review…
        let refused =
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt);
        assert!(
            !refused.status.success(),
            "an unstamped phase add must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("review:solution"), "{stderr}");
        // …and the split store holds neither the phase file nor its task sibling.
        assert!(
            !store_dir.join("phase-1.jsonl").exists(),
            "a refused phase add must write no phase-1.jsonl"
        );
        assert!(
            !store_dir.join("tasks-1.jsonl").exists(),
            "a refused phase add must write no tasks-1.jsonl"
        );
        assert!(
            store::load_store(&apg_root, "foo").unwrap().is_empty(),
            "a refused phase add must leave the store empty"
        );

        // The shared fixture seam records the tier chain (plus `review:global`,
        // the fail-safe-true delta's name); the same add then lands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let added =
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt);
        assert!(
            added.status.success(),
            "a stamped phase add must land: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            store_dir.join("phase-1.jsonl").exists(),
            "the landed phase add must write phase-1.jsonl"
        );
        let records = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
            )),
            "the phase record must carry the zero-padded FQN: {records:?}"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process/stamp log): the phase-add boundary's
    /// `review:global` arm. With `review:solution` current, a phase add on a
    /// branch whose merge-base delta touches `apg/layers/global/**` refuses
    /// naming `review:global` alone and lands once that name is issued — while a
    /// branch over a base that carries a parseable `apg/layers/**` and whose
    /// delta spares the global layer lands with `review:solution` alone, no
    /// `review:global` issued at all.
    ///
    /// The arm reads [`artifacts::stamp::gate::global_delta_touched`], never a
    /// fixture-set flag, so the scenario asserts that answer on both branches.
    /// The negative branch's base MUST carry a parseable spec: the helper is
    /// fail-safe toward `true`, so an `apg/layers/**`-less base would answer
    /// `true` and demand the very name that arm must not require. `review:solution`
    /// alone is issued through the library issuer the shared fixture seam wraps,
    /// because `review:solution`'s relevant set folds the global layer: it is
    /// issued AFTER the branch's law lands, and it is the only name current when
    /// the refusal is read.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process/stamp log); run via cargo test-e2e"]
    fn plan_phase_add_demands_the_global_review_only_when_the_delta_touches_the_global_layer() {
        // (1) The delta touches `apg/layers/global/**`: refuse naming
        // `review:global`, land once that name is issued.
        let (apg_root, repo, wt) = specced_plan_store_fixture("phase-add-global");
        layers::write_node(&apg_root, &testutil::node("global", "constraint", "laws")).unwrap();
        wt_commit_paths(&wt, &["apg/layers/global"], "author the law");
        assert!(
            artifacts::stamp::gate::global_delta_touched(&apg_root).unwrap(),
            "a branch adding a global-layer node moves the merge-base delta"
        );
        issue_review_stamp(&apg_root, "foo", "review:solution");

        let refused =
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt);
        assert!(
            !refused.status.success(),
            "a phase add without the global review must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("review:global"),
            "the refusal must name the missing global review: {stderr}"
        );
        assert!(
            !stderr.contains("review:solution"),
            "the current solution review must not be demanded: {stderr}"
        );

        // The shared fixture seam renders `review:global` too (the delta answers
        // true); the same add then lands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let added =
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt);
        assert!(
            added.status.success(),
            "the add must land once review:global is issued: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            store::load_store(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r,
                    Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
                )),
            "the landed phase must sit in the split store"
        );
        testutil::remove(&repo);

        // (2) A base that carries a parseable spec and a branch touching no
        // global node: the delta is false, so `review:solution` alone lands the
        // add without `review:global`.
        let (apg_root, repo, wt) = specced_plan_store_fixture("phase-add-no-global");
        assert!(
            !artifacts::stamp::gate::global_delta_touched(&apg_root).unwrap(),
            "a parseable base spec and no global change must answer false"
        );
        issue_review_stamp(&apg_root, "foo", "review:solution");
        let added =
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt);
        assert!(
            added.status.success(),
            "a delta sparing the global layer must land without review:global: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            store::load_store(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r,
                    Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
                )),
            "the landed phase must sit in the split store"
        );
        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process/DB/stamp log): the plan-skeleton
    /// boundary. The FIRST `apg plan task add` into an empty phase refuses while
    /// the stamp log holds no current `review:plan-skeleton`, the refusal names
    /// that review, and the split store afterwards holds no `tasks-1.jsonl`
    /// under `apg/.trans/plan/`; the same add lands once the shared fixture seam
    /// records that name. A SECOND task into that now non-empty phase lands with
    /// the skeleton stamp stale — a task into a non-empty phase is not the
    /// skeleton boundary and stays ungated.
    ///
    /// The DB-backed [`fixture`] is the chosen shape: the skeleton arm is a plan
    /// name, so `require_predecessor` opens the branch `ArtifactDb` read-only
    /// and folds [`relevant_set::branch_code_paths`] over it, and a missing
    /// `db.lbug` refuses rather than degrading.
    ///
    /// Two seam steps, in this order. The FIRST issues the phase-add boundary's
    /// own predecessors — the tier chain, plus `review:global` because the
    /// fixture's base tree carries no `apg/layers/**` so the delta is fail-safe
    /// true — BEFORE the phase add. The SECOND follows that add's
    /// `write_through`, which has landed `phase-1.jsonl` on disk: only then does
    /// `required_stamp_names` carry `review:plan-skeleton` (it is added once a
    /// `PlanPhase` record exists), and a plan name's sha is recomputed from the
    /// store bytes on disk, never from in-memory records.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process/DB/stamp log); run via cargo test-e2e"]
    fn plan_first_task_add_refuses_without_a_current_skeleton_review_and_lands_once_stamped() {
        /// The `plan task add` argv for task `k` of `foo`'s phase 1.
        fn task_add<'a>(k: &'a str, title: &'a str) -> [&'a str; 12] {
            [
                "plan",
                "task",
                "add",
                "foo",
                "1",
                k,
                "--title",
                title,
                "--assigned-to",
                "agent.implementer",
                "--implements",
                IMPLEMENTS,
            ]
        }

        let (apg_root, repo, wt) = fixture("task-add-boundary");
        author_component(&apg_root, "implementer");
        let store_dir = specs::plan_store_dir(&apg_root);

        // Step 1 — the phase-add boundary's predecessors, issued BEFORE the add.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let phase = testutil::spawn_apg(
            &[
                "plan",
                "phase",
                "add",
                "foo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
            &wt,
        );
        assert!(
            phase.status.success(),
            "the stamped phase add must land: {}",
            String::from_utf8_lossy(&phase.stderr)
        );
        assert!(
            store_dir.join("phase-1.jsonl").exists(),
            "the landed phase add must write phase-1.jsonl"
        );
        assert!(
            !store_dir.join("tasks-1.jsonl").exists(),
            "the empty phase starts with no task sibling"
        );

        // The first task into the still-empty phase: no current skeleton stamp.
        let refused = testutil::spawn_apg(&task_add("1", "T1"), &wt);
        assert!(
            !refused.status.success(),
            "an unstamped first task add must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("review:plan-skeleton"),
            "the refusal must name the skeleton review: {stderr}"
        );
        assert!(
            !store_dir.join("tasks-1.jsonl").exists(),
            "a refused first task add must write no tasks-1.jsonl"
        );
        assert!(
            !store::load_store(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(r, Record::Task { .. })),
            "a refused first task add must leave the store taskless"
        );

        // Step 2 — the phase record is on disk, so the seam now renders the
        // skeleton name; the same add then lands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let added = testutil::spawn_apg(&task_add("1", "T1"), &wt);
        assert!(
            added.status.success(),
            "the first task add must land once the skeleton is stamped: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            store_dir.join("tasks-1.jsonl").exists(),
            "the landed first task add must write tasks-1.jsonl"
        );

        // The third arm: moving the phase record the skeleton covers stales the
        // stamp. Prove that staleness through the very check the boundary takes…
        let updated = testutil::spawn_apg(
            &[
                "plan",
                "phase",
                "update",
                "foo",
                "1",
                "--title",
                "P1 revised",
            ],
            &wt,
        );
        assert!(
            updated.status.success(),
            "the phase update must land: {}",
            String::from_utf8_lossy(&updated.stderr)
        );
        let stale = artifacts::stamp::gate::require_predecessor(
            &apg_root,
            "foo",
            &artifacts::stamp::gate::predecessor_requirements(
                artifacts::stamp::gate::Stage::FirstTaskAdd,
                false,
            ),
        )
        .unwrap_err()
        .to_string();
        assert!(
            stale.contains("stale") && stale.contains("review:plan-skeleton"),
            "the phase update must leave the skeleton stamp stale: {stale}"
        );

        // …then land a second task into the now non-empty phase, which is not
        // the skeleton boundary and so takes no predecessor at all.
        let second = testutil::spawn_apg(&task_add("2", "T2"), &wt);
        assert!(
            second.status.success(),
            "a task into a non-empty phase must land with the skeleton stale: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let landed = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            landed.iter().any(
                |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-2")
            ),
            "the second task must sit in the non-empty phase: {landed:?}"
        );
        assert_eq!(
            landed
                .iter()
                .filter(|r| matches!(r, Record::Task { .. }))
                .count(),
            2,
            "exactly the two landed tasks: {landed:?}"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process/DB/stamp log): the phase-1 first-start
    /// boundary, all four arms.
    ///
    /// (1) A plan declaring phase 1 and one `planned` task refuses the CLI
    /// `apg plan task status foo foo/plan.phase-01.task-1 started` while the
    /// stamp log holds no `review:plan-holistic`: the stderr names that review
    /// and `progress.jsonl` is byte-identical afterwards, so no transition
    /// record landed.
    /// (2) Once [`testutil::issue_plan_stamps`] records that name the same start
    /// lands, and the task then reaches `done`.
    /// (3) A recorded-but-*stale* `review:plan-holistic` — issued, then a
    /// solution-layer node written through the library afterwards, so the
    /// recomputed content sha differs — is refused and named `stale`, never
    /// silently accepted.
    /// (4) A phase whose task 1 is seeded `started` in `progress.jsonl` starts
    /// task 2 through the CLI with an empty stamp log: the boundary gates the
    /// phase's **first** `started` transition alone, and membership is the
    /// `Contains`-derived set, so a `started` sibling makes the move a non-first
    /// start.
    ///
    /// The DB-backed [`fixture`] is required: a plan name's sha is recomputed
    /// from the on-disk plan store and the branch DB's code-path map, so the
    /// fixture needs a real `db.lbug`.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process/DB/stamp log); run via cargo test-e2e"]
    fn plan_first_start_requires_the_holistic_review_while_a_non_first_start_takes_none() {
        const PHASE: &str = "foo/plan.phase-01";
        const TASK: &str = "foo/plan.phase-01.task-1";
        let start = ["plan", "task", "status", "foo", TASK, "started"];

        let (apg_root, repo, wt) = fixture("first-start-boundary");
        let records = vec![
            Record::PlanPhase {
                fqn: PHASE.to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: TASK.to_string(),
                title: "T1".to_string(),
                status: "planned".to_string(),
            },
            Record::Contains {
                from: PHASE.to_string(),
                to: TASK.to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        store::save_store(&apg_root, "foo", &records).unwrap();
        let progress_path = specs::plan_store_dir(&apg_root).join("progress.jsonl");
        let before = std::fs::read(&progress_path).unwrap();
        assert!(
            progress_has(&before, TASK, "planned"),
            "the seed's progress line reads planned: {}",
            String::from_utf8_lossy(&before)
        );

        // (1) No stamp log: the phase-1 first start refuses, names the holistic
        // review, and lands no transition record.
        let refused = testutil::spawn_apg(&start, &wt);
        assert!(
            !refused.status.success(),
            "an unstamped first start must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("review:plan-holistic"),
            "the refusal must name the holistic review: {stderr}"
        );
        let after = std::fs::read(&progress_path).unwrap();
        assert_eq!(
            after, before,
            "a refused first start must leave progress.jsonl byte-identical"
        );
        assert!(
            !progress_has(&after, TASK, "started"),
            "a refused first start must land no transition record"
        );

        // (3) A current issuance, then a solution-layer write through the
        // library: the recomputed content sha moves, so the same start is
        // refused and the recorded name is named stale, never accepted.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        layers::write_project(
            &apg_root,
            &[testutil::node("solution", "component", "reviewer")],
            &[],
        )
        .unwrap();
        let stale = testutil::spawn_apg(&start, &wt);
        assert!(
            !stale.status.success(),
            "a stale holistic review must refuse the first start: {}",
            String::from_utf8_lossy(&stale.stdout)
        );
        let stderr = String::from_utf8_lossy(&stale.stderr);
        assert!(
            stderr.contains("review:plan-holistic") && stderr.contains("stale"),
            "the refusal must name the recorded name as stale: {stderr}"
        );
        assert!(
            !stderr.contains("missing:"),
            "a recorded-but-stale name is not reported missing: {stderr}"
        );
        assert_eq!(
            std::fs::read(&progress_path).unwrap(),
            before,
            "a stale-stamp refusal must also land no transition record"
        );

        // (2) Once the seam re-records the name over the moved solution layer,
        // the same start lands and the task reaches done.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let started = testutil::spawn_apg(&start, &wt);
        assert!(
            started.status.success(),
            "the stamped first start must land: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        assert!(
            progress_has(&std::fs::read(&progress_path).unwrap(), TASK, "started"),
            "the landed start must write the started progress line"
        );
        let done = testutil::spawn_apg(&["plan", "task", "status", "foo", TASK, "done"], &wt);
        assert!(
            done.status.success(),
            "a started task must reach done: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        assert!(
            store::load_store(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r,
                    Record::Task { fqn, status, .. } if fqn == TASK && status == "done"
                )),
            "the stored task must read done"
        );
        assert!(
            progress_has(&std::fs::read(&progress_path).unwrap(), TASK, "done"),
            "progress.jsonl must carry the done line"
        );
        testutil::remove(&repo);

        // (4) A non-first start takes no predecessor: task 1 is seeded
        // `started` and this fixture issues no stamp at all, yet task 2 starts.
        let t1 = "foo/plan.phase-01.task-1";
        let t2 = "foo/plan.phase-01.task-2";
        let (apg_root, repo, wt) = fixture("first-start-sibling");
        let records = vec![
            Record::PlanPhase {
                fqn: PHASE.to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: t1.to_string(),
                title: "T1".to_string(),
                status: "started".to_string(),
            },
            Record::Task {
                fqn: t2.to_string(),
                title: "T2".to_string(),
                status: "planned".to_string(),
            },
            Record::Contains {
                from: PHASE.to_string(),
                to: t1.to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: PHASE.to_string(),
                to: t2.to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        store::save_store(&apg_root, "foo", &records).unwrap();
        assert!(
            !apg_root.join(specs::TRANS).join("stamp.redb").exists(),
            "this fixture must hold an empty stamp log"
        );
        let started = testutil::spawn_apg(&["plan", "task", "status", "foo", t2, "started"], &wt);
        assert!(
            started.status.success(),
            "a non-first start takes no predecessor and must land: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        let progress =
            std::fs::read(specs::plan_store_dir(&apg_root).join("progress.jsonl")).unwrap();
        assert!(
            progress_has(&progress, t1, "started") && progress_has(&progress, t2, "started"),
            "both tasks read started: {}",
            String::from_utf8_lossy(&progress)
        );
        testutil::remove(&repo);
    }

    /// E2E: the phase-n first-start ladder through the real CLI, all four arms.
    ///
    /// With phases 1 and 2 declared and phase 2's first task `planned`:
    ///
    /// (1) `review:phase-pre-start-2` is current — the widened
    /// [`testutil::issue_plan_stamps`] records it — while phase 1 carries no
    /// stored completion latch, and the start refuses naming that latch, never
    /// the pre-start review it already holds, leaving `progress.jsonl`
    /// byte-identical: the latch arm wins when only the pre-start arm is
    /// satisfied.
    /// (2) Once phase 1 carries `completion: Some(true)` and the stamp log holds
    /// no `review:phase-pre-start-2`, the identical start refuses naming that
    /// review and lands no transition record.
    /// (3) Once the widened seam records it, the same start lands.
    /// (4) A third arm removes phase 1 from the store and shows the identical
    /// start still refusing, naming phase 1 as the absent predecessor — an
    /// undeclared phase carries no latch, so that arm refuses before the now
    /// stale pre-start review is consulted.
    ///
    /// The DB-backed [`fixture`] is required: a plan name's sha is recomputed
    /// from the on-disk plan store and the branch DB's code-path map.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process/DB/stamp log); run via cargo test-e2e"]
    fn phase_n_first_start_requires_the_latch_before_the_pre_start_review() {
        const P1: &str = "foo/plan.phase-01";
        const P2: &str = "foo/plan.phase-02";
        const P1_T1: &str = "foo/plan.phase-01.task-1";
        const TASK: &str = "foo/plan.phase-02.task-1";
        let start = ["plan", "task", "status", "foo", TASK, "started"];

        let (apg_root, repo, wt) = fixture("phase-n-ladder");
        let progress_path = specs::plan_store_dir(&apg_root).join("progress.jsonl");
        let phase = |fqn: &str, number: u32, completion: Option<bool>| Record::PlanPhase {
            fqn: fqn.to_string(),
            number,
            title: format!("P{number}"),
            deliverable: format!("D{number}"),
            status: "pending".to_string(),
            completion,
        };
        let records = vec![
            phase(P1, 1, None),
            Record::Task {
                fqn: P1_T1.to_string(),
                title: "T1".to_string(),
                status: "done".to_string(),
            },
            Record::Contains {
                from: P1.to_string(),
                to: P1_T1.to_string(),
                properties: layers::NodeProperties::default(),
            },
            phase(P2, 2, None),
            Record::Task {
                fqn: TASK.to_string(),
                title: "T2".to_string(),
                status: "planned".to_string(),
            },
            Record::Contains {
                from: P2.to_string(),
                to: TASK.to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        store::save_store(&apg_root, "foo", &records).unwrap();

        // (1) The widened seam records `review:phase-pre-start-2` for phase 2
        // while phase 1 — its one task done, but no implementation-phase review
        // ever issued — derives no completion latch.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let stored = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            stored.iter().all(|r| !matches!(
                r,
                Record::PlanPhase {
                    completion: Some(true),
                    ..
                }
            )),
            "no phase may hold the latch yet: {stored:?}"
        );
        let before = std::fs::read(&progress_path).unwrap();
        let refused = testutil::spawn_apg(&start, &wt);
        assert!(
            !refused.status.success(),
            "a phase-2 first start without phase 1's latch must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("no completed phase 1") && stderr.contains("completion"),
            "the refusal must name phase 1's missing completion latch: {stderr}"
        );
        assert!(
            !stderr.contains("review:phase-pre-start-2"),
            "the pre-start review is current, so the latch arm must be what refused: {stderr}"
        );
        assert_eq!(
            std::fs::read(&progress_path).unwrap(),
            before,
            "a refused first start must leave progress.jsonl byte-identical"
        );

        // (2) The latch is stored and the log holds no pre-start review: the
        // same start refuses naming that review. The transient log is discarded
        // so the name is absent rather than stale, and the latch is seeded
        // directly — `save_store` only ever adds a latch, never clears one.
        let stamp_log = apg_root.join(specs::TRANS).join("stamp.redb");
        std::fs::remove_file(&stamp_log).unwrap();
        let mut latched = store::load_store(&apg_root, "foo").unwrap();
        for record in &mut latched {
            if let Record::PlanPhase {
                number, completion, ..
            } = record
                && *number == 1
            {
                *completion = Some(true);
            }
        }
        store::save_store(&apg_root, "foo", &latched).unwrap();
        assert!(!stamp_log.exists(), "the arm needs an empty stamp log");
        let stored = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            stored.iter().any(|r| matches!(
                r,
                Record::PlanPhase {
                    number: 1,
                    completion: Some(true),
                    ..
                }
            )),
            "phase 1 must carry the stored latch: {stored:?}"
        );
        let before = std::fs::read(&progress_path).unwrap();
        let refused = testutil::spawn_apg(&start, &wt);
        assert!(
            !refused.status.success(),
            "a start without the pre-start review must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("missing:") && stderr.contains("review:phase-pre-start-2"),
            "with the latch satisfied the pre-start review is what refuses: {stderr}"
        );
        assert!(
            !stderr.contains("completion"),
            "the latch arm must not fire once phase 1 carries it: {stderr}"
        );
        assert_eq!(
            std::fs::read(&progress_path).unwrap(),
            before,
            "a refused first start must leave progress.jsonl byte-identical"
        );

        // (3) Once the widened seam records the pre-start review, the start
        // lands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let started = testutil::spawn_apg(&start, &wt);
        assert!(
            started.status.success(),
            "the stamped phase-2 first start must land: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        assert!(
            progress_has(&std::fs::read(&progress_path).unwrap(), TASK, "started"),
            "the landed start must write the started progress line"
        );

        // (4) Phase 1 removed from the store: an undeclared predecessor carries
        // no latch, so the identical start refuses again — the latch arm fires
        // although `review:phase-pre-start-2` is now recorded (and stale).
        let mut pruned: Vec<Record> = store::load_store(&apg_root, "foo")
            .unwrap()
            .into_iter()
            .filter(|record| match record {
                Record::PlanPhase { number, .. } => *number != 1,
                Record::Task { fqn, .. } => fqn != P1_T1,
                Record::Contains { from, to, .. } => from != P1 && to != P1_T1,
                _ => true,
            })
            .collect();
        for record in &mut pruned {
            if let Record::Task { fqn, status, .. } = record
                && fqn == TASK
            {
                *status = "planned".to_string();
            }
        }
        store::save_store(&apg_root, "foo", &pruned).unwrap();
        let stored = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            stored
                .iter()
                .all(|r| !matches!(r, Record::PlanPhase { number: 1, .. })),
            "phase 1 must be gone from the store: {stored:?}"
        );
        let before = std::fs::read(&progress_path).unwrap();
        let refused = testutil::spawn_apg(&start, &wt);
        assert!(
            !refused.status.success(),
            "a start under an undeclared phase 1 must refuse: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("no completed phase 1") && stderr.contains("completion"),
            "an absent phase 1 carries no latch, so the refusal must name it: {stderr}"
        );
        assert!(
            !stderr.contains("review:phase-pre-start-2"),
            "the latch arm must refuse before the stale pre-start review is consulted: {stderr}"
        );
        assert_eq!(
            std::fs::read(&progress_path).unwrap(),
            before,
            "a refused first start must leave progress.jsonl byte-identical"
        );

        testutil::remove(&repo);
    }

    /// E2e (real plan store/git/process): seam D and the write guard's
    /// fail-closed `None` branch, proven directly against the store API with
    /// raw JSONL lines — never a `Record::Plan` constructor, so the scenario
    /// compiles both before and after that retired variant is deleted.
    ///
    /// (1) A predecessor-written store's `phase-1.jsonl` carries a retired
    /// `plan` line beside a real `plan_phase` record: the `plan` line is
    /// skipped by name on read, so the neighbouring record still loads and the
    /// read returns exactly that `PlanPhase`. (2) `save_store`'s legacy-plan
    /// guard reads the same line-level helper and treats a skipped `plan` line
    /// as legacy-plan-present, so a plan-only companion refuses fail-closed —
    /// naming the companion, `legacy single-file plan` and `never migrates or
    /// deletes` — leaving the file byte-identical and creating no store
    /// directory. (3) The false-positive control: a feedback-only companion
    /// loads its `Feedback` and `Reviews` edge and saves without refusal — this
    /// arm, not the CLI-level sibling
    /// `plan_add_refuses_only_on_a_plan_record_and_preserves_feedback`, is the
    /// direct `save_store` no-refusal proof.
    ///
    /// The plan-only refusal is proven by this scenario's second arm in the
    /// phase gate's `plan_cmd_e2e` run (gate task 30), never by the pure
    /// helper's unit test alone.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/git/process); run via cargo test-e2e"]
    fn legacy_plan_line_is_skipped_on_load_and_refused_on_save() {
        let legacy_plan = "{\"type\":\"plan\",\"fqn\":\"foo/plan\",\"title\":\"Legacy\",\"strategy\":\"the old single file\"}\n";
        let real_phase = "{\"type\":\"plan_phase\",\"fqn\":\"foo/plan.phase-01\",\"number\":1,\"title\":\"P1\",\"deliverable\":\"D\",\"status\":\"pending\"}\n";

        // (1) A predecessor-written store: the retired `plan` line is skipped on
        // read while the neighbouring real `plan_phase` record still loads.
        let (apg_root, repo, _wt) = plan_store_fixture("legacy-skip-load");
        let store_dir = specs::plan_store_dir(&apg_root);
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(
            store_dir.join("phase-1.jsonl"),
            format!("{legacy_plan}{real_phase}"),
        )
        .unwrap();
        let loaded = store::load_store(&apg_root, "foo").unwrap();
        assert_eq!(loaded.len(), 1, "exactly the real record loads: {loaded:?}");
        assert!(
            matches!(&loaded[0], Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"),
            "the neighbouring PlanPhase must survive the skipped plan line: {loaded:?}"
        );
        testutil::remove(&repo);

        // (2) A plan-only companion: the skipped line reads as
        // legacy-plan-present, so the save refuses fail-closed instead of
        // silently deleting it.
        let (apg_root, repo, _wt) = plan_store_fixture("legacy-skip-refuse");
        let companion = specs::plan_jsonl_path(&apg_root, "foo");
        std::fs::create_dir_all(companion.parent().unwrap()).unwrap();
        std::fs::write(&companion, legacy_plan).unwrap();
        let before = std::fs::read(&companion).unwrap();
        let err = store::save_store(&apg_root, "foo", &[])
            .expect_err("a legacy plan-only companion must refuse the save");
        let message = format!("{err:#}");
        assert!(
            message.contains(companion.to_str().unwrap()),
            "the refusal must name the companion: {message}"
        );
        assert!(
            message.contains("legacy single-file plan"),
            "the refusal must say what the file holds: {message}"
        );
        assert!(
            message.contains("never migrates or deletes"),
            "the refusal must state the store's posture: {message}"
        );
        assert_eq!(
            std::fs::read(&companion).unwrap(),
            before,
            "a refused save must leave the legacy plan byte-identical"
        );
        assert!(
            !specs::plan_store_dir(&apg_root).exists(),
            "a refused save must create no store directory"
        );
        testutil::remove(&repo);

        // (3) The false-positive control: a feedback-only companion is never
        // mistaken for a legacy plan — it loads and saves without refusal.
        let (apg_root, repo, _wt) = plan_store_fixture("legacy-skip-control");
        let companion = specs::plan_jsonl_path(&apg_root, "foo");
        std::fs::create_dir_all(companion.parent().unwrap()).unwrap();
        std::fs::write(
            &companion,
            concat!(
                "{\"type\":\"feedback\",\"fqn\":\"foo/feedback-1\",\"body\":\"retained\",\"status\":\"open\",\"disposition\":\"\"}\n",
                "{\"type\":\"reviews\",\"from\":\"foo/feedback-1\",\"to\":\"foo/plan.phase-01.task-1\"}\n",
            ),
        )
        .unwrap();
        let loaded = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            loaded.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, body, status, disposition }
                    if fqn == "foo/feedback-1"
                        && body == "retained"
                        && status == "open"
                        && disposition.is_empty()
            )),
            "the companion's Feedback must load: {loaded:?}"
        );
        assert!(
            loaded.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )),
            "the companion's Reviews edge must load: {loaded:?}"
        );
        store::save_store(&apg_root, "foo", &loaded)
            .expect("a feedback-only companion must not refuse the save");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_mutations_never_commit() {
        // Transience (SPEC §4.2/§5): plan mutations write the gitignored
        // `.trans/plan/` store and NEVER auto-commit — the project branch HEAD,
        // the main HEAD and the tree stay untouched through add/done/note
        // mutations.
        let (apg_root, repo, wt) = fixture("never-commit");
        write_plan(&apg_root);
        // A done assertion needs a started task: seed the transition's source.
        seed_task_status(&apg_root, "foo/plan.phase-01.task-1", "started");
        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // plan phase add (a phase), plan done (assertion), plan note (a refusal)
        // — three mutations through the central funnel.
        let mut records = load_plan(&apg_root, "foo").unwrap();
        // The phase-add boundary reads the tier chain from the store on disk:
        // issue the seam before the phase add (no task lands in it).
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let plan_fqn = "foo/plan".to_string();
        plan_add_phase_at(
            &apg_root,
            "foo",
            &mut records,
            &plan_fqn,
            2,
            "P2",
            "D2",
            &[],
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        let err = plan_note_at(
            &apg_root,
            "foo",
            "foo/plan.phase-01.task-1",
            "concern noted",
            "note",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("plan note refused"), "{msg}");
        assert!(msg.contains("no store home"), "{msg}");

        // The plan state landed in the transient store...
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-02"
        )));
        // ...and the note has no store home: never a plan-store file, never a
        // store directory entry.
        for path in specs::plan_files(&apg_root) {
            let recs: Vec<Record> = specs::read_jsonl(&path).unwrap();
            assert!(
                !recs
                    .iter()
                    .any(|r| matches!(r, Record::Note { .. } | Record::Details { .. })),
                "a note must never be persisted: {}",
                path.display()
            );
        }
        // ...and nothing was committed: `.trans` is gitignored and transient.
        assert_eq!(
            repo.head_sha(),
            head_before,
            "plan mutations must never move the main HEAD"
        );
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "plan mutations must never auto-commit on the project branch"
        );
        assert!(
            repo.is_clean(),
            "the tree must stay clean — plan files are gitignored"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_remaining_mutation_paths_never_commit() {
        // Transience surface completion (SPEC §4.2/§5):
        // `plan_mutations_never_commit` covers add-phase/done/note; this
        // closes the rest of the mutation surface: task add (an accepted
        // creates through the write-through funnel, and a refused modifies
        // leaving the on-disk store byte-identical), planned-node declaration,
        // phase update (the retired link's successor), and the derived
        // completion verdict.
        // Every mutation writes only the gitignored `.trans/plan/` store:
        // the project branch HEAD (where an auto-commit would land), the main
        // HEAD, and the tree all stay untouched.
        let (apg_root, repo, wt) = fixture("never-commit-rest");
        author_component(&apg_root, "implementer");
        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // The plan is implicit: the first phase creates the store on an empty
        // store (no plan-record create step).
        // The phase-add boundary reads the tier chain: issue the seam before
        // the add, then again once the phase is on disk for the first task.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let mut records = Vec::new();
        plan_add_phase_at(
            &apg_root,
            "foo",
            &mut records,
            "foo/plan",
            1,
            "P1",
            "D1",
            &[],
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();

        // A refused modifies (unresolvable FQN) leaves the on-disk store
        // byte-identical — no partial Task record, no write, no commit.
        let before_store = store_snapshot(&apg_root);
        let err = plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "modifies", "github.com/x/y.Nope", "")],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not resolve in the scanned graph"),
            "{err}"
        );
        assert_eq!(
            store_snapshot(&apg_root),
            before_store,
            "a refused task add must not touch the plan store"
        );

        // The skeleton boundary reads the phase the write-through above landed
        // on disk: re-issue the seam before the first task add.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // An accepted creates against an unplanned FQN lands through the
        // funnel, verb + target on the task record. The planned-node
        // declaration (the `plan planned add` write) goes in the SAME write so
        // the creates target is never briefly dangling.
        plan_add_task_at(
            &apg_root,
            "foo",
            &mut records,
            1,
            1,
            "T",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("struct", "creates", "github.com/x/y.Gateway", "")],
        )
        .unwrap();
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        write_through(&apg_root, "foo", &records).unwrap();

        // update phase (an in-place write-through — the retired link's
        // successor), then done → review → the derived completion verdict.
        plan_update_phase_at("foo", &mut records, 1, Some("P1b"), None, None).unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        seed_task_status(&apg_root, "foo/plan.phase-01.task-1", "started");
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        // The derived verdict holds from the non-empty task set (every task
        // done or cancelled), the store's valid
        // `review:implementation-phase-1` stamp and zero open Feedback;
        // completion writes no status.
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        let recs = load_plan(&apg_root, "foo").unwrap();
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&apg_root).unwrap();
        assert!(
            phase_completion(&recs, &BTreeSet::new(), &stamps, 1).is_ok(),
            "the derived completion verdict must hold"
        );

        // The state landed in the transient store: the derived verdict (stored
        // `status` still `pending`), the task (done) with its verb + target,
        // and the planned node.
        let phase_status = recs
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase { fqn, status, .. } if fqn == "foo/plan.phase-01" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            phase_status, "pending",
            "completion must never write the durable phase status"
        );
        // The derived `(complete)` marker reports that verdict on a phase whose
        // stored status is not `done`.
        let rendered = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &wt);
        assert!(
            rendered.status.success(),
            "render must succeed: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        assert!(
            String::from_utf8_lossy(&rendered.stdout).contains("## Phase 1 (complete) [green]"),
            "the render must carry the derived completion marker:\n{}",
            String::from_utf8_lossy(&rendered.stdout)
        );
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::Task { fqn, status, .. }
                if fqn == "foo/plan.phase-01.task-1"
                    && status == "done"
        )));
        assert!(recs.iter().any(|r| matches!(
            r,
            Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Gateway"
        )));

        // ...and nothing was committed: `.trans` is gitignored and transient.
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "plan mutations must never auto-commit on the project branch"
        );
        assert_eq!(
            repo.head_sha(),
            head_before,
            "plan mutations must never move the main HEAD either"
        );
        assert!(
            repo.is_clean(),
            "the tree must stay clean — plan files are gitignored"
        );

        testutil::remove(&repo);
    }

    /// Int (fixture repo/branch DB): the retired `apg plan init` is an unknown
    /// subcommand, and every plan-level `add`/`update`/`rm` form — with and
    /// without `--title`/`--strategy`, with and without `--force` — exits
    /// non-zero with the one implicit-plan message and writes nothing: no store
    /// file or directory appears, and an existing store stays byte-identical.
    /// The sub-entity forms still create the plan and remove a phase.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_add_update_cli_and_init_retirement() {
        let (apg_root, repo, wt) = fixture("plan-add-update-cli");

        // `apg plan init` is retired at dispatch: an unknown subcommand. The
        // match fails before any root resolution, so no cwd is needed.
        let err = cmd_plan(&["init".to_string(), "foo".to_string()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown apg plan subcommand: init"),
            "{err}"
        );

        // Every plan-level form refuses at dispatch with the one message, before
        // any project or store resolution, and writes nothing at all.
        for argv in [
            &["plan", "add", "foo"][..],
            &["plan", "add", "foo", "--title", "T"],
            &["plan", "add", "foo", "--title", "T", "--strategy", "S"],
            &["plan", "update", "foo"],
            &["plan", "update", "foo", "--title", "T"],
            &["plan", "update", "foo", "--title", "T", "--strategy", "S"],
            &["plan", "rm", "foo"],
            &["plan", "rm", "foo", "--force"],
        ] {
            let out = testutil::spawn_apg(argv, &wt);
            assert!(
                !out.status.success(),
                "{argv:?} must exit non-zero: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains("a plan is implicit"), "{argv:?}: {stderr}");
            assert!(
                stderr.contains("author and edit its entities through the grouped surface"),
                "{argv:?}: {stderr}"
            );
            assert!(
                stderr.contains("apg plan phase add|update|rm"),
                "{argv:?}: {stderr}"
            );
            assert!(
                !specs::plan_store_dir(&apg_root).exists(),
                "{argv:?} must write no store"
            );
        }

        // The grouped surface is strict about its coordinates: a missing group
        // verb or project is a usage refusal, `planned update` is retired by
        // name, and no usage line advertises a verb its group refuses.
        for (argv, needle, absent) in [
            (
                &["plan", "phase"][..],
                "usage: apg plan phase <add|update|rm> <project> …",
                None,
            ),
            (
                &["plan", "phase", "add"][..],
                "usage: apg plan phase add <project> …",
                None,
            ),
            (
                &["plan", "planned"][..],
                "usage: apg plan planned <add|rm> <project> …",
                Some("<add|update|rm>"),
            ),
            (
                &["plan", "planned", "update", "foo"][..],
                "`apg plan planned update` is retired",
                None,
            ),
        ] {
            let out = testutil::spawn_apg(argv, &wt);
            assert!(
                !out.status.success(),
                "{argv:?} must exit non-zero: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(needle), "{argv:?}: {stderr}");
            if let Some(absent) = absent {
                assert!(
                    !stderr.contains(absent),
                    "{argv:?} must not advertise {absent}: {stderr}"
                );
            }
            assert!(
                !specs::plan_store_dir(&apg_root).exists(),
                "{argv:?} must write no store"
            );
        }

        // The sub-entity form still creates the plan in the split store...
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            testutil::spawn_apg(&["plan", "phase", "add", "foo", "1", "--title", "P1"], &wt)
                .status
                .success()
        );
        let records = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
            )),
            "the phase must land in the split store: {records:?}"
        );

        // ...an existing store survives every plan-level refusal byte-identical...
        let before = store_snapshot(&apg_root);
        for argv in [
            &["plan", "update", "foo", "--title", "T", "--strategy", "S"][..],
            &["plan", "rm", "foo"],
            &["plan", "rm", "foo", "--force"],
        ] {
            let out = testutil::spawn_apg(argv, &wt);
            assert!(!out.status.success(), "{argv:?} must exit non-zero");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("a plan is implicit"),
                "{argv:?} must refuse with the implicit-plan message"
            );
            assert_eq!(
                store_snapshot(&apg_root),
                before,
                "{argv:?} must leave the store byte-identical"
            );
        }

        // ...and `phase rm <project> <n>` still removes that phase.
        let removed = testutil::spawn_apg(&["plan", "phase", "rm", "foo", "1"], &wt);
        assert!(
            removed.status.success(),
            "a sub-entity rm must still remove the phase: {}",
            String::from_utf8_lossy(&removed.stderr)
        );
        let records = store::load_store(&apg_root, "foo").unwrap();
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
            )),
            "the removed phase must be gone: {records:?}"
        );

        testutil::remove(&repo);
    }

    /// Unit: every plan/phase/task/planned rm refuses while the entity still
    /// has a dependent (plan-with-phases, phase-with-tasks, `done` or
    /// feedback-bearing task, creates-targeted planned node), naming the
    /// dependent plus the `--force` escape; a non-existent entity is a hard
    /// error; every refusal leaves the on-disk store byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_refusals_name_dependents_and_leave_the_store_intact() {
        let (apg_root, repo, wt) = fixture("rm-refusal");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),

                status: "started".to_string(),
            },
            // A second, permanently non-terminal task keeps the phase unlatched,
            // so the done assertion below reaches the `done` refusal rather than
            // the terminal-latch one.
            Record::Task {
                fqn: "foo/plan.phase-01.task-2".to_string(),
                title: "T2".to_string(),
                status: "started".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-2".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::ModuleCreate {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "module".to_string(),
                name: "Gateway".to_string(),
                parent: "github.com/x/y".to_string(),
            },
            Record::Contains {
                from: "github.com/x/y".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        let before = store_snapshot(&apg_root);

        // The plan-level form refuses at dispatch — a plan is implicit, never
        // removed by a verb — naming the sub-entity forms that do exist, and
        // writes nothing.
        let err = with_cwd(&wt, || cmd_plan(&av(&["rm", "foo"])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("a plan is implicit"), "{err}");
        assert!(err.contains("apg plan phase add|update|rm"), "{err}");
        assert!(err.contains("apg plan planned add|rm"), "{err}");
        assert_eq!(store_snapshot(&apg_root), before);

        // A phase with a task refuses, naming the task + --force.
        let err = plan_rm_phase_at(&apg_root, "foo", 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("foo/plan.phase-01.task-1"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(store_snapshot(&apg_root), before);

        // A done task refuses, naming the status + --force.
        plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
        let before_done = store_snapshot(&apg_root);
        let err = plan_rm_task_at(&apg_root, "foo", 1, 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("done"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(store_snapshot(&apg_root), before_done);

        // A done task with incident feedback refuses, naming the feedback.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "b".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-1".to_string(),
            to: "foo/plan.phase-01.task-1".to_string(),
        });
        write_through(&apg_root, "foo", &recs).unwrap();
        let before_fb = store_snapshot(&apg_root);
        let err = plan_rm_task_at(&apg_root, "foo", 1, 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("foo/feedback-1"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(store_snapshot(&apg_root), before_fb);

        // A creates-targeted planned node refuses, naming the task + --force.
        let err = plan_rm_planned_at(&apg_root, "foo", "github.com/x/y.Gateway", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("foo/plan.phase-01.task-1"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(store_snapshot(&apg_root), before_fb);

        // Non-existent sub-entities are hard errors, never a silent no-op, and
        // the plan-level form for an absent plan is the same implicit-plan
        // refusal — the dispatch never looks the plan up.
        let err = with_cwd(&wt, || cmd_plan(&av(&["rm", "ghost"])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("a plan is implicit"), "{err}");
        assert!(err.contains("`apg plan rm` is retired"), "{err}");
        assert!(plan_rm_phase_at(&apg_root, "foo", 9, false).is_err());
        assert!(plan_rm_task_at(&apg_root, "foo", 1, 9, false).is_err());
        assert!(plan_rm_planned_at(&apg_root, "foo", "github.com/x/y.Nope", false).is_err());
        assert_eq!(store_snapshot(&apg_root), before_fb);

        testutil::remove(&repo);
    }

    /// Unit: cascade removals leave no orphan records — no task without its
    /// phase, no edge to a removed phase/task/planned record. Feedback follows
    /// its target: a cascade deletes every `Feedback` whose `Reviews` target it
    /// removes, together with that edge — in the store's companion and in the
    /// tier mirrors (a planned node's reviewer lives in
    /// `.trans/implementation/`) — and each rm arm prints the removed count. A
    /// phase whose only dependents are Feedback is removable WITHOUT `--force`.
    /// The plan-level form refuses — a plan is implicit, removed only by its
    /// branch's merge or delete — and leaves the store byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_cascades_leave_no_orphan_records() {
        let (apg_root, repo, wt) = fixture("rm-cascade");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Gates {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),

                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::ModuleCreate {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".to_string(),
                kind: "module".to_string(),
                name: "Gateway".to_string(),
                parent: "github.com/x/y".to_string(),
            },
            Record::Contains {
                from: "github.com/x/y".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
                properties: layers::NodeProperties::default(),
            },
            // Task-level feedback: dies with the task cascade.
            Record::Feedback {
                fqn: "foo/feedback-task".to_string(),
                body: "task issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-task".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
            },
            // Phase-level feedback dies with the phase.
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "phase issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01".to_string(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        // A planned node's reviewer lands in the implementation tier mirror, not
        // the store: the planned-node cascade must sweep it there too.
        let mirror_path =
            specs::transient_feedback_path(&apg_root, "foo", layers::Layer::Implementation);
        let mirror_feedback = vec![
            Record::Feedback {
                fqn: "foo/feedback-mirror".to_string(),
                body: "planned-node issue".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-mirror".to_string(),
                to: "github.com/x/y.Gateway".to_string(),
            },
        ];
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror_path, "foo", &mirror_feedback)
            .unwrap();

        // Every rm arm reports how many feedback records its cascade deleted.
        let rm = |args: &[&str], deleted: usize| -> String {
            let out = testutil::spawn_apg(args, &wt);
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8(out.stdout).expect("utf-8 plan rm output");
            let line = format!("Deleted {deleted} feedback record(s) reviewing removed plan nodes");
            assert!(
                stdout.lines().any(|l| l.trim() == line),
                "expected `{line}` on stdout, got: {stdout}"
            );
            stdout
        };

        // The creates-targeted planned node refuses without --force; --force
        // removes it plus its parent Contains edge, and deletes the
        // implementation-tier feedback reviewing it with that Reviews edge.
        assert!(plan_rm_planned_at(&apg_root, "foo", "github.com/x/y.Gateway", false).is_err());
        rm(
            &[
                "plan",
                "planned",
                "rm",
                "foo",
                "github.com/x/y.Gateway",
                "--force",
            ],
            1,
        );
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(!recs.iter().any(
            |r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Gateway")
        ));
        assert!(
            !recs.iter().any(
                |r| matches!(r, Record::Contains { to, .. } if to == "github.com/x/y.Gateway")
            )
        );
        assert_no_orphans(&recs);
        // The emptied mirror bucket is deleted by the write funnel (an empty
        // slice detaches its nodes and removes its file), so absence is the
        // strongest form of "the feedback is gone".
        let mirror = if mirror_path.exists() {
            specs::read_jsonl(&mirror_path).unwrap()
        } else {
            Vec::new()
        };
        assert!(
            !mirror
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-mirror")),
            "tier-mirror feedback dies with its removed planned target"
        );
        assert!(
            !mirror.iter().any(
                |r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-mirror")
            ),
            "the tier-mirror Reviews edge goes with its feedback"
        );
        assert_no_orphans(&mirror);

        // The feedback-bearing task refuses without --force; --force removes the
        // task and its phase Contains edge, and deletes its Feedback with that
        // Reviews edge.
        assert!(plan_rm_task_at(&apg_root, "foo", 1, 1, false).is_err());
        rm(&["plan", "task", "rm", "foo", "1", "1", "--force"], 1);
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(
            !recs.iter().any(|r| matches!(r, Record::Task { .. })),
            "no task may survive its phase's task cascade"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-task")),
            "the task's feedback dies with its removed target"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-task")),
            "the removed feedback's Reviews edge goes with it"
        );
        assert_no_orphans(&recs);

        // A phase whose only dependents are Feedback is removable WITHOUT
        // --force: its incident edges go with it and the Feedback dies with its
        // Reviews edge.
        rm(&["plan", "phase", "rm", "foo", "1"], 1);
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"))
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "the phase's feedback dies with its removed target"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-1")),
            "the removed feedback's Reviews edge goes with it"
        );
        // A note has no store home: no store file ever carries one.
        for path in specs::plan_files(&apg_root) {
            let recs: Vec<Record> = specs::read_jsonl(&path).unwrap();
            assert!(
                !recs
                    .iter()
                    .any(|r| matches!(r, Record::Note { .. } | Record::Details { .. })),
                "a note must never be persisted: {}",
                path.display()
            );
        }
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::Gates { from, .. } if from == "foo/plan.phase-02")),
            "the phase-02 gate on the removed phase must go too"
        );
        assert_no_orphans(&recs);

        // The plan still carries phase-02, so the plan-level form refuses —
        // the plan is implicit, removed only by its branch's merge or delete —
        // with and without `--force`, leaving the store byte-identical with
        // phase-02 intact. Emptying a fully removed plan's store is the
        // sub-entity cascades' business, never a plan-level verb's.
        let phase_two_before = store_snapshot(&apg_root);
        for argv in [av(&["rm", "foo"]), av(&["rm", "foo", "--force"])] {
            let err = with_cwd(&wt, || cmd_plan(&argv)).unwrap_err().to_string();
            assert!(err.contains("a plan is implicit"), "{argv:?}: {err}");
        }
        assert_eq!(
            store_snapshot(&apg_root),
            phase_two_before,
            "a refused plan-level rm must leave the store byte-identical"
        );
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(
            recs.iter()
                .any(|r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-02")),
            "the surviving phase must stay: {recs:?}"
        );
        assert_no_orphans(&recs);

        testutil::remove(&repo);
    }

    /// Unit: an error mid-cascade leaves the original store files exactly as
    /// they were — the whole-record rewrite is atomic, never a half-deleted
    /// plan.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_error_mid_cascade_leaves_the_store_untouched() {
        let (apg_root, repo, _wt) = fixture("rm-atomic");
        write_plan(&apg_root);
        let before = store_snapshot(&apg_root);

        // Force the single write-through to fail: record a scan_meta whose
        // content-identity key does not match the live tree, so the stale gate
        // refuses the re-ingest after the whole cascade has been computed in
        // memory. The verdict input is the content key, not the raw HEAD sha, so
        // a forged sha alone would leave the scan FRESH.
        testutil::write_scan_meta_keyed(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
            Some("0000000000000000"),
        );

        let err = plan_rm_phase_at(&apg_root, "foo", 1, true).unwrap_err();
        assert!(err.to_string().contains("stale"), "{err}");
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "a mid-cascade failure must leave the plan store byte-identical"
        );

        testutil::remove(&repo);
    }

    /// Int (fixture repo/branch DB): the `apg plan phase|task|planned rm` CLI
    /// surface — a dependent-bearing phase/task refuses (non-zero, naming the
    /// dependent plus the `--force` escape), the same rm with `--force`
    /// cascades, an absent sub-entity is a hard error, and the plan-level `rm`
    /// form refuses with the implicit-plan message (no plan-remove step) while
    /// the plan-record `add` arm refuses and never recreates the store.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_rm_cli_refusal_force_and_rm_add_roundtrip() {
        let (apg_root, repo, wt) = plan_store_fixture("rm-cli");
        // The phase-add boundary is read over the still-planless store: the
        // DB-less fixture issues the tier chain (and `review:global`) alone,
        // with no `ArtifactDb` open and no plan-store bytes folded. One
        // issuance suffices — no first task add follows the phase add below.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        write_plan(&apg_root);
        let store = specs::plan_store_dir(&apg_root);
        // A second, task-less phase keeps the plan alive once phase 1 is
        // removed, so the surviving-store assertions exercise a non-empty store.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        plan_add_phase_at(&apg_root, "foo", &mut recs, "foo/plan", 2, "P2", "D2", &[]).unwrap();
        // A second, permanently non-terminal task under phase 1 keeps it
        // unlatched: the done assertion below must reach the `done` refusal, not
        // the terminal-latch one.
        recs.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "T2".to_string(),
            status: "started".to_string(),
        });
        recs.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        write_through(&apg_root, "foo", &recs).unwrap();
        // A done assertion needs a started task: seed the transition's source.
        seed_task_status(&apg_root, "foo/plan.phase-01.task-1", "started");

        // One cwd hold for the whole surface: `cmd_plan` resolves `apg/` by
        // walking up from cwd, so the DB-free path fits every command under
        // a single `CWD_LOCK` acquisition instead of one per command.
        with_cwd(&wt, || {
            // The plan-level form refuses at dispatch — the plan is implicit,
            // never removed by a verb — naming the sub-entity forms, and the
            // store is untouched.
            let err = cmd_plan(&["rm".to_string(), "foo".to_string()]).unwrap_err();
            assert!(err.to_string().contains("a plan is implicit"), "{err}");
            assert!(
                err.to_string().contains("apg plan phase add|update|rm"),
                "{err}"
            );
            assert!(store.exists());

            // A phase with a task refuses, naming the task + --force.
            let err = cmd_plan(&[
                "phase".to_string(),
                "rm".to_string(),
                "foo".to_string(),
                "1".to_string(),
            ])
            .unwrap_err();
            assert!(
                err.to_string().contains("foo/plan.phase-01.task-1"),
                "{err}"
            );
            assert!(err.to_string().contains("--force"), "{err}");

            // A done task refuses without --force, cascades with it. The phase's
            // second task is non-terminal, so the phase itself is not latched.
            plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
            let err = cmd_plan(&[
                "task".to_string(),
                "rm".to_string(),
                "foo".to_string(),
                "1".to_string(),
                "1".to_string(),
            ])
            .unwrap_err();
            assert!(err.to_string().contains("done"), "{err}");
            cmd_plan(&[
                "task".to_string(),
                "rm".to_string(),
                "foo".to_string(),
                "1".to_string(),
                "1".to_string(),
                "--force".to_string(),
            ])
            .unwrap();
            // Empty the phase for the plain phase rm below.
            cmd_plan(&[
                "task".to_string(),
                "rm".to_string(),
                "foo".to_string(),
                "1".to_string(),
                "2".to_string(),
                "--force".to_string(),
            ])
            .unwrap();
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(!recs.iter().any(|r| matches!(r, Record::Task { .. })));

            // A phase with no tasks removes without --force; the other phase
            // and its store file survive.
            cmd_plan(&[
                "phase".to_string(),
                "rm".to_string(),
                "foo".to_string(),
                "1".to_string(),
            ])
            .unwrap();
            let recs = store::load_store(&apg_root, "foo").unwrap();
            assert!(
                !recs.iter().any(|r| matches!(
                    r,
                    Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01"
                )),
                "the removed phase must be gone: {recs:?}"
            );
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-02"
                )),
                "the surviving phase must stay: {recs:?}"
            );

            // A non-existent sub-entity is a hard error — while the plan still
            // exists, so the phase lookup is what refuses. The plan-level form
            // for an absent project is the same implicit-plan refusal: the
            // dispatch never resolves a plan.
            let err = cmd_plan(&[
                "phase".to_string(),
                "rm".to_string(),
                "foo".to_string(),
                "9".to_string(),
            ])
            .unwrap_err();
            assert!(err.to_string().contains("no phase 9"), "{err}");
            let err = cmd_plan(&["rm".to_string(), "ghost".to_string()]).unwrap_err();
            assert!(err.to_string().contains("a plan is implicit"), "{err}");
            assert!(
                err.to_string().contains("`apg plan rm` is retired"),
                "{err}"
            );

            // `rm foo --force` refuses like every plan-level rm and leaves the
            // surviving phase's store untouched...
            let before = store_snapshot(&apg_root);
            let err = cmd_plan(&["rm".to_string(), "foo".to_string(), "--force".to_string()])
                .unwrap_err();
            assert!(err.to_string().contains("a plan is implicit"), "{err}");
            assert_eq!(
                store_snapshot(&apg_root),
                before,
                "a refused plan-level rm must leave the store byte-identical"
            );

            // ...and the plan-record `add` arm never recreates it: the plan is
            // implicit, so the only way back is a sub-entity arm.
            let err = cmd_plan(&["add".to_string(), "foo".to_string()]).unwrap_err();
            assert!(err.to_string().contains("a plan is implicit"), "{err}");
            assert!(
                store_snapshot(&apg_root) == before,
                "a refused plan-record add must not touch the store"
            );
        });

        testutil::remove(&repo);
    }

    /// E2E, top-level dispatch: the grouped `apg plan phase|task update`
    /// preservation — a phase title/deliverable update keeps its task `Contains`
    /// edges and replaces `Gates` with set-semantics (cycle-refusing); a task
    /// update keeps `status` + incident `Reviews` and re-validates its stored
    /// assignment and operation edges; `planned update` is retired by name.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_plan_update_preservation_through_dispatch() {
        let (apg_root, repo, wt) = fixture("dispatch-update");
        author_component(&apg_root, "implementer");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D1".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D3".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-04".into(),
                number: 4,
                title: "P4".into(),
                deliverable: "D4".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),

                status: "done".into(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: "foo/plan.phase-01.task-1".into(),
                to: IMPLEMENTS.into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            // phase-01's outgoing gates; phase-03 gates into phase-01.
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-04".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "task issue".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::PlannedNode {
                fqn: "/todo/app.ts".into(),
                kind: "file".into(),
                name: "app.ts".into(),
                parent: "github.com/x/y".into(),
            },
            Record::Contains {
                from: "github.com/x/y".into(),
                to: "/todo/app.ts".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Reviews {
                from: "foo/feedback-2".into(),
                to: "/todo/app.ts".into(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let task_contains = |recs: &[Record]| {
            recs.iter().any(|r| {
                matches!(
                    r,
                    Record::Contains { from, to, .. }
                        if from == "foo/plan.phase-01" && to == "foo/plan.phase-01.task-1"
                )
            })
        };

        // One cwd hold for the whole surface: `cmd_plan` resolves `apg/` by
        // walking up from cwd, so every command fits under a single
        // `CWD_LOCK` acquisition instead of one per call. The test's own work
        // is sub-second; it was the seven separate re-queues on the
        // process-wide lock that pushed it past libtest's 60s warning.
        with_cwd(&wt, || {
            // A title/deliverable-only phase update: the task Contains edge and
            // every outgoing gate edge survive.
            cmd_plan(&av(&[
                "phase",
                "update",
                "foo",
                "1",
                "--title",
                "P1b",
                "--deliverable",
                "D1b",
            ]))
            .unwrap();
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::PlanPhase { fqn, title, deliverable, .. }
                        if fqn == "foo/plan.phase-01" && title == "P1b" && deliverable == "D1b"
                )),
                "phase title/deliverable updated in place"
            );
            assert!(
                task_contains(&recs),
                "task Contains survives a phase update"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-02"
            )));
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-01" && to == "foo/plan.phase-04"
            )));

            // `--prereq` replaces only phase-01's OWN outgoing gate set; the
            // task Contains and the incoming gate survive.
            cmd_plan(&av(&["phase", "update", "foo", "1", "--prereq", "2"])).unwrap();
            let recs = load_plan(&apg_root, "foo").unwrap();
            let gates: Vec<&str> = recs
                .iter()
                .filter_map(|r| match r {
                    Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                gates,
                vec!["foo/plan.phase-02"],
                "the passed --prereq replaces phase-01's outgoing gate set"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-03" && to == "foo/plan.phase-01"
            )));
            assert!(task_contains(&recs));

            // A cycle-forming gate is refused before any write (phase-02 gating
            // phase-01 closes the phase-01 → phase-02 → phase-01 loop).
            let before = store_snapshot(&apg_root);
            let err = cmd_plan(&av(&["phase", "update", "foo", "2", "--prereq", "1"])).unwrap_err();
            assert!(
                err.to_string().to_lowercase().contains("cycle")
                    || err.to_string().to_lowercase().contains("gate"),
                "{err}"
            );
            assert_eq!(store_snapshot(&apg_root), before);

            // A task update (title only) keeps status: done and the Reviews edge.
            cmd_plan(&av(&["task", "update", "foo", "1", "1", "--title", "T2"])).unwrap();
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::Task { fqn, title, status, .. }
                        if fqn == "foo/plan.phase-01.task-1" && title == "T2" && status == "done"
                )),
                "the done status survives a task update"
            );
            assert!(recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )));

            // Re-validation: a `--target` with no renames/moves operation edge and a
            // creates-over-real-code are both refused before any write.
            let before = store_snapshot(&apg_root);
            let err = cmd_plan(&av(&[
                "task",
                "update",
                "foo",
                "1",
                "1",
                "--target",
                "github.com/x/y.Store",
            ]))
            .unwrap_err();
            assert!(!err.to_string().is_empty(), "{err}");
            let err = cmd_plan(&av(&[
                "task",
                "update",
                "foo",
                "1",
                "1",
                "--struct-create",
                "github.com/x/y.Store",
            ]))
            .unwrap_err();
            assert!(!err.to_string().is_empty(), "{err}");
            assert_eq!(store_snapshot(&apg_root), before);

            // `planned update` is retired by name: the grouped surface carries
            // only `planned add|rm`, so a planned node is revised by removing
            // and re-declaring it — the refusal leaves the store untouched.
            let err = cmd_plan(&av(&[
                "planned",
                "update",
                "foo",
                "/todo/app.ts",
                "--kind",
                "function",
                "--name",
                "app2.ts",
                "--parent",
                "github.com/x/y.Store",
            ]))
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("`apg plan planned update` is retired"),
                "{err}"
            );
            assert_eq!(
                store_snapshot(&apg_root),
                before,
                "a retired planned update must leave the store byte-identical"
            );
        });

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_plan_rm_refusal_and_force_cascade_through_dispatch() {
        let (apg_root, repo, wt) = plan_store_fixture("dispatch-rm");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T".into(),
                status: "started".into(),
            },
            // A second, permanently non-terminal task keeps phase 1 unlatched:
            // the done assertion below must reach the `done` refusal, not the
            // terminal-latch one.
            Record::Task {
                fqn: "foo/plan.phase-01.task-2".into(),
                title: "T2".into(),
                status: "started".into(),
            },
            Record::ModuleCreate {
                from: "foo/plan.phase-01.task-1".into(),
                to: "github.com/x/y.Gateway".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-2".into(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/y.Gateway".into(),
                kind: "module".into(),
                name: "Gateway".into(),
                parent: "github.com/x/y".into(),
            },
            Record::Contains {
                from: "github.com/x/y".into(),
                to: "github.com/x/y.Gateway".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();
        let before = store_snapshot(&apg_root);

        // The two forced cascades drive the real CLI so the printed
        // deleted-feedback count is captured (`persist_rm` prints to stdout;
        // the in-process `plan_rm_*_at` helpers only return `Result<()>`).
        let cascade = |args: &[&str]| -> std::process::Output {
            let out = testutil::ApgCommand::new(args).cwd(&wt).output();
            assert!(
                out.status.success(),
                "apg {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // One cwd hold for the whole surface: `cmd_plan` resolves `apg/` by
        // walking up from cwd, so the DB-free path fits every command under
        // a single `CWD_LOCK` acquisition instead of one per command.
        with_cwd(&wt, || {
            // The plan-level form refuses at dispatch — a plan is implicit,
            // never removed by a verb — naming the sub-entity forms, and
            // writes nothing.
            let err = cmd_plan(&av(&["rm", "foo"])).unwrap_err();
            assert!(err.to_string().contains("a plan is implicit"), "{err}");
            assert!(
                err.to_string().contains("apg plan phase add|update|rm"),
                "{err}"
            );
            assert_eq!(store_snapshot(&apg_root), before);

            // A phase with a task refuses, naming the task + --force.
            let err = cmd_plan(&av(&["phase", "rm", "foo", "1"])).unwrap_err();
            assert!(
                err.to_string().contains("foo/plan.phase-01.task-1"),
                "{err}"
            );
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(store_snapshot(&apg_root), before);

            // A `done` task refuses, naming the status + --force.
            plan_done_at(&apg_root, "foo", "foo/plan.phase-01.task-1").unwrap();
            let done_before = store_snapshot(&apg_root);
            let err = cmd_plan(&av(&["task", "rm", "foo", "1", "1"])).unwrap_err();
            assert!(err.to_string().contains("done"), "{err}");
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(store_snapshot(&apg_root), done_before);

            // A done task with incident Feedback refuses, naming the feedback.
            let mut recs = load_plan(&apg_root, "foo").unwrap();
            recs.push(Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            });
            recs.push(Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-01.task-1".into(),
            });
            write_through(&apg_root, "foo", &recs).unwrap();
            let fb_before = store_snapshot(&apg_root);
            let err = cmd_plan(&av(&["task", "rm", "foo", "1", "1"])).unwrap_err();
            assert!(err.to_string().contains("foo/feedback-1"), "{err}");
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(store_snapshot(&apg_root), fb_before);

            // A creates-targeted planned node refuses, naming the task + --force.
            let err =
                cmd_plan(&av(&["planned", "rm", "foo", "github.com/x/y.Gateway"])).unwrap_err();
            assert!(
                err.to_string().contains("foo/plan.phase-01.task-1"),
                "{err}"
            );
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(store_snapshot(&apg_root), fb_before);

            // The forced planned cascade removes the node + its parent Contains.
            cmd_plan(&av(&[
                "planned",
                "rm",
                "foo",
                "github.com/x/y.Gateway",
                "--force",
            ]))
            .unwrap();
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(
                !recs.iter().any(|r| matches!(r, Record::PlannedNode { .. })),
                "the planned node is gone"
            );
            assert_no_orphans(&recs);

            // The forced task cascade removes the task AND the feedback
            // reviewing it, together with that Reviews edge — the removal
            // reports the one deleted item.
            let out = cascade(&["plan", "task", "rm", "foo", "1", "1", "--force"]);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end(),
                "Deleted 1 feedback record(s) reviewing removed plan nodes",
                "the task cascade must report its one deleted feedback item"
            );
            // Empty the phase: the second, non-terminal task goes the same way.
            cascade(&["plan", "task", "rm", "foo", "1", "2", "--force"]);
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(!recs.iter().any(|r| matches!(r, Record::Task { .. })));
            assert!(
                !recs
                    .iter()
                    .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
                "the feedback reviewing the removed task is deleted, not retained"
            );
            assert!(
                !recs
                    .iter()
                    .any(|r| matches!(r, Record::Reviews { from, .. } if from == "foo/feedback-1")),
                "the deleted feedback's Reviews edge goes with it"
            );
            assert_no_orphans(&recs);

            // The phase now has no tasks: a plain (no --force) rm removes it,
            // and the surviving phase keeps the plan alive.
            cmd_plan(&av(&["phase", "rm", "foo", "1"])).unwrap();
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(
                !recs.iter().any(
                    |r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-01")
                ),
                "the removed phase must be gone: {recs:?}"
            );
            assert!(
                recs.iter().any(
                    |r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-02")
                ),
                "the surviving phase must stay: {recs:?}"
            );

            // `rm foo --force` refuses like every plan-level rm: the plan is
            // implicit and dies with its branch, so the surviving phase's store
            // stays byte-identical — no plan-level cascade exists to empty it.
            let surviving = store_snapshot(&apg_root);
            let err = cmd_plan(&av(&["rm", "foo", "--force"])).unwrap_err();
            assert!(err.to_string().contains("a plan is implicit"), "{err}");
            assert_eq!(
                store_snapshot(&apg_root),
                surviving,
                "a refused plan-level rm must leave the store byte-identical"
            );
            let recs = load_plan(&apg_root, "foo").unwrap();
            assert!(
                recs.iter().any(
                    |r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == "foo/plan.phase-02")
                ),
                "the surviving phase must stay: {recs:?}"
            );
            assert_no_orphans(&recs);
        });

        testutil::remove(&repo);
    }

    /// E2E, top-level dispatch: a mid-cascade failure during a forced `apg plan
    /// phase rm <project> <n> --force` leaves the on-disk store byte-identical —
    /// the whole-record rewrite is atomic, never a half-deleted plan.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn strict_plan_rm_mid_cascade_error_leaves_store_intact_through_dispatch() {
        let (apg_root, repo, wt) = fixture("dispatch-rm-atomic");
        write_plan(&apg_root);
        let before = store_snapshot(&apg_root);

        // Force the single write-through to fail: record a scan_meta whose
        // content-identity key does not match the live tree, so the stale gate
        // refuses the re-ingest after the whole cascade has been computed in
        // memory. The verdict input is the content key, not the raw HEAD sha, so
        // a forged sha alone would leave the scan FRESH.
        testutil::write_scan_meta_keyed(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
            Some("0000000000000000"),
        );

        let err = with_cwd(&wt, || {
            cmd_plan(&av(&["phase", "rm", "foo", "1", "--force"])).unwrap_err()
        });
        assert!(err.to_string().contains("stale"), "{err}");
        assert_eq!(
            store_snapshot(&apg_root),
            before,
            "a mid-cascade failure must leave the plan store byte-identical"
        );

        testutil::remove(&repo);
    }

    /// E2E: on the MAIN checkout — with the invoked project
    /// absent from main's own `.trans/plans` store — every live grouped
    /// mutating plan verb refuses with the project-context refusal, never
    /// `no plan for project`, because the dispatcher guards BEFORE any verb
    /// core loads the store; the retired plan-level spellings refuse earlier, by
    /// name, naming the grouped surface. The controls prove the guard is not a
    /// blanket refusal: `render` of a plan seeded in main's own store is a legal
    /// read (exit 0), and a real project worktree runs a mutating verb happily.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn plan_mutations_refuse_context_before_store_resolution_on_main() {
        let repo = Repo::new("plan-guard-main");
        let ghost_task = "ghost/plan.phase-01.task-1";
        // The main checkout carries no plan store; the refusal below must not
        // be an absent store.
        assert!(!specs::plan_store_dir(&repo.apg_root()).exists());

        // The retired plan-level spellings refuse by name at dispatch, before
        // any project-context guard or store resolution — a plan is implicit.
        for argv in [
            vec!["plan", "add", "ghost"],
            vec!["plan", "update", "ghost", "--title", "T"],
            vec!["plan", "rm", "ghost"],
            vec!["plan", "start", "ghost", ghost_task],
            vec!["plan", "cancel", "ghost", ghost_task],
            vec!["plan", "done", "ghost", ghost_task],
            vec!["plan", "note", "ghost", ghost_task, "--body", "why"],
        ] {
            let out = testutil::spawn_apg(&argv, &repo.root);
            assert!(!out.status.success(), "{argv:?} must refuse on main");
            let msg = String::from_utf8_lossy(&out.stderr);
            assert!(msg.contains("is retired"), "{argv:?}: {msg}");
            assert!(msg.contains("a plan is implicit"), "{argv:?}: {msg}");
            assert!(
                msg.contains("apg plan phase add|update|rm"),
                "{argv:?} must name the grouped surface: {msg}"
            );
            assert!(
                !msg.contains("mutation refused"),
                "{argv:?} must refuse the spelling, never the context: {msg}"
            );
            assert!(
                !msg.contains("no plan for project"),
                "{argv:?} must refuse the spelling, never an absent store: {msg}"
            );
        }

        // Every live grouped mutating verb refuses the missing project context
        // before any verb core resolves the store.
        for argv in [
            vec!["plan", "phase", "add", "ghost", "1", "--title", "T"],
            vec!["plan", "phase", "update", "ghost", "1", "--title", "T"],
            vec!["plan", "phase", "rm", "ghost", "1"],
            vec!["plan", "task", "add", "ghost", "1", "1", "--title", "T"],
            vec!["plan", "task", "update", "ghost", "1", "1", "--title", "T"],
            vec!["plan", "task", "rm", "ghost", "1", "1"],
            vec!["plan", "task", "status", "ghost", ghost_task, "started"],
            vec!["plan", "planned", "add", "ghost", "file", "/todo/new.ts"],
            vec!["plan", "planned", "rm", "ghost", "/todo/new.ts"],
        ] {
            let out = testutil::spawn_apg(&argv, &repo.root);
            assert!(!out.status.success(), "{argv:?} must refuse on main");
            let msg = String::from_utf8_lossy(&out.stderr);
            // The CLI prefixes `apg: `; the message itself begins with the
            // unified refusal prefix.
            let refusal = msg.strip_prefix("apg: ").unwrap_or(&msg);
            assert!(
                refusal.starts_with("mutation refused — "),
                "{argv:?}: {msg}"
            );
            assert!(msg.contains("branch `main`"), "{argv:?}: {msg}");
            assert!(msg.contains("apg project start"), "{argv:?}: {msg}");
            assert!(
                !msg.contains("no plan for project"),
                "{argv:?} must refuse context, never an absent store: {msg}"
            );
        }

        // A read is never a mutation place: `render` from the default checkout
        // reads the NAMED project's worktree store, unguarded.
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let wt_apg = wt.join(specs::LAYOUT);
        // The phase-add boundary reads the tier chain: issue the seam over the
        // still-planless (and DB-less) store, so no plan-name arm opens an
        // absent `db.lbug`; the write_plan seed below moves no tier name.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        write_plan(&wt_apg);
        let rendered = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &repo.root);
        assert!(
            rendered.status.success(),
            "render must stay legal on main: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        assert!(
            String::from_utf8_lossy(&rendered.stdout).contains("# Plan — foo"),
            "render must print the named project's plan"
        );
        assert!(
            !specs::plan_store_dir(&repo.apg_root()).exists(),
            "a plan read must never create the main checkout's store"
        );

        // The same verb the main checkout refuses runs happily inside a real
        // project worktree (the guard admits the project context). The plan is
        // implicit, so the mutating verb authors a phase, not a plan record.
        let added = testutil::spawn_apg(
            &[
                "plan",
                "phase",
                "add",
                "foo",
                "2",
                "--title",
                "W",
                "--deliverable",
                "D",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "a mutating verb must run inside the project worktree: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&added.stderr).contains("mutation refused"),
            "the worktree context must not be refused"
        );
        assert!(
            specs::plan_store_dir(&wt_apg).exists(),
            "the worktree store must hold the created phase"
        );

        testutil::remove(&repo);
    }

    /// E2E: `apg plan render <project> --out -` from the default checkout reads
    /// the NAMED project's worktree store and prints its content — the phase
    /// table row (with the derived `Status` cell and the `Review`/`Stage`
    /// columns), the phase heading and its derived completion/review markers,
    /// the phase section's `review:`/`stage:` lines and the grouped task line.
    /// The `Review` cell and `review:` line carry the first eight characters of
    /// the phase's issued `review:implementation-phase-1` stamp sha. The
    /// fixture's stored phase `status` is NOT `done`: the rendered status,
    /// `(complete)` marker and `implementation review` stage are all derived
    /// from the non-empty task set of terminal tasks, that issued stamp
    /// evidence and zero open Feedback. `main` itself
    /// carries no plan store; no `mutation refused` text.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/process); run via cargo test-e2e"]
    fn plan_render_on_main_prints_the_named_project_store_content() {
        let repo = Repo::new("plan-render-main");
        let _wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let records = green_reviewed(&[
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "the read".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "Read the store".to_string(),

                status: "done".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
            },
        ]);
        let wt_apg = repo.project_apg_root("foo");
        write_plan_jsonl(&wt_apg, "foo", &records).unwrap();
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&wt_apg).unwrap();
        let short: String = stamps
            .get(&1)
            .expect("the seed must issue phase 1's implementation-phase stamp")
            .chars()
            .take(8)
            .collect();
        assert!(
            !specs::plan_store_dir(&repo.apg_root()).exists(),
            "main itself carries no plan store"
        );

        let out = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &repo.root);
        assert!(
            out.status.success(),
            "render must read the named project's store from main: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("mutation refused"), "{stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        for needle in [
            "# Plan — foo".to_string(),
            format!("| 1 | done | {short} | implementation review | the read |  |"),
            "## Phase 1 (complete) [green]".to_string(),
            format!("review: {short}"),
            "stage: implementation review — 1/1 tasks done, 0 outstanding feedback".to_string(),
            "- [x] `foo/plan.phase-01.task-1` — Read the store".to_string(),
            "  - module modify `github.com/x/y`".to_string(),
        ] {
            assert!(
                stdout.contains(&needle),
                "the named project's store content must render (`{needle}`):\n{stdout}"
            );
        }
        // The render derives the status over the terminal task and the issued
        // stamp evidence; the stored phase carries neither.
        let stored = load_plan(&repo.apg_root(), "foo").unwrap();
        let status = stored
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase { fqn, status, .. } if fqn == "foo/plan.phase-01" => {
                    Some(status.as_str())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            status, "pending",
            "the render must derive the status, never read a stored `done`"
        );

        testutil::remove(&repo);
    }

    /// E2E, phase-4: `apg plan render` projects the phase's
    /// `review:implementation-phase-<n>` stamp evidence and derived stage
    /// position into the phase table's `Review`/`Stage` columns and the phase
    /// section's `review:`/`stage:` lines. The review column reads the stamp
    /// sha's first eight characters, and the stage position is derived from the
    /// stamp's presence plus the done/total task count — a stamped phase with
    /// mixed task statuses is `implement`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/process); run via cargo test-e2e"]
    fn plan_render_prints_review_and_stage_columns_and_lines() {
        let repo = Repo::new("plan-render-review-stage");
        let _wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let records = green_reviewed(&[
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "the feature".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "Done task".to_string(),
                status: "done".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-2".to_string(),
                title: "Pending task".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-2".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ]);
        let wt_apg = repo.project_apg_root("foo");
        write_plan_jsonl(&wt_apg, "foo", &records).unwrap();
        let stamps = apg::artifacts::stamp::gate::implementation_phase_stamps(&wt_apg).unwrap();
        let short: String = stamps
            .get(&1)
            .expect("the seed must issue phase 1's implementation-phase stamp")
            .chars()
            .take(8)
            .collect();

        let out = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &repo.root);
        assert!(
            out.status.success(),
            "render must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        for needle in [
            "| Phase | Status | Review | Stage | Deliverable | Prereq |".to_string(),
            format!("| 1 | pending | {short} | implement | the feature |  |"),
            "## Phase 1 [green]".to_string(),
            format!("review: {short}"),
            "stage: implement — 1/2 tasks done, 0 outstanding feedback".to_string(),
        ] {
            assert!(
                stdout.contains(&needle),
                "render must carry the review/stage projection (`{needle}`):\n{stdout}"
            );
        }

        testutil::remove(&repo);
    }

    /// E2E, phase-3: `apg plan render` orders the phase sections (and the phase
    /// table) and each phase's task list numerically — never by the plan
    /// store's record order and never by FQN string order — so `Phase 10`
    /// follows `Phase 9` and `task-10` follows `task-9`, not `Phase 1`/
    /// `task-1`. Twelve phases with twelve tasks each are seeded in a
    /// deliberately scrambled order, pinning the ≥10-index case end to end
    /// through the real candidate binary; an in-place metadata update (one
    /// phase's title+deliverable and one task's title rewritten in the store)
    /// leaves every position unchanged, because an update is a metadata change
    /// and never a reorder.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/process); run via cargo test-e2e"]
    fn plan_render_orders_phases_and_tasks_numerically_past_index_ten() {
        /// The phase numbers in seed order — a permutation of `1..=12` whose
        /// store order is neither numeric nor FQN-lexicographic.
        const PHASE_SEED: [u32; 12] = [12, 3, 1, 10, 2, 11, 5, 9, 4, 8, 6, 7];
        /// The task indices in seed order within each phase — likewise a
        /// permutation of `1..=12`, so only numeric ordering can produce the
        /// rendered sequence.
        const TASK_SEED: [u32; 12] = [10, 2, 1, 9, 12, 3, 11, 4, 8, 5, 7, 6];

        let repo = Repo::new("plan-render-numeric-order");
        let _wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let mut records = Vec::new();
        for n in PHASE_SEED {
            let phase = format!("foo/plan.phase-{n:02}");
            records.push(Record::PlanPhase {
                fqn: phase.clone(),
                number: n,
                title: format!("P{n} phase"),
                deliverable: format!("Phase {n} deliverable"),
                status: "pending".to_string(),
                completion: None,
            });
            for k in TASK_SEED {
                let task = format!("foo/plan.phase-{n:02}.task-{k}");
                records.push(Record::Task {
                    fqn: task.clone(),
                    title: format!("P{n} task {k}"),
                    status: "pending".to_string(),
                });
                records.push(Record::Contains {
                    from: phase.clone(),
                    to: task,
                    properties: layers::NodeProperties::default(),
                });
            }
        }
        store::save_store(&repo.apg_root(), "foo", &records).unwrap();

        let render = || {
            let out = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &repo.root);
            assert!(
                out.status.success(),
                "render must succeed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        // The `## Phase <n> [unreviewed]` section headings' numeric order, by
        // their position in the document.
        let phase_order = |stdout: &str| -> Vec<u32> {
            let mut positioned: Vec<(usize, u32)> = (1..=12u32)
                .map(|n| {
                    let needle = format!("## Phase {n} [unreviewed]");
                    let at = stdout.find(needle.as_str()).unwrap_or_else(|| {
                        panic!("render must carry the `{needle}` section:\n{stdout}")
                    });
                    (at, n)
                })
                .collect();
            positioned.sort_unstable_by_key(|(at, _)| *at);
            positioned.into_iter().map(|(_, n)| n).collect()
        };
        // The phase table's first column, in row order.
        let table_phase_order = |stdout: &str| -> Vec<String> {
            stdout
                .lines()
                .filter(|l| l.starts_with("| "))
                .skip(1)
                .filter_map(|l| l.split('|').nth(1))
                .map(|cell| cell.trim().to_string())
                .collect()
        };
        // Every rendered task line's FQN, in document order.
        let task_fqns = |stdout: &str| -> Vec<String> {
            stdout
                .lines()
                .filter_map(|l| l.strip_prefix("- [ ] `"))
                .filter_map(|rest| rest.split('`').next().map(str::to_string))
                .collect()
        };

        let expected_phases: Vec<u32> = (1..=12u32).collect();
        let expected_table: Vec<String> = expected_phases.iter().map(u32::to_string).collect();
        let expected_tasks: Vec<String> = (1..=12u32)
            .flat_map(|n| (1..=12u32).map(move |k| format!("foo/plan.phase-{n:02}.task-{k}")))
            .collect();

        let first = render();
        assert_eq!(
            phase_order(&first),
            expected_phases,
            "phase sections must follow numeric order (Phase 10 after Phase 9):\n{first}"
        );
        assert_eq!(
            table_phase_order(&first),
            expected_table,
            "the phase table must follow numeric order too:\n{first}"
        );
        assert_eq!(
            task_fqns(&first),
            expected_tasks,
            "each phase's tasks must follow numeric order (task-10 after task-9):\n{first}"
        );

        // An in-place metadata update — never a reorder.
        for r in &mut records {
            match r {
                Record::PlanPhase {
                    fqn,
                    title,
                    deliverable,
                    ..
                } if fqn.as_str() == "foo/plan.phase-03" => {
                    *title = "P3 phase (updated)".to_string();
                    *deliverable = "Phase 3 deliverable (updated)".to_string();
                }
                Record::Task { fqn, title, .. } if fqn.as_str() == "foo/plan.phase-03.task-3" => {
                    *title = "P3 task 3 (updated)".to_string();
                }
                _ => {}
            }
        }
        store::save_store(&repo.apg_root(), "foo", &records).unwrap();

        let after = render();
        assert_eq!(
            phase_order(&after),
            expected_phases,
            "an in-place update must never reorder the phase sections:\n{after}"
        );
        assert_eq!(
            table_phase_order(&after),
            expected_table,
            "an in-place update must never reorder the phase table:\n{after}"
        );
        assert_eq!(
            task_fqns(&after),
            expected_tasks,
            "an in-place update must never reorder a phase's tasks:\n{after}"
        );
        for needle in [
            "| 3 | pending | none | plan | Phase 3 deliverable (updated) |  |",
            "- [ ] `foo/plan.phase-03.task-3` — P3 task 3 (updated)",
        ] {
            assert!(
                after.contains(needle),
                "the updated metadata must render in place (`{needle}`):\n{after}"
            );
        }

        testutil::remove(&repo);
    }

    /// E2E, half (a): `apg plan verify <project>` from the default checkout is a
    /// NAMED-project read — the wrapper resolves the project's worktree root,
    /// so a registered project whose store holds no phase refuses through the
    /// store's `no plan` message (never a membership refusal), while an
    /// unregistered name refuses through the registry naming `apg project
    /// start`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn plan_verify_on_main_refuses_via_membership_not_missing_plan() {
        let repo = Repo::new("plan-verify-main");
        let _wt = repo.start_project("ghost");
        register_project(&repo, "ghost");

        // An unregistered name refuses through the registry.
        let out = testutil::spawn_apg(&["plan", "verify", "other"], &repo.root);
        assert!(
            !out.status.success(),
            "verify must refuse an unknown project"
        );
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(msg.contains("project `other` is not registered"), "{msg}");
        assert!(msg.contains("apg project start other"), "{msg}");

        // A registered project with an empty store is a read of THAT store: it
        // refuses with the store's `no plan` message, not a membership refusal.
        let out = testutil::spawn_apg(&["plan", "verify", "ghost"], &repo.root);
        assert!(!out.status.success(), "verify must refuse an empty store");
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(msg.contains("no plan for project `ghost`"), "{msg}");
        assert!(
            msg.contains(
                &specs::plan_store_dir(&repo.project_apg_root("ghost"))
                    .display()
                    .to_string()
            ),
            "the refusal must name the worktree's store: {msg}"
        );
        assert!(!msg.contains("mutation refused"), "{msg}");
        assert!(
            !specs::plan_store_dir(&repo.apg_root()).exists(),
            "main itself carries no plan store"
        );

        testutil::remove(&repo);
    }

    /// E2E, half (b): the merge half needs no second green
    /// round-trip (project_cmd's e2e owns the happy path and the merge-strength
    /// refusal). The non-duplicating proof is a merge refused by the plan-store
    /// blocker class: an open Feedback in the WORKTREE's plan store makes
    /// `apg project merge` refuse at the verify gate naming the item, leaving
    /// the main checkout, worktree and project branch untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/db.lbug/git/merge); run via cargo test-e2e"]
    fn merge_refuses_unresolved_plan_feedback_and_leaves_everything_untouched() {
        let (apg_root, repo, wt) = fixture("merge-feedback");

        // An OPEN feedback reviewing the plan's structural identity — the
        // transient store files are the gate's source of truth. Written through
        // the store so the branch DB's authored/transient digest agrees with
        // the tree (a bare JSONL write would read as a stale branch graph).
        let mut records = bare_plan();
        records.push(Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "open".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        records.push(Record::Reviews {
            from: "foo/feedback-1".to_string(),
            to: "foo/plan".to_string(),
        });
        write_plan_jsonl(&apg_root, "foo", &records).unwrap();

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        // The rebuild must never run: the verify gate refuses first.
        let rebuild = |_: &Path| -> anyhow::Result<()> {
            panic!("the verify gate must refuse before the main rebuild")
        };
        let err = apg::project_cmd::project_merge_at(&repo.apg_root(), "foo", Some(&rebuild))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unresolved review feedback"), "{msg}");
        assert!(msg.contains("foo/feedback-1"), "{msg}");

        assert_eq!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            main_tip_before,
            "a verify refusal must not move the main checkout"
        );
        assert!(
            repo.is_clean(),
            "a verify refusal must leave the main checkout untouched"
        );
        assert!(
            wt.is_dir(),
            "a verify refusal must leave the worktree in place"
        );
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "a verify refusal must leave the worktree registered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "a verify refusal must leave the project branch in place"
        );

        testutil::remove(&repo);
    }

    /// E2E: `apg project merge` inherits the status-only feedback gate through
    /// `plan_verify_at` (the merge's sync step is a no-op on a branch that
    /// already contains the default tip, then the verify gate runs). A Feedback
    /// item resolved before its reviewed plan definition moved is terminal:
    /// merge no longer refuses it, passes the verify gate and merge-strength
    /// validation, lands the branch, and reaches the injected panicking rebuild
    /// — which proves the verify gate judges derived status only. The panicking
    /// rebuild is caught and the merge unlanded, leaving the default branch,
    /// the project worktree and the project branch exactly as they were. (The
    /// test keeps its historical name for continuity; the resolved item is no
    /// longer the merge's blocker.)
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/db.lbug/git/merge); run via cargo test-e2e"]
    fn merge_refuses_a_resolve_behind_the_moved_target_and_leaves_everything_untouched() {
        let repo = Repo::new("plan-merge-feedback-sha");
        // The merge's linked backlog item (`doing`, mergeable kind) and the
        // default kind definitions, committed on main before the branch is cut.
        apg::backlog::types::seed_default_types(&repo.root).unwrap();
        let backlog = repo.apg_root().join("backlog");
        std::fs::create_dir_all(&backlog).unwrap();
        std::fs::write(
            backlog.join("foo.md"),
            "---\nstate: doing\nrank: 10\nkind: feature\n---\nfoo body\n",
        )
        .unwrap();
        repo.commit_all("seed backlog item foo");
        let wt = repo.start_project("foo");
        register_project(&repo, "foo");
        db_at(&wt);
        // One committed branch change-set beyond the default branch, so the
        // merge has something to land; re-anchor the branch scan to its new
        // HEAD so the verify gate's freshness check passes.
        std::fs::write(wt.join("branch-note.txt"), "branch change\n").unwrap();
        wt_commit_paths(&wt, &["branch-note.txt"], "branch work");
        let apg_root = wt.join(specs::LAYOUT);
        testutil::write_scan_meta(&apg_root, Some(&wt_head(&wt)), true, "2026-09-07T00:00:00Z");

        let target = "foo/plan.phase-01";
        let item = "foo/feedback-1";
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // File the item open, then resolve it against the target's current
        // content — the resolve event records that content sha as trusted.
        let p = apg::artifacts::parse_args(&[
            target.to_string(),
            "--body".to_string(),
            "rework the phase".to_string(),
        ]);
        apg::review_cmd::apply_review_add(&apg_root, &p).unwrap();
        apg::review_cmd::set_feedback_at(&apg_root, item, "foo", "resolved", None).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a resolve at the target's current content sha must pass"
        );

        // Move the reviewed definition through the store's own update helper,
        // then restore the stamps it staled and re-issue the phase's
        // `review:implementation-phase-1` stamp, so every other gate is green
        // and the status-only feedback gate is the only subject.
        let mut records = load_plan(&apg_root, "foo").unwrap();
        plan_update_phase_at(
            "foo",
            &mut records,
            1,
            Some("P1 (renamed after the resolve)"),
            None,
            None,
        )
        .unwrap();
        write_through(&apg_root, "foo", &records).unwrap();
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a resolved item is terminal after its reviewed phase definition moved — the verify gate judges derived status only"
        );

        // The pre-merge state the unlanded merge must preserve in full.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let branch_tip_before = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap()
            .id();
        // The injected rebuild panics: the merge passes the verify gate and
        // every later precondition, lands the change-set, and reaches this
        // rebuild. The panic is caught and the landing rolled back.
        let rebuild = |_: &Path| -> anyhow::Result<()> { panic!("injected main rebuild panic") };
        let err = apg::project_cmd::project_merge_at(&repo.apg_root(), "foo", Some(&rebuild))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            !msg.contains("unresolved review feedback"),
            "the resolved item must not block the merge: {msg}"
        );
        assert!(
            msg.contains("the merge is unlanded"),
            "the merge must reach the injected panicking rebuild and be rolled back: {msg}"
        );
        assert!(
            msg.contains("main rebuild panicked: injected main rebuild panic"),
            "the injected rebuild panic must be the refusal's subject: {msg}"
        );

        assert_eq!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            main_tip_before,
            "the unlanded merge must not move the default branch"
        );
        assert_eq!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .unwrap()
                .get()
                .peel_to_commit()
                .unwrap()
                .id(),
            branch_tip_before,
            "the unlanded merge must not move the project branch"
        );
        assert!(
            repo.is_clean(),
            "the rollback must leave the main checkout untouched"
        );
        assert!(
            wt.is_dir(),
            "the unlanded merge must leave the worktree in place"
        );
        assert!(
            apg::git::checkout_clean(&wt),
            "the unlanded merge must leave the worktree clean"
        );
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the unlanded merge must leave the worktree registered"
        );

        testutil::remove(&repo);
    }

    /// E2E: the verify gate's planned-node realization verdict across a
    /// SEPARATE, non-root cargo package.
    ///
    /// Fixture (agentfrontend-shaped): root crate `rootcrate` plus a nested
    /// non-root package at `src/agentlib` whose cargo `[package] name` is
    /// `agentfrontend`. The Rust frontend renders that package's declaration at
    /// the crate-prefixed identity `rust.agentfrontend.collect_definitions`
    /// (the cargo PACKAGE name, not the directory) — the identity the branch
    /// graph carries once the code lands.
    ///
    /// The planned Function is authored at the LANGUAGE-AGNOSTIC identity
    /// (`agentfrontend.collect_definitions`, no root) BEFORE its code exists:
    /// `apg plan planned add …` refuses an FQN that already resolves to real
    /// scanned code, so the plan records must predate the declaration. The
    /// pre-code scan records the placeholders; landing the separate crate's
    /// `lib.rs` and re-scanning then makes the gate satisfy the bare authored
    /// node through `realization_candidates`' `<root>.<identity>` variant
    /// (`rust.agentfrontend.collect_definitions`) — the tolerance this test
    /// exists to pin.
    ///
    /// Both scans are flagless over the whole base: every installed frontend
    /// runs (the structural streams claim the fixture's `Cargo.toml`, and the
    /// agent frontend claims nothing because `.opencode/agents/` is absent),
    /// while the Rust nodes stay the assertions' subject — a presence contract,
    /// never a Rust-only graph.
    ///
    /// A SECOND planned Function (`agentfrontend.never_lands`) that no code
    /// realizes is then authored in the same crate: the gate must refuse
    /// naming exactly that awaiting FQN, with the realized one still satisfied
    /// (absent from the blocker list).
    ///
    /// The planned records are realized through a DIFFERENT FQN than their
    /// placeholder (bare authored vs rooted scanned), and the newly landed
    /// file carries fresh facts in the delta, so the known cached-fact
    /// masking defect (a placeholder admitted ahead of a cached
    /// real declaration at the SAME FQN) cannot apply here.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/spawned apg/frontends/db.lbug/plan store); run via cargo test-e2e"]
    fn apply_gate_realizes_a_planned_node_in_a_separate_crate() {
        /// `count(*)` for `query` over the branch database.
        fn count(conn: &Connection, query: &str) -> i64 {
            let (_, rows) = apg::splice::query_rows(conn, query).unwrap();
            rows.first()
                .and_then(|r| r.first())
                .and_then(|c| c.trim().parse().ok())
                .unwrap_or(0)
        }

        /// The branch database's `Function` row at `fqn`: its `(status, path,
        /// start_line)` cells, an absent cell as the empty string. `None` when
        /// no Function row carries the FQN.
        fn function_row(conn: &Connection, fqn: &str) -> Option<Vec<String>> {
            let (_, rows) = apg::splice::query_rows(
                conn,
                &format!(
                    "MATCH (n:Function {{fqn: '{fqn}'}}) \
                     RETURN n.status AS status, n.path AS path, n.start_line AS start_line"
                ),
            )
            .unwrap();
            rows.into_iter().next()
        }

        const MODULE: &str = "agentfrontend";
        const PLANNED_FN: &str = "agentfrontend.collect_definitions";
        const REALIZED_FN: &str = "rust.agentfrontend.collect_definitions";
        const AWAITING_FN: &str = "agentfrontend.never_lands";
        const LIB_PATH: &str = "src/agentlib/src/lib.rs";

        let repo = Repo::new("gate-separate-crate");
        // `cargo metadata` (the Rust scan) writes a lockfile and may build into
        // `target/`; both stay out of git so the checkout remains clean for the
        // plan store's staleness gate.
        repo.write(
            ".gitignore",
            "apg/.trans/\napg/.worktrees/\napg/.scratch/\nCargo.lock\n/target\n**/target\n",
        );
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"rootcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write("src/main.rs", "fn main() {}\n");
        // The nested NON-ROOT package: its identity is the cargo PACKAGE name
        // (`agentfrontend`), not its directory (`agentlib`). Its `lib.rs` is
        // ABSENT here — the declaration lands only in the second commit.
        repo.write(
            "src/agentlib/Cargo.toml",
            "[package]\nname = \"agentfrontend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.commit_all("root crate + nested agentfrontend package");

        let wt = repo.start_project("demo");
        register_project(&repo, "demo");
        let apg_root = wt.join(specs::LAYOUT);
        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::spawn_apg(args, dir);
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // Author the plan (implicit — the first phase creates the store) and
        // the planned nodes BEFORE any code exists. The phase-add boundary
        // reads the tier chain: issue the seam before the phase add.
        testutil::issue_plan_stamps(&apg_root, "demo").unwrap();
        run(
            &wt,
            &[
                "plan",
                "phase",
                "add",
                "demo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        run(
            &wt,
            &[
                "plan", "planned", "add", "demo", "module", MODULE, "--name", MODULE,
            ],
        );
        run(
            &wt,
            &[
                "plan",
                "planned",
                "add",
                "demo",
                "function",
                PLANNED_FN,
                "--name",
                "collect_definitions",
                "--parent",
                MODULE,
            ],
        );

        // Pre-code scan: the placeholders are recorded; the crate-prefixed
        // declaration's FQN is nowhere in the graph yet. The scan is flagless
        // (whole base, no language selector), so every installed frontend runs
        // over the fixture rather than Rust alone.
        run(&wt, &["scan", "."]);
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let conn = db.conn().unwrap();
        // Whole-base end state: a non-Rust stream claims `Cargo.toml` beside
        // the Rust sources, so the graph is not Rust-only.
        assert_eq!(
            count(&conn, "MATCH (n:File {fqn: 'Cargo.toml'}) RETURN count(*)"),
            1,
            "the whole-base scan graphs the structural toml claim"
        );
        // The agent frontend claims `.opencode/agents/` alone; this base holds
        // no definition, so it contributes no Agent node.
        assert_eq!(
            count(&conn, "MATCH (n:Agent) RETURN count(*)"),
            0,
            "no `.opencode/agents/` definition exists in the fixture base"
        );
        let planned = function_row(&conn, PLANNED_FN)
            .unwrap_or_else(|| panic!("`{PLANNED_FN}` must be a branch-DB Function row"));
        assert_eq!(
            planned.first().map(String::as_str),
            Some("planned"),
            "the planned row must predate the code: {planned:?}"
        );
        for label in ["Module", "File", "Struct", "Function"] {
            assert_eq!(
                count(
                    &conn,
                    &format!("MATCH (n:{label} {{fqn: '{REALIZED_FN}'}}) RETURN count(*)")
                ),
                0,
                "the crate-prefixed declaration must not exist before it lands"
            );
        }
        drop(conn);
        drop(db);

        // Land the separate crate's declaration and commit: a clean tree is
        // what the plan store's staleness gate (and the verify gate) read.
        std::fs::create_dir_all(wt.join("src/agentlib/src")).unwrap();
        std::fs::write(
            wt.join(LIB_PATH),
            "//! A separate non-root cargo package.\n\npub fn collect_definitions() -> usize {\n    0\n}\n",
        )
        .unwrap();
        wt_commit_paths(&wt, &["src/agentlib"], "implement the separate crate");
        // Flagless re-scan of the whole base: the landed declaration joins the
        // same graph every installed frontend rebuilds.
        run(&wt, &["scan", "."]);

        // The scanned implementation node is the crate-prefixed identity —
        // real, located, no planned status.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let conn = db.conn().unwrap();
        let real = function_row(&conn, REALIZED_FN)
            .unwrap_or_else(|| panic!("`{REALIZED_FN}` must be a branch-DB Function row"));
        assert!(
            real.first().cloned().unwrap_or_default().is_empty(),
            "the realized node keeps no planned status: {real:?}"
        );
        assert_eq!(real.get(1).map(String::as_str), Some(LIB_PATH), "{real:?}");
        assert!(
            real.get(2)
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0)
                > 0,
            "the realized node carries a location: {real:?}"
        );

        // The plan record survives the scans and the bare FQN stays a planned
        // placeholder: the scanner never re-prefixes the planned node's FQN,
        // so an EXACT-FQN match could not satisfy it — only
        // `realization_candidates`' `<root>.<identity>` variant can. This is
        // what makes the green below attributable rather than vacuous.
        let plan_records = load_plan(&apg_root, "demo").unwrap();
        assert!(
            plan_records
                .iter()
                .any(|r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == PLANNED_FN)),
            "the scan must not drop the planned-node record: {plan_records:?}"
        );
        let bare = function_row(&conn, PLANNED_FN)
            .expect("the bare planned placeholder must still be in the branch database");
        assert_eq!(
            bare.first().map(String::as_str),
            Some("planned"),
            "the bare authored FQN must stay a planned placeholder: {bare:?}"
        );
        drop(conn);
        drop(db);

        // Phase completion is derived and latched from a non-empty task set,
        // every task `done` or `cancelled`, a valid
        // `review:implementation-phase-1` stamp and zero open Feedback; the
        // authored phase's stamp supplies its review evidence, the verify
        // verdict is green and the realization verdict is the subject.
        testutil::issue_implementation_phase_stamps(&apg_root, "demo").unwrap();

        // GREEN: the bare authored planned node is satisfied by the rooted
        // scanned node (`realization_candidates`' `<root>.<identity>` variant).
        testutil::issue_plan_stamps(&apg_root, "demo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "demo").is_ok(),
            "the gate must realize the separate crate's planned function"
        );

        // A second planned Function in the same crate that no code realizes:
        // the gate refuses, naming exactly that awaiting FQN.
        run(
            &wt,
            &[
                "plan",
                "planned",
                "add",
                "demo",
                "function",
                AWAITING_FN,
                "--name",
                "never_lands",
                "--parent",
                MODULE,
            ],
        );
        let err = plan_verify_at(&apg_root, "demo")
            .expect_err("an unrealized planned function must block the gate");
        let msg = format!("{err:#}");
        assert!(msg.contains("coherence gate blocked"), "{msg}");
        assert!(
            msg.contains(&format!(
                "planned function node `{AWAITING_FN}` is not realized"
            )),
            "{msg}"
        );
        assert_eq!(
            msg.matches("is not realized").count(),
            1,
            "exactly the awaiting FQN blocks verify: {msg}"
        );
        assert!(
            !msg.contains("collect_definitions"),
            "the realized planned node stays satisfied and is never named as a blocker: {msg}"
        );

        testutil::remove(&repo);
    }

    /// `plan verify` decides staleness from **one** freshness snapshot: a fresh
    /// branch graph is never refused, and a stale one is refused with exactly
    /// that snapshot's `differing` list (never a hard-coded subset), so the
    /// verdict and the inputs it names are one evaluation's.
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_refuses_a_stale_graph_naming_one_snapshot_differences() {
        let (apg_root, repo, wt) = fixture("verify-stale-snapshot");

        // FRESH ARM: the fixture's recorded scan row matches the clean worktree
        // HEAD, so a green plan verifies instead of being refused.
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        assert!(
            matches!(
                apg::git::freshness_snapshot(&apg_root),
                apg::git::FreshnessSnapshot::Fresh { .. }
            ),
            "the fixture records a fresh scan"
        );
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "a fresh branch graph is not refused"
        );

        // STALE ARM: commit a new worktree file and leave the recorded scan row
        // lagging the tree, so at least one freshness input differs.
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join("src/stale-probe.txt"), "probe\n").unwrap();
        wt_commit_paths(&wt, &["src/stale-probe.txt"], "stale probe");

        let apg::git::FreshnessSnapshot::Stale { differing, .. } =
            apg::git::freshness_snapshot(&apg_root)
        else {
            panic!("a commit the recorded scan row lags must make the snapshot stale");
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );

        let err = plan_verify_at(&apg_root, "foo").expect_err("a stale branch graph is refused");
        let msg = format!("{err:#}");
        // The freshness refusal — not a coherence blocker — naming exactly the
        // one snapshot's inputs, plus the scan guidance.
        assert!(
            msg.contains("the branch graph is stale"),
            "expected the freshness refusal, got: {msg}"
        );
        assert!(
            msg.contains(&format!(
                "the branch graph is stale (differing: {})",
                differing.join(", ")
            )),
            "the refusal must name exactly the snapshot's differing inputs: {msg}"
        );
        assert!(
            msg.contains("run `apg scan` inside the project worktree first"),
            "the refusal must carry the scan guidance: {msg}"
        );

        testutil::remove(&repo);
    }

    /// The plan-verify stale refusal's `apg scan` remedy presumes a scan of the
    /// checkout can succeed: it is emitted only when the checkout's
    /// authored-ingest probe succeeds. When that probe errors (here an
    /// uncommitted malformed `apg/layers` node file), the branch snapshot reads
    /// Stale with `authored ingest` among its differing labels, and the refusal
    /// names every differing input while omitting the remedy — ending after the
    /// differing labels. A stale branch graph whose differing labels lack
    /// `authored ingest` still carries the guidance to run a scan inside the
    /// project worktree first.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/plan store/node files/db.lbug/process); run via cargo test-e2e"]
    fn plan_verify_stale_refusal_names_apg_scan_only_where_a_scan_succeeds() {
        // ---- probe errors: the stale refusal names every differing input and
        // omits the scan remedy.
        let (apg_root, repo, wt) = fixture("verify-scan-remedy-ingest");
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let malformed = apg_root.join("layers/requirements/requirement/malformed.json");
        std::fs::create_dir_all(malformed.parent().unwrap()).unwrap();
        std::fs::write(&malformed, "{ not json\n").unwrap();
        // Record the scan against the dirty tree so the content key matches
        // while the malformed file leaves the authored probes differing.
        testutil::write_scan_meta(
            &apg_root,
            Some(&wt_head(&wt)),
            false,
            "2026-09-07T00:00:00Z",
        );
        assert!(
            apg::splice::seed::tree_authored_identity(&apg_root).is_err(),
            "a malformed layers node file must fail the authored-ingest probe"
        );
        let apg::git::FreshnessSnapshot::Stale { differing, .. } =
            apg::git::freshness_snapshot(&apg_root)
        else {
            panic!("a malformed layers node file must make the branch snapshot stale");
        };
        assert!(
            differing.contains(&"authored ingest"),
            "the failed probe must be named `authored ingest`: {differing:?}"
        );
        let err = plan_verify_at(&apg_root, "foo").expect_err("a stale branch graph is refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!(
                "the branch graph is stale (differing: {})",
                differing.join(", ")
            )),
            "the refusal must name exactly the snapshot's differing inputs: {msg}"
        );
        assert!(
            !msg.contains("apg scan"),
            "a failed authored-ingest probe must omit the scan remedy: {msg}"
        );
        assert!(
            msg.ends_with(&format!("differing: {})", differing.join(", "))),
            "the refusal ends after the differing labels: {msg}"
        );
        testutil::remove(&repo);

        // ---- probe succeeds: a stale branch graph keeps the scan guidance.
        let (apg_root, repo, wt) = fixture("verify-scan-remedy-ok");
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            apg::splice::seed::tree_authored_identity(&apg_root).is_ok(),
            "the authored-ingest probe must succeed for the remedy arm"
        );
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join("src/stale-probe.txt"), "probe\n").unwrap();
        wt_commit_paths(&wt, &["src/stale-probe.txt"], "stale probe");
        let apg::git::FreshnessSnapshot::Stale { differing, .. } =
            apg::git::freshness_snapshot(&apg_root)
        else {
            panic!("a commit the recorded scan row lags must make the snapshot stale");
        };
        assert!(
            !differing.contains(&"authored ingest"),
            "a succeeding probe must not leave the `authored ingest` label: {differing:?}"
        );
        let err = plan_verify_at(&apg_root, "foo").expect_err("a stale branch graph is refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!(
                "the branch graph is stale (differing: {})",
                differing.join(", ")
            )),
            "the refusal must name exactly the snapshot's differing inputs: {msg}"
        );
        assert!(
            msg.ends_with(
                " — run `apg scan` inside the project worktree first (a verdict is only meaningful against a fresh branch graph)"
            ),
            "the refusal must carry the scan guidance when the probe succeeds: {msg}"
        );
        testutil::remove(&repo);
    }

    /// E2E: a `modifies` of a planned Implementation node is licensed only by
    /// another task's `creates` of the same FQN in a STRICTLY
    /// earlier phase, and the licensed plan passes only once the node is
    /// realized in the branch graph.
    ///
    /// One scratch `/tmp` repo carries NO language source (only the `.md`
    /// fixture written at realization time) plus one
    /// `.opencode/agents/implementer.md` definition; the branch scan is
    /// flagless, so every installed frontend runs over the whole base. The
    /// planned File is authored at its repo-relative path (`docs/helper.md`)
    /// BEFORE the code exists (a plan never plans real code); writing that
    /// markdown file and re-scanning realizes the File node at the same
    /// identity.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/spawned apg/struct+agent frontends/db.lbug/plan store); run via cargo test-e2e"]
    fn task_modifies_of_planned_node_requires_an_earlier_create() {
        const PLANNED: &str = "docs/helper.md";
        const PHASE1_TASK: &str = "demo/plan.phase-01.task-1";
        const PHASE2_TASK: &str = "demo/plan.phase-02.task-1";

        /// The record set the licensing legs rebuild from: two phases, the
        /// parentless planned File (as the apply-gate fixtures declare it).
        fn base_plan() -> Vec<Record> {
            vec![
                Record::PlanPhase {
                    fqn: "demo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::PlanPhase {
                    fqn: "demo/plan.phase-02".to_string(),
                    number: 2,
                    title: "P2".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::PlannedNode {
                    fqn: PLANNED.to_string(),
                    kind: "file".to_string(),
                    name: "helper.md".to_string(),
                    parent: String::new(),
                },
            ]
        }

        let repo = Repo::new("plan-modifies-licensing");
        // The branch graph's Agent roster supplies the task's `assigned-to`.
        repo.write(".opencode/agents/implementer.md", "# implementer\n");
        repo.commit_all("agent roster");

        let wt = repo.start_project("demo");
        register_project(&repo, "demo");
        let apg_root = wt.join(specs::LAYOUT);
        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = testutil::spawn_apg(args, dir);
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // Author the plan (implicit — the first phase creates the store) and
        // the planned File BEFORE any code exists. The phase-add boundary reads
        // the tier chain: issue the seam before the phase adds, then again once
        // the store is on disk (and scanned) for the first task add.
        testutil::issue_plan_stamps(&apg_root, "demo").unwrap();
        run(
            &wt,
            &[
                "plan",
                "phase",
                "add",
                "demo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        run(
            &wt,
            &[
                "plan",
                "phase",
                "add",
                "demo",
                "2",
                "--title",
                "P2",
                "--deliverable",
                "D",
            ],
        );
        run(&wt, &["plan", "planned", "add", "demo", "file", PLANNED]);

        // The tasks' mandatory `implements` Component: a real solution-layer
        // node authored into this worktree BEFORE the scan, so the scan
        // projects it and the tree's authored identity agrees with the DB's.
        let component = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Solution,
            "component",
            "implementer",
        );
        std::fs::create_dir_all(component.parent().unwrap()).unwrap();
        std::fs::write(
            &component,
            serde_json::to_string_pretty(&nf("solution", "component", "implementer", &[])).unwrap(),
        )
        .unwrap();
        wt_commit_paths(&wt, &["apg/layers"], "author the implements Component");

        // The branch scan: the structural code graph (no `docs/helper.md` yet)
        // plus the Agent roster the task assignment resolves against. The scan
        // is flagless (whole base, no language selector); `run` asserts it
        // succeeded.
        run(&wt, &["scan", "."]);

        // The skeleton boundary reads the phase definitions from the on-disk
        // store and the branch DB's code paths: re-issue the seam before the
        // first task add (task writes never move the skeleton).
        testutil::issue_plan_stamps(&apg_root, "demo").unwrap();

        // LEG 1 — authoring accepts BOTH a phase-1 `creates` of the planned FQN
        // and a phase-2 `modifies` of it.
        let mut licensed = base_plan();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut licensed,
            1,
            1,
            "create helper.md",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("file", "creates", PLANNED, "")],
        )
        .unwrap();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut licensed,
            2,
            1,
            "modify helper.md",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("file", "modifies", PLANNED, "")],
        )
        .unwrap();
        assert!(
            licensed.iter().any(|r| matches!(
                r,
                Record::FileCreate { from, to } if from == PHASE1_TASK && to == PLANNED
            )),
            "the phase-1 task creates the planned FQN"
        );
        assert!(
            licensed.iter().any(|r| matches!(
                r,
                Record::FileModify { from, to } if from == PHASE2_TASK && to == PLANNED
            )),
            "the planned-node modifies is authored"
        );
        write_through_green(&apg_root, "demo", &licensed).unwrap();

        // Before realization the licensed plan blocks ONLY on the planned-node
        // realization gate — the earlier `creates` licenses the `modifies`.
        let err = plan_verify_at(&apg_root, "demo")
            .expect_err("an unrealized planned node must block verify");
        let msg = format!("{err:#}");
        assert!(msg.contains("coherence gate blocked"), "{msg}");
        assert!(
            msg.contains(&format!("planned file node `{PLANNED}` is not realized")),
            "{msg}"
        );
        assert!(
            !msg.contains("unlicensed planned-node modifies"),
            "a phase-1 creates licenses the phase-2 modify: {msg}"
        );

        // LEG 2 — unlicensed: the only task modifies the planned FQN and no
        // task creates it.
        let mut unlicensed = base_plan();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut unlicensed,
            1,
            1,
            "modify helper.md",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("file", "modifies", PLANNED, "")],
        )
        .unwrap();
        write_through_green(&apg_root, "demo", &unlicensed).unwrap();
        let err = plan_verify_at(&apg_root, "demo")
            .expect_err("a planned-node modify with no creator must block verify");
        let msg = format!("{err:#}");
        assert!(msg.contains("unlicensed planned-node modifies"), "{msg}");
        assert!(
            msg.contains(&format!(
                "planned node `{PLANNED}` is `modifies`d by `{PHASE1_TASK}` (phase 1) but no plan task `creates` it"
            )),
            "{msg}"
        );

        // LEG 3 — mis-ordered: the `creates` sits in a LATER phase than the
        // `modifies`; both author (authoring carries no phase ordering) and the
        // gate names both phases.
        let mut misordered = base_plan();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut misordered,
            1,
            1,
            "modify helper.md",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("file", "modifies", PLANNED, "")],
        )
        .unwrap();
        plan_add_task_at(
            &apg_root,
            "demo",
            &mut misordered,
            2,
            1,
            "create helper.md",
            &assigned_agent(),
            Some(IMPLEMENTS),
            &[task_op("file", "creates", PLANNED, "")],
        )
        .unwrap();
        write_through_green(&apg_root, "demo", &misordered).unwrap();
        let err =
            plan_verify_at(&apg_root, "demo").expect_err("a later-phase creator must block verify");
        let msg = format!("{err:#}");
        assert!(msg.contains("unlicensed planned-node modifies"), "{msg}");
        assert!(
            msg.contains(&format!(
                "planned node `{PLANNED}` is `modifies`d by `{PHASE1_TASK}` (phase 1) but its earliest `creates` is in phase 2 — the creator must be in a strictly earlier phase"
            )),
            "{msg}"
        );

        // LEG 4 — realization: restore the licensed plan, land the planned
        // File's real source, commit, and re-scan. The gate then passes.
        write_through_green(&apg_root, "demo", &licensed).unwrap();
        std::fs::create_dir_all(wt.join("docs")).unwrap();
        std::fs::write(wt.join("docs/helper.md"), "# helper\n\nPlanned helper.\n").unwrap();
        wt_commit_paths(&wt, &["docs/helper.md"], "implement helper");
        run(&wt, &["scan", "."]);

        // The scanned markdown file is real code at its repo-relative identity.
        let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
        assert_eq!(
            db.code_label(PLANNED),
            Some("File"),
            "the landed helper must be scanned as a File at `{PLANNED}`"
        );
        drop(db);

        testutil::issue_plan_stamps(&apg_root, "demo").unwrap();
        assert!(
            plan_verify_at(&apg_root, "demo").is_ok(),
            "a licensed planned-node modify passes once the planned node is realized"
        );

        testutil::remove(&repo);
    }

    /// E2E: `plan verify` opens the branch database in the **read-only** class
    /// — it coexists with a read-only handle already held in
    /// this process (a read-write open would fail or conflict) — and against a
    /// present-but-unreadable branch database it refuses naming the database and
    /// the underlying cause, with no waited/budget or another-process contention
    /// claim — never the stale-branch-graph refusal (whose `apg scan` is not the
    /// fix).
    #[test]
    #[ignore = "e2e tier: real I/O (plan store/node files/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_verify_opens_read_only_and_refuses_a_contended_database() {
        let (apg_root, repo, _wt) = fixture("verify-readonly-contended");

        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        // READ-ONLY PROOF: hold a read-only handle in this process, then verify.
        // Verify's own branch handle must be the read-only class and coexist
        // with the held reader; an exclusive read-write open would fail or
        // conflict with it.
        let reader = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        assert!(
            plan_verify_at(&apg_root, "foo").is_ok(),
            "verify's read-only branch handle must coexist with a held reader"
        );
        drop(reader);

        // CONTENDED ARM: keep db.lbug present (its absence is the
        // `NotApplicable` path) but overwrite it with bytes no engine parses,
        // dropping any WAL/shm sidecar so the corrupt main file is all the open
        // can see.
        let db_path = apg_root.join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for suffix in ["wal", "shm"] {
            let _ = std::fs::remove_file(format!("{}.{suffix}", db_path.display()));
        }

        // The corrupt file fails terminally on the first read (no retry), so the
        // refusal must name the branch database and the underlying cause — and
        // claim no contention (no wait, budget or another process).
        let cause = match apg::git::freshness_snapshot(&apg_root) {
            apg::git::FreshnessSnapshot::Contended { cause, .. } => cause,
            _ => panic!("a corrupt branch database must read Contended"),
        };
        assert!(
            !cause.is_empty(),
            "the read failure must carry an underlying cause"
        );

        let err = plan_verify_at(&apg_root, "foo")
            .expect_err("an unreadable branch database must refuse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unreadable"),
            "the refusal must name the unreadable database: {msg}"
        );
        assert!(
            msg.contains(&db_path.display().to_string()),
            "the refusal must name the database path: {msg}"
        );
        assert!(
            msg.contains(&cause),
            "the refusal must name the underlying cause: {msg}"
        );
        for forbidden in [
            "waited",
            "budget",
            "contention",
            "another process",
            "retry once the other process",
        ] {
            assert!(
                !msg.to_lowercase().contains(forbidden),
                "a terminal first read must not claim `{forbidden}`: {msg}"
            );
        }
        assert!(
            !msg.contains("branch graph is stale"),
            "an unreadable database must never read as a stale verdict: {msg}"
        );
        assert!(
            !msg.contains("run `apg scan` inside the project worktree first"),
            "a stale-graph scan is not the unreadable-database fix: {msg}"
        );

        testutil::remove(&repo);
    }

    /// Acceptance: on one scratch `/tmp` branch checkout, soak
    /// `apg plan verify` for 20 rounds beside a **looped**, read-only `apg query`
    /// reader — never a one-shot. The reader starts before verify, is joined
    /// only after verify returns, and every round must show an observed overlap
    /// (a completed reader invocation whose wall-clock interval intersects
    /// verify's). Each round asserts verify exits 0 carrying the success line
    /// and the `Merge:` handoff, its stderr carries neither the stale verdict
    /// nor `differing:`, and every reader invocation exits 0 with the CSV
    /// header. This guards the failure mode where a concurrent read-only apg
    /// process makes verify's freshness verdict misread as a stale branch graph.
    ///
    /// Overlap is produced, not slept for: the reader loops `testutil::spawn_apg`
    /// invocations and the test waits until one has fully completed before
    /// starting verify, so a further invocation is in flight when verify runs.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch git repo/spawned apg readers+verify/db.lbug/plan store); run via cargo test-e2e"]
    fn plan_verify_passes_beside_a_concurrent_read_only_reader() {
        const ROUNDS: usize = 20;
        const READER_QUERY: &str = "MATCH (s:Scan) RETURN s.git_sha";

        let (apg_root, repo, wt) = fixture("verify-concurrent-reader");
        // Owns the fixture and every round's reader: any panic below (a failed
        // rendezvous included) still stops and joins the reader and removes the
        // fixture.
        let mut guard = ScratchGuard::new(repo);
        write_plan_jsonl(&apg_root, "foo", &bare_plan()).unwrap();
        // The plan does not move during the soak: one issuance covers every
        // round's verify.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        assert!(
            matches!(
                apg::git::freshness_snapshot(&apg_root),
                apg::git::FreshnessSnapshot::Fresh { .. }
            ),
            "the fixture must record a fresh scan (precondition)"
        );

        let t0 = Instant::now();
        // One predicate decides overlap, applied to both the observed reader
        // intervals and a synthesized pre-verify set it must reject.
        let overlaps = |intervals: &[(Instant, Instant)], v_start: Instant, v_end: Instant| {
            intervals
                .iter()
                .any(|(r_start, r_end)| *r_start <= v_end && v_start <= *r_end)
        };
        for round in 0..ROUNDS {
            let stop = Arc::new(AtomicBool::new(false));
            let runs: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
            let reader_failures: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

            let reader = {
                let stop = Arc::clone(&stop);
                let runs = Arc::clone(&runs);
                let reader_failures = Arc::clone(&reader_failures);
                let wt = wt.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let start = Instant::now();
                        let out = testutil::spawn_apg(&["query", READER_QUERY], &wt);
                        let end = Instant::now();
                        runs.lock().unwrap().push((start, end));
                        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                        if !out.status.success() {
                            reader_failures.lock().unwrap().push(format!(
                                "apg query exited {:?}: {}",
                                out.status.code(),
                                String::from_utf8_lossy(&out.stderr)
                            ));
                        } else if !stdout.contains("s.git_sha") {
                            reader_failures.lock().unwrap().push(format!(
                                "apg query stdout lacked the s.git_sha header: {stdout:?}"
                            ));
                        }
                    }
                })
            };
            guard.register_reader(Arc::clone(&stop), reader);

            // Rendezvous: the reader has completed a full invocation, so it is
            // demonstrably in flight before verify starts.
            let deadline = Instant::now() + Duration::from_secs(120);
            while runs.lock().unwrap().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "round {round}: the read-only reader never completed a query"
                );
                std::thread::yield_now();
            }

            let v_start = Instant::now();
            let verify = testutil::spawn_apg(&["plan", "verify", "foo"], &wt);
            let v_end = Instant::now();

            // Join only after verify returns; the guard owns the handle so a
            // panic above still tears the reader down.
            guard.stop_and_join();

            let stdout = String::from_utf8_lossy(&verify.stdout);
            let stderr = String::from_utf8_lossy(&verify.stderr);
            assert!(
                verify.status.success(),
                "round {round}: plan verify exited {:?}\nstdout: {stdout}\nstderr: {stderr}",
                verify.status.code()
            );
            assert!(
                stdout.contains("Verify gate passed for foo"),
                "round {round}: verify stdout lacks the success line: {stdout}"
            );
            assert!(
                stdout.contains("Merge:"),
                "round {round}: verify stdout lacks the Merge: handoff: {stdout}"
            );
            assert!(
                !stderr.contains("branch graph is stale"),
                "round {round}: a concurrent reader must not make verify report a stale branch graph: {stderr}"
            );
            assert!(
                !stderr.contains("differing:"),
                "round {round}: verify named a differing freshness input beside a reader: {stderr}"
            );

            let reader_failures = reader_failures.lock().unwrap();
            assert!(
                reader_failures.is_empty(),
                "round {round}: every reader invocation must exit 0 with the CSV header: {reader_failures:?}"
            );

            let observed = runs.lock().unwrap().clone();
            assert!(
                overlaps(&observed, v_start, v_end),
                "round {round}: no observed reader/verify overlap — verify {:?}..{:?}, reader intervals {:?}",
                v_start.duration_since(t0),
                v_end.duration_since(t0),
                observed
                    .iter()
                    .map(|(s, e)| (s.duration_since(t0), e.duration_since(t0)))
                    .collect::<Vec<_>>()
            );

            // Negative control: the same predicate must reject a reader set
            // whose every interval ends before verify began, so a non-empty run
            // list alone never satisfies the overlap assertion.
            let pre_verify_only = [
                (
                    v_start - Duration::from_secs(2),
                    v_start - Duration::from_secs(1),
                ),
                (
                    v_start - Duration::from_secs(1),
                    v_start - Duration::from_millis(500),
                ),
            ];
            assert!(
                !overlaps(&pre_verify_only, v_start, v_end),
                "round {round}: the overlap predicate accepted a pre-verify-only reader set — verify {:?}..{:?}, synthesized intervals {:?}",
                v_start.duration_since(t0),
                v_end.duration_since(t0),
                pre_verify_only
                    .iter()
                    .map(|(s, e)| (
                        v_start.saturating_duration_since(*s),
                        v_start.saturating_duration_since(*e)
                    ))
                    .collect::<Vec<_>>()
            );
        }
    }

    /// E2E, phase-4 parity: the per-worktree split store holds exactly the
    /// phase/task/progress files of the plan and one plan-wide `planned.jsonl`
    /// once a planned node is authored — never a `plan.jsonl`, a
    /// `plans/<project>/` directory, a note store file, or a plan-level record
    /// file. A plan-level `Contains` handed to the writer is dropped, so the
    /// implicit plan leaves no plan-level file behind.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store); run via cargo test-e2e"]
    fn split_store_layout_is_exactly_phase_task_progress_and_planned_files() {
        let (apg_root, repo, _wt) = plan_store_fixture("split-layout");
        let store_dir = specs::plan_store_dir(&apg_root);

        // Two phases, each with one task, plus a plan-level Contains the store
        // has no bucket for.
        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D1".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T1".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-02.task-1".to_string(),
                title: "T2".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-02.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::Contains {
                from: "foo/plan".to_string(),
                to: "foo/plan.phase-01".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        store::save_store(&apg_root, "foo", &records).unwrap();

        let names = |root: &Path| -> BTreeSet<String> {
            specs::plan_files(root)
                .into_iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let expected: BTreeSet<String> = [
            "phase-1.jsonl",
            "phase-2.jsonl",
            "tasks-1.jsonl",
            "tasks-2.jsonl",
            "progress.jsonl",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(
            names(&apg_root),
            expected,
            "the store is exactly the phase/task/progress files"
        );
        assert!(
            !store_dir.join("plan.jsonl").exists(),
            "the store never holds a plan.jsonl"
        );
        assert!(
            !apg_root
                .join(specs::TRANS)
                .join("plans")
                .join("foo")
                .exists(),
            "the store never holds a plans/<project>/ directory"
        );
        assert!(
            !names(&apg_root)
                .iter()
                .any(|n| n.to_lowercase().contains("note")),
            "a note has no store file"
        );

        // Authoring a planned node adds the one plan-wide planned.jsonl bucket.
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "module".to_string(),
            name: "Gateway".to_string(),
            parent: "github.com/x/y".to_string(),
        });
        records.push(Record::Contains {
            from: "github.com/x/y".to_string(),
            to: "github.com/x/y.Gateway".to_string(),
            properties: layers::NodeProperties::default(),
        });
        store::save_store(&apg_root, "foo", &records).unwrap();
        let mut expected_planned = expected;
        expected_planned.insert("planned.jsonl".to_string());
        assert_eq!(
            names(&apg_root),
            expected_planned,
            "a planned node adds planned.jsonl and nothing else"
        );
        assert!(
            load_plan(&apg_root, "foo").unwrap().iter().any(
                |r| matches!(r, Record::PlannedNode { fqn, .. } if fqn == "github.com/x/y.Gateway")
            ),
            "the planned node lands in the store"
        );

        testutil::remove(&repo);
    }

    /// E2E, phase-4 parity: the status split holds end to end through the CLI —
    /// `apg plan task status <project> <task-fqn> started|done` each rewrite
    /// `progress.jsonl` alone (every other file's bytes and mtime unchanged),
    /// and an operation-edge definition edit rewrites only that phase's
    /// `tasks-<n>.jsonl`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/db.lbug/process); run via cargo test-e2e"]
    fn split_store_status_transition_touches_progress_only_and_definition_edit_one_task_file() {
        const TASK: &str = "foo/plan.phase-01.task-1";
        let (apg_root, repo, wt) = fixture("split-status");
        author_component(&apg_root, "implementer");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D1".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: TASK.to_string(),
                title: "T1".to_string(),
                status: "planned".to_string(),
            },
            Record::AssignedTo {
                from: TASK.to_string(),
                to: "agent.implementer".to_string(),
            },
            Record::Implements {
                from: TASK.to_string(),
                to: IMPLEMENTS.to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: TASK.to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-02.task-1".to_string(),
                title: "T2".to_string(),
                status: "planned".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-02.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        store::save_store(&apg_root, "foo", &records).unwrap();
        // The first `started` in phase 1 is the first-start boundary: issue the
        // plan-boundary reviews the gate recomputes over this on-disk store.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        let progress_path = specs::plan_store_dir(&apg_root).join("progress.jsonl");
        let tasks_path = specs::plan_store_dir(&apg_root).join("tasks-1.jsonl");
        let snap = |root: &Path| -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
            specs::plan_files(root)
                .into_iter()
                .map(|p| {
                    let bytes = std::fs::read(&p).unwrap();
                    let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
                    (p, (bytes, mtime))
                })
                .collect()
        };

        let before = snap(&apg_root);

        // `task status started` rewrites progress.jsonl alone (`planned` →
        // `started`).
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", TASK, "started"], &wt);
        assert!(
            out.status.success(),
            "task status started: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after_start = snap(&apg_root);
        for (path, (bytes, mtime)) in &before {
            if path == &progress_path {
                continue;
            }
            assert_eq!(
                &after_start[path].0,
                bytes,
                "start must not rewrite {}",
                path.display()
            );
            assert_eq!(
                &after_start[path].1,
                mtime,
                "start must not touch {}",
                path.display()
            );
        }
        assert_ne!(
            after_start[&progress_path].0, before[&progress_path].0,
            "start must rewrite progress.jsonl"
        );
        assert!(
            progress_has(&after_start[&progress_path].0, TASK, "started"),
            "progress.jsonl must carry the started line: {}",
            String::from_utf8_lossy(&after_start[&progress_path].0)
        );

        // `task status done` advances it on progress.jsonl alone (`started` →
        // `done`).
        let out = testutil::spawn_apg(&["plan", "task", "status", "foo", TASK, "done"], &wt);
        assert!(
            out.status.success(),
            "task status done: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after_done = snap(&apg_root);
        for (path, (bytes, mtime)) in &after_start {
            if path == &progress_path {
                continue;
            }
            assert_eq!(
                &after_done[path].0,
                bytes,
                "done must not rewrite {}",
                path.display()
            );
            assert_eq!(
                &after_done[path].1,
                mtime,
                "done must not touch {}",
                path.display()
            );
        }
        assert_ne!(
            after_done[&progress_path].0, after_start[&progress_path].0,
            "done must rewrite progress.jsonl"
        );
        assert!(
            progress_has(&after_done[&progress_path].0, TASK, "done"),
            "progress.jsonl must carry the done line: {}",
            String::from_utf8_lossy(&after_done[&progress_path].0)
        );

        // An operation-edge definition edit rewrites only tasks-1.jsonl; the
        // progress line keeps its fqn/title/status and stays byte- and
        // mtime-identical.
        let out = testutil::spawn_apg(
            &[
                "plan",
                "task",
                "update",
                "foo",
                "1",
                "1",
                "--module-modify",
                "github.com/x/y",
            ],
            &wt,
        );
        assert!(
            out.status.success(),
            "task definition edit: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after_edit = snap(&apg_root);
        for (path, (bytes, mtime)) in &after_done {
            if path == &tasks_path {
                continue;
            }
            assert_eq!(
                &after_edit[path].0,
                bytes,
                "a definition edit must not rewrite {}",
                path.display()
            );
            assert_eq!(
                &after_edit[path].1,
                mtime,
                "a definition edit must not touch {}",
                path.display()
            );
        }
        assert_ne!(
            &after_edit[&tasks_path].0, &after_done[&tasks_path].0,
            "the definition edit must land in tasks-1.jsonl"
        );

        testutil::remove(&repo);
    }

    /// E2E, phase-4 parity: `apg plan phase rm <p> 2 --force` leaves no
    /// `phase-2.jsonl`/`tasks-2.jsonl`, the surviving phases still load, and
    /// emptying every phase removes the store directory itself — the CLI-level
    /// counterpart of the funnel's emptied-bucket test.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/git/process); run via cargo test-e2e"]
    fn split_store_rm_phase_leaves_no_phantom_and_empty_plan_removes_the_store_dir() {
        let (apg_root, repo, wt) = plan_store_fixture("split-no-phantom");
        let store_dir = specs::plan_store_dir(&apg_root);
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D1".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T1".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".to_string(),
                number: 2,
                title: "P2".to_string(),
                deliverable: "D2".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-02.task-1".to_string(),
                title: "T2".to_string(),
                status: "pending".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-02.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        store::save_store(&apg_root, "foo", &records).unwrap();
        assert!(
            store_dir.join("phase-2.jsonl").exists() && store_dir.join("tasks-2.jsonl").exists(),
            "the second phase starts with both files"
        );

        let out = testutil::spawn_apg(&["plan", "phase", "rm", "foo", "2", "--force"], &wt);
        assert!(
            out.status.success(),
            "rm phase: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after = store_snapshot(&apg_root);
        assert!(
            !after.contains_key(&store_dir.join("phase-2.jsonl")),
            "the removed phase leaves no phase-2.jsonl phantom"
        );
        assert!(
            !after.contains_key(&store_dir.join("tasks-2.jsonl")),
            "the removed phase leaves no tasks-2.jsonl phantom"
        );
        assert!(
            !String::from_utf8_lossy(&after[&store_dir.join("progress.jsonl")])
                .contains("phase-02"),
            "the removed phase leaves no progress line"
        );
        let recs = load_plan(&apg_root, "foo").unwrap();
        assert!(
            recs.iter()
                .any(|r| matches!(r, Record::PlanPhase { number: 1, .. })),
            "the surviving phase still loads"
        );
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r, Record::PlanPhase { number: 2, .. })),
            "the removed phase is gone"
        );
        assert!(
            recs.iter().any(
                |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1")
            ),
            "the surviving phase's task still loads"
        );

        // Emptying the last phase removes the store directory.
        let out = testutil::spawn_apg(&["plan", "phase", "rm", "foo", "1", "--force"], &wt);
        assert!(
            out.status.success(),
            "rm last phase: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !store_dir.exists(),
            "a fully emptied plan leaves no store directory"
        );

        testutil::remove(&repo);
    }

    /// E2E, phase-4 parity: a plan with phases 1, 2 and 10 and tasks 1, 2 and 10
    /// renders and lists in numeric order — never 1, 10, 2 — and an edit to the
    /// middle phase never reorders anything.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/process); run via cargo test-e2e"]
    fn split_store_renders_numeric_phase_and_task_order_past_ten() {
        let (apg_root, repo, _wt) = plan_store_fixture("split-order");
        let mut records = Vec::new();
        for n in [10u32, 1, 2] {
            records.push(Record::PlanPhase {
                fqn: format!("foo/plan.phase-{n:02}"),
                number: n,
                title: format!("P{n}"),
                deliverable: format!("D{n}"),
                status: "pending".to_string(),
                completion: None,
            });
        }
        // Tasks 1, 2 and 10 under phase 1, seeded out of order.
        for k in [10u32, 1, 2] {
            let task = format!("foo/plan.phase-01.task-{k}");
            records.push(Record::Task {
                fqn: task.clone(),
                title: format!("T{k}"),
                status: "pending".to_string(),
            });
            records.push(Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: task,
                properties: layers::NodeProperties::default(),
            });
        }
        store::save_store(&apg_root, "foo", &records).unwrap();

        let render = || {
            let out = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &repo.root);
            assert!(
                out.status.success(),
                "render must succeed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let section_order = |stdout: &str| -> Vec<u32> {
            let mut positioned: Vec<(usize, u32)> = [1u32, 2, 10]
                .iter()
                .map(|n| {
                    let needle = format!("## Phase {n} [unreviewed]");
                    let at = stdout.find(needle.as_str()).unwrap_or_else(|| {
                        panic!("render must carry the `{needle}` section:\n{stdout}")
                    });
                    (at, *n)
                })
                .collect();
            positioned.sort_unstable_by_key(|(at, _)| *at);
            positioned.into_iter().map(|(_, n)| n).collect()
        };
        let table_phase_order = |stdout: &str| -> Vec<String> {
            stdout
                .lines()
                .filter(|l| l.starts_with("| "))
                .skip(1)
                .filter_map(|l| l.split('|').nth(1))
                .map(|cell| cell.trim().to_string())
                .collect()
        };
        let task_fqns = |stdout: &str| -> Vec<String> {
            stdout
                .lines()
                .filter_map(|l| l.strip_prefix("- [ ] `"))
                .filter_map(|rest| rest.split('`').next().map(str::to_string))
                .collect()
        };

        let first = render();
        assert_eq!(
            section_order(&first),
            vec![1, 2, 10],
            "phase sections must follow numeric order (Phase 10 after Phase 2):\n{first}"
        );
        assert_eq!(
            table_phase_order(&first),
            vec!["1", "2", "10"],
            "the phase table must follow numeric order:\n{first}"
        );
        assert_eq!(
            task_fqns(&first),
            vec![
                "foo/plan.phase-01.task-1".to_string(),
                "foo/plan.phase-01.task-2".to_string(),
                "foo/plan.phase-01.task-10".to_string(),
            ],
            "tasks must follow numeric order (task-10 after task-2):\n{first}"
        );
        let listed: Vec<u32> = load_plan(&apg_root, "foo")
            .unwrap()
            .iter()
            .filter_map(|r| match r {
                Record::PlanPhase { number, .. } => Some(*number),
                _ => None,
            })
            .collect();
        assert_eq!(listed, vec![1, 2, 10], "the store lists phases numerically");

        // Editing the middle phase renders in place and never reorders.
        let mut recs = load_plan(&apg_root, "foo").unwrap();
        for r in &mut recs {
            if let Record::PlanPhase {
                number: 2,
                title,
                deliverable,
                ..
            } = r
            {
                *title = "P2 (edited)".to_string();
                *deliverable = "D2 (edited)".to_string();
            }
        }
        store::save_store(&apg_root, "foo", &recs).unwrap();
        let after = render();
        assert_eq!(
            section_order(&after),
            vec![1, 2, 10],
            "an edit to the middle phase must not reorder the sections:\n{after}"
        );
        assert_eq!(
            table_phase_order(&after),
            vec!["1", "2", "10"],
            "an edit to the middle phase must not reorder the table:\n{after}"
        );
        assert!(
            after.contains("| 2 | pending | none | plan | D2 (edited) |  |"),
            "the edited middle phase renders in place:\n{after}"
        );

        testutil::remove(&repo);
    }

    /// E2E, phase-4 parity: one plan per worktree — two projects' worktrees each
    /// read their own store, the default checkout carries none, and a task
    /// authored in one worktree is absent from the other's store.
    #[test]
    #[ignore = "e2e tier: real I/O (two scratch worktrees/plan store/process); run via cargo test-e2e"]
    fn split_store_is_one_plan_per_worktree() {
        let repo = Repo::new("split-one-plan-per-wt");
        let foo_wt = repo.start_project("foo");
        register_project(&repo, "foo");
        let bar_wt = repo.start_project("bar");
        register_project(&repo, "bar");

        let seed = |project: &str, label: &str| -> Vec<Record> {
            let phase = format!("{project}/plan.phase-01");
            let task = format!("{project}/plan.phase-01.task-1");
            vec![
                Record::PlanPhase {
                    fqn: phase.clone(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: label.to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: task.clone(),
                    title: format!("{label} task"),
                    status: "pending".to_string(),
                },
                Record::Contains {
                    from: phase,
                    to: task,
                    properties: layers::NodeProperties::default(),
                },
            ]
        };
        let foo_records = seed("foo", "foo deliverable");
        let bar_records = seed("bar", "bar deliverable");
        store::save_store(&repo.apg_root(), "foo", &foo_records).unwrap();
        store::save_store(&repo.apg_root(), "bar", &bar_records).unwrap();

        assert!(
            specs::plan_store_dir(&foo_wt.join(specs::LAYOUT)).exists(),
            "foo's store lives in foo's worktree"
        );
        assert!(
            specs::plan_store_dir(&bar_wt.join(specs::LAYOUT)).exists(),
            "bar's store lives in bar's worktree"
        );
        assert!(
            !specs::plan_store_dir(&repo.apg_root()).exists(),
            "the default checkout carries no plan store"
        );

        // Each worktree renders its own store's content.
        let foo_out = testutil::spawn_apg(&["plan", "render", "foo", "--out", "-"], &foo_wt);
        assert!(
            foo_out.status.success(),
            "render foo: {}",
            String::from_utf8_lossy(&foo_out.stderr)
        );
        let foo_stdout = String::from_utf8_lossy(&foo_out.stdout);
        assert!(foo_stdout.contains("foo deliverable"), "{foo_stdout}");
        assert!(!foo_stdout.contains("bar deliverable"), "{foo_stdout}");
        let bar_out = testutil::spawn_apg(&["plan", "render", "bar", "--out", "-"], &bar_wt);
        assert!(
            bar_out.status.success(),
            "render bar: {}",
            String::from_utf8_lossy(&bar_out.stderr)
        );
        let bar_stdout = String::from_utf8_lossy(&bar_out.stdout);
        assert!(bar_stdout.contains("bar deliverable"), "{bar_stdout}");
        assert!(!bar_stdout.contains("foo deliverable"), "{bar_stdout}");

        // A task added in foo is absent from bar's store.
        let mut foo_records = foo_records;
        foo_records.push(Record::Task {
            fqn: "foo/plan.phase-01.task-2".to_string(),
            title: "second".to_string(),
            status: "pending".to_string(),
        });
        foo_records.push(Record::Contains {
            from: "foo/plan.phase-01".to_string(),
            to: "foo/plan.phase-01.task-2".to_string(),
            properties: layers::NodeProperties::default(),
        });
        store::save_store(&repo.apg_root(), "foo", &foo_records).unwrap();
        let foo_loaded = store::load_store(&repo.apg_root(), "foo").unwrap();
        assert!(
            foo_loaded.iter().any(
                |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-2")
            ),
            "foo carries its second task"
        );
        let bar_loaded = store::load_store(&repo.apg_root(), "bar").unwrap();
        assert!(
            !bar_loaded
                .iter()
                .any(|r| matches!(r, Record::Task { fqn, .. } if fqn.starts_with("foo/"))),
            "bar's store carries no foo task"
        );
        assert_eq!(
            bar_loaded
                .iter()
                .filter(|r| matches!(r, Record::Task { .. }))
                .count(),
            1,
            "bar keeps only its own task"
        );

        testutil::remove(&repo);
    }
}
