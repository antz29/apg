mod common;

use apg::artifacts::*;
use apg::git;
use apg::graph::{Graph, Location, Node, NodeKind};
use apg::layers::{self, Layer, NodeProperties};
use apg::load;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo};
use common::wt_commit_paths;
use lbug::{Connection, Database};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A real project context (R4): a git repo whose worktree `foo` on branch
/// `foo` carries a real `apg/.trans/db.lbug` code graph plus a fresh
/// scan_meta. Returns `(wt_apg_root, repo, wt_root)`. Tags are
/// module-prefixed so parallel tests in other modules never collide on a
/// temp dir.
fn project_fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("artifacts-{name}"));
    let wt = repo.start_project("foo");
    db_at(&wt);
    let wt_apg = wt.join(specs::LAYOUT);
    testutil::write_scan_meta(
        &wt_apg,
        Some(&repo.head_sha()),
        true,
        "2026-09-07T00:00:00Z",
    );
    (wt_apg, repo, wt)
}

/// Registers the fixture checkout's built-in `main` row and `project` at its
/// linked worktree in the main checkout's live project registry —
/// the rows `apg init` + `apg project start` write, which the plan store's
/// named-project resolution (`plan_cmd::envelope::project_apg_root`, read by
/// `store::save_store`/`load_store`) and the session's project-id derivation
/// require. The raw git2 worktree fixture does not register itself.
fn register_project(repo: &Repo, project: &str) {
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut main = apg::registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
    main.branch = Some("main".to_string());
    registry.put(&main).unwrap();
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).unwrap();
}

/// Builds a real DB + load files under `dir/apg` (used by `project_fixture`
/// — the git-aware fixtures init the repo around the worktree first). The
/// schema half is the process [`testutil::schema_db_at`] template; only the
/// rows come from the load files.
fn db_at(dir: &Path) {
    std::fs::create_dir_all(dir.join("apg").join(specs::TRANS)).unwrap();
    std::fs::create_dir_all(dir.join("apg").join("specs")).unwrap();
    let mut g = Graph::default();
    g.nodes.insert(
        "github.com/x/y".to_string(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(
        "/abs/store.go".to_string(),
        Node {
            kind: NodeKind::File,
            location: Some(Location {
                path: "/abs/store.go".into(),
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
                path: "/abs/store.go".into(),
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
        .insert(("github.com/x/y".to_string(), "/abs/store.go".to_string()));
    g.contains.insert((
        "/abs/store.go".to_string(),
        "github.com/x/y.Store".to_string(),
    ));
    let ldir = dir.join("apg").join(specs::TRANS).join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    load::build_load_files(&g, &ldir).unwrap();
    let db = testutil::schema_db_at(&dir.join("apg").join(specs::TRANS).join("db.lbug"));
    let conn = Connection::new(&db).unwrap();
    load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);
}

/// The committed baseline records for the `foo` project: a transient phase
/// with one healthy note (Details → code). The funnel's durable spec/note
/// halves are gone — it now serves the `.trans` plan/review writers only.
fn baseline_records() -> Vec<Record> {
    vec![
        Record::PlanPhase {
            fqn: "foo/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            completion: None,
        },
        Record::Note {
            fqn: "foo/note-1".into(),
            body: "first".into(),
            kind: "background".into(),
            properties: NodeProperties::default(),
        },
        Record::Details {
            from: "foo/note-1".into(),
            to: "github.com/x/y.Store".into(),
            properties: NodeProperties::default(),
        },
    ]
}

/// Note nodes with no incident `Details` edge — the orphan residue a failed
/// write-through used to leave behind.
fn orphan_notes(db: &ArtifactDb) -> i64 {
    let total = count(&db.db, "MATCH (n:Note) RETURN count(*)");
    let with_edge = count(
        &db.db,
        "MATCH (n:Note)-[:Details]->() RETURN count(DISTINCT n)",
    );
    total - with_edge
}

/// Normalize a node set into the durable read order: nodes by
/// `(layer, node_type, name)`, each node's out edges by `(kind, target)` and in
/// edges by `(kind, source)`.
fn normalize_node_files(mut nodes: Vec<layers::NodeFile>) -> Vec<layers::NodeFile> {
    for node in &mut nodes {
        node.out
            .sort_by(|a, b| (&a.kind, &a.target).cmp(&(&b.kind, &b.target)));
        node.in_edges
            .sort_by(|a, b| (&a.kind, &a.source).cmp(&(&b.kind, &b.source)));
    }
    nodes.sort_by(|a, b| (&a.layer, &a.node_type, &a.name).cmp(&(&b.layer, &b.node_type, &b.name)));
    nodes
}

/// The durable node-file read must round-trip `expected` exactly, in canonical
/// order: bodies, every property key (arbitrary, empty-valued, and an
/// `Entity`'s `kind`), and both edge halves with their properties.
fn assert_lossless_round_trip(reconstructed: &[layers::NodeFile], expected: &[layers::NodeFile]) {
    let reconstructed = normalize_node_files(reconstructed.to_vec());
    let expected = normalize_node_files(expected.to_vec());
    assert_eq!(
        reconstructed, expected,
        "the durable node-file read must round-trip the authored node set exactly"
    );
}

/// Every regular file under `dir` as `(path relative to `dir`, bytes)`, sorted —
/// the byte-identity snapshot the forced-scan acceptance test compares before
/// and after the rebuild.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((
                    p.strip_prefix(dir).unwrap().to_string_lossy().into_owned(),
                    std::fs::read(&p).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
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

/// e2e tier -- real I/O: every test here builds a real project context
/// (git worktree + `db.lbug`), writes node files/JSONL on disk or spawns the
/// `apg` binary. Each is `#[ignore]`d, so a plain `cargo test` never runs
/// one; the only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn illegal_details_pair_is_projected_away_not_a_binder_error() {
        let (apg_root, repo, _wt) = project_fixture("orphan");
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let baseline = baseline_records();

        // A healthy committed state, write-through.
        write_jsonl_and_reingest(&apg_root, &path, "foo", &baseline).unwrap();
        {
            let db = ArtifactDb::open_read_only(&apg_root).unwrap();
            assert!(db.has_node("foo/note-1"));
            assert_eq!(orphan_notes(&db), 0);
        }

        // A note whose Details edge targets another Note — a pair the Details
        // rel table does NOT declare. The schema-pair guard projects the
        // illegal pair away (the same bucketing the scan load path applies),
        // so the write-through succeeds and the DB projection matches what a
        // fresh scan would produce (the note node lands, the impossible edge
        // never materializes).
        let mut mutated = baseline.clone();
        mutated.push(Record::Note {
            fqn: "foo/note-2".into(),
            body: "poison".into(),
            kind: "background".into(),
            properties: NodeProperties::default(),
        });
        mutated.push(Record::Details {
            from: "foo/note-2".into(),
            to: "foo/note-1".into(),
            properties: NodeProperties::default(),
        });
        write_jsonl_and_reingest(&apg_root, &path, "foo", &mutated).unwrap();

        // The JSONL committed (the note record is durable truth).
        assert_eq!(specs::read_jsonl::<Record>(&path).unwrap(), mutated);
        // No temp residue next to the committed JSONL.
        let leftovers: Vec<_> = specs::jsonl_files(&apg_root.join(specs::TRANS).join("plans"))
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp residue: {leftovers:?}");

        // The DB projection: the note node lands, the undeclared Details edge
        // does not (identical to the scan load path's pair bucketing).
        let db = ArtifactDb::open_read_only(&apg_root).unwrap();
        assert!(db.has_node("foo/note-2"));
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Note {fqn: 'foo/note-2'})-[:Details]->() RETURN count(*)")
            .unwrap()
            .to_string();
        assert!(
            out.lines().last() == Some("0"),
            "illegal pair must be projected away: {out}"
        );
        // The prior healthy edge survived the re-merge.
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Note {fqn: 'foo/note-1'})-[:Details]->(:Struct) RETURN count(*)")
            .unwrap()
            .to_string();
        assert!(out.lines().last() == Some("1"), "healthy edge: {out}");
        drop(db);

        testutil::remove(&repo);
    }

    /// The plan re-merge write-through (`node_merge` → `MERGE SET`) carries the
    /// Task edge model too: a task written as a title+status record plus its
    /// assignment and per-kind operation edges lands a `Task` row carrying only
    /// fqn/title/status, with the matching `AssignedTo`/`Implements`/`Target`
    /// and per-kind operation rel rows joining the Agent, Component and
    /// live/planned code nodes the records name. A phase re-merge writes no
    /// `completion` cell: the column is scan-projected, so re-merging the phase
    /// record over a stored verdict leaves that column untouched.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn write_through_projects_task_verb_fields() {
        let (apg_root, repo, _wt) = project_fixture("task-verb");
        // The live code nodes the operation edges name that the fixture's
        // scanned code does not carry: the Function (the Module/File/Struct are
        // the fixture's scanned code). Both are code kinds, so seeding them
        // leaves the DB's authored/transient digest untouched.
        {
            let db = Database::new(
                apg_root.join(specs::TRANS).join("db.lbug"),
                testutil::fixture_db_config(),
            )
            .unwrap();
            let conn = Connection::new(&db).unwrap();
            for q in [
                "MERGE (n:Agent {fqn: 'agent.go-frontend-implementer'})",
                "MERGE (n:Function {fqn: 'github.com/x/y.Store.build'})",
            ] {
                conn.query(q).unwrap();
            }
        }

        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let task = "foo/plan.phase-01.task-1".to_string();
        let mut recs = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: String::new(),
                status: "pending".into(),
                completion: None,
            },
            // The durable Component the task's `implements` edge joins — it is
            // part of the record set the merge projects, like the assignment.
            Record::Component {
                fqn: "solution.component.order-handler".into(),
                name: "order-handler".into(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            // The task's own storage is title+status alone; its assignment, the
            // Component it implements and the code it touches are edges.
            Record::Task {
                fqn: task.clone(),
                title: "Edge model".into(),
                status: "pending".into(),
            },
            Record::AssignedTo {
                from: task.clone(),
                to: "agent.go-frontend-implementer".into(),
            },
            Record::Implements {
                from: task.clone(),
                to: "solution.component.order-handler".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: task.clone(),
                properties: NodeProperties::default(),
            },
        ];
        // One full per-kind operation family: a create to a planned
        // destination, modify/delete to the live node, and move/rename to the
        // live source plus a `target` edge to the matching planned
        // destination.
        for (fqn, kind) in [
            ("github.com/x/y.new", "module"),
            ("github.com/x/y.moved", "module"),
            ("github.com/x/y.renamed", "module"),
            ("/new/store.go", "file"),
            ("/moved/store.go", "file"),
            ("/renamed/store.go", "file"),
            ("github.com/x/y.New", "struct"),
            ("github.com/x/y.Moved", "struct"),
            ("github.com/x/y.Renamed", "struct"),
            ("github.com/x/y.New.build", "function"),
            ("github.com/x/y.Moved.build", "function"),
            ("github.com/x/y.Renamed.build", "function"),
        ] {
            recs.push(Record::PlannedNode {
                fqn: fqn.into(),
                kind: kind.into(),
                name: String::new(),
                parent: String::new(),
            });
        }
        recs.extend([
            Record::ModuleCreate {
                from: task.clone(),
                to: "github.com/x/y.new".into(),
            },
            Record::ModuleModify {
                from: task.clone(),
                to: "github.com/x/y".into(),
            },
            Record::ModuleDelete {
                from: task.clone(),
                to: "github.com/x/y".into(),
            },
            Record::ModuleMove {
                from: task.clone(),
                to: "github.com/x/y".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "github.com/x/y.moved".into(),
            },
            Record::ModuleRename {
                from: task.clone(),
                to: "github.com/x/y".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "github.com/x/y.renamed".into(),
            },
            Record::FileCreate {
                from: task.clone(),
                to: "/new/store.go".into(),
            },
            Record::FileModify {
                from: task.clone(),
                to: "/abs/store.go".into(),
            },
            Record::FileDelete {
                from: task.clone(),
                to: "/abs/store.go".into(),
            },
            Record::FileMove {
                from: task.clone(),
                to: "/abs/store.go".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "/moved/store.go".into(),
            },
            Record::FileRename {
                from: task.clone(),
                to: "/abs/store.go".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "/renamed/store.go".into(),
            },
            Record::StructCreate {
                from: task.clone(),
                to: "github.com/x/y.New".into(),
            },
            Record::StructModify {
                from: task.clone(),
                to: "github.com/x/y.Store".into(),
            },
            Record::StructDelete {
                from: task.clone(),
                to: "github.com/x/y.Store".into(),
            },
            Record::StructMove {
                from: task.clone(),
                to: "github.com/x/y.Store".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "github.com/x/y.Moved".into(),
            },
            Record::StructRename {
                from: task.clone(),
                to: "github.com/x/y.Store".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "github.com/x/y.Renamed".into(),
            },
            Record::FunctionCreate {
                from: task.clone(),
                to: "github.com/x/y.New.build".into(),
            },
            Record::FunctionModify {
                from: task.clone(),
                to: "github.com/x/y.Store.build".into(),
            },
            Record::FunctionDelete {
                from: task.clone(),
                to: "github.com/x/y.Store.build".into(),
            },
            Record::FunctionMove {
                from: task.clone(),
                to: "github.com/x/y.Store.build".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "github.com/x/y.Moved.build".into(),
            },
            Record::FunctionRename {
                from: task.clone(),
                to: "github.com/x/y.Store.build".into(),
            },
            Record::Target {
                from: task.clone(),
                to: "github.com/x/y.Renamed.build".into(),
            },
        ]);

        write_jsonl_and_reingest(&apg_root, &path, "foo", &recs).unwrap();

        // The fixture's direct write-handle assertions below need the live
        // session closed under session.lock first.
        let _guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
        let db = ArtifactDb::open(&apg_root).unwrap();

        // The Task row carries fqn/title/status only; the retired properties
        // have no column, so their old query shapes no longer bind.
        let out = db
            .q("MATCH (t:Task) RETURN t.fqn, t.title, t.status")
            .unwrap();
        assert!(
            out.contains("foo/plan.phase-01.task-1")
                && out.contains("Edge model")
                && out.contains("pending"),
            "write-through task row: {out}"
        );
        for retired in ["t.kind", "t.tier", "t.verb", "t.target", "t.new_fqn"] {
            let q = format!("MATCH (t:Task) RETURN {retired}");
            assert!(
                db.q(&q).is_err(),
                "the retired task property `{retired}` must not bind"
            );
        }

        // The assignment and implementation edges join the Agent/Component.
        let out = db
            .q("MATCH (t:Task)-[:AssignedTo]->(a:Agent) RETURN t.fqn, a.fqn")
            .unwrap();
        assert!(
            out.contains("foo/plan.phase-01.task-1")
                && out.contains("agent.go-frontend-implementer"),
            "assigned-to row: {out}"
        );
        let out = db
            .q("MATCH (t:Task)-[:Implements]->(c:Component) RETURN c.fqn")
            .unwrap();
        assert!(
            out.contains("solution.component.order-handler"),
            "implements row: {out}"
        );

        // Every per-kind operation rel table projects its row, joining the
        // live or planned code node the record names.
        for (table, target) in [
            ("ModuleCreate", "github.com/x/y.new"),
            ("ModuleModify", "github.com/x/y"),
            ("ModuleDelete", "github.com/x/y"),
            ("ModuleMove", "github.com/x/y"),
            ("ModuleRename", "github.com/x/y"),
            ("FileCreate", "/new/store.go"),
            ("FileModify", "/abs/store.go"),
            ("FileDelete", "/abs/store.go"),
            ("FileMove", "/abs/store.go"),
            ("FileRename", "/abs/store.go"),
            ("StructCreate", "github.com/x/y.New"),
            ("StructModify", "github.com/x/y.Store"),
            ("StructDelete", "github.com/x/y.Store"),
            ("StructMove", "github.com/x/y.Store"),
            ("StructRename", "github.com/x/y.Store"),
            ("FunctionCreate", "github.com/x/y.New.build"),
            ("FunctionModify", "github.com/x/y.Store.build"),
            ("FunctionDelete", "github.com/x/y.Store.build"),
            ("FunctionMove", "github.com/x/y.Store.build"),
            ("FunctionRename", "github.com/x/y.Store.build"),
        ] {
            let out = db
                .q(&format!("MATCH (t:Task)-[:{table}]->(n) RETURN n.fqn"))
                .unwrap();
            assert!(out.contains(target), "{table} row: {out}");
        }

        // Every move/rename destination lands on the `target` rel table.
        let out = db.q("MATCH (t:Task)-[:Target]->(n) RETURN n.fqn").unwrap();
        for dest in [
            "github.com/x/y.moved",
            "github.com/x/y.renamed",
            "/moved/store.go",
            "/renamed/store.go",
            "github.com/x/y.Moved",
            "github.com/x/y.Renamed",
            "github.com/x/y.Moved.build",
            "github.com/x/y.Renamed.build",
        ] {
            assert!(out.contains(dest), "target destination `{dest}`: {out}");
        }

        // The phase record carries no `completion` property in `node_merge`: the
        // column is the scan-projected verdict, so re-merging the phase record
        // over a stored value must leave that column untouched rather than
        // defaulting it. Seed the projected cell, re-run the same re-merge the
        // write-through applies, and assert the stored verdict survives.
        db.q("MATCH (n:PlanPhase {fqn: 'foo/plan.phase-01'}) SET n.completion = 'true'")
            .unwrap();
        {
            let conn = db.conn().unwrap();
            db.merge_records(&conn, &recs).unwrap();
        }
        let out = db
            .q("MATCH (n:PlanPhase {fqn: 'foo/plan.phase-01'}) RETURN n.completion")
            .unwrap();
        assert_eq!(
            out.lines().last().map(str::trim),
            Some("true"),
            "the scan-projected completion must survive the phase re-merge: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    /// The four Implementation kinds a code FQN **records in `db.lbug`** are
    /// what a caller materialises it at — one row of each kind
    /// (module, file, struct, function) is present, and the recorded kinds are
    /// exactly those four (no other kind is invented).
    ///
    /// The fixture is a REAL database: a hermetic scan of a scratch repo
    /// (`testutil::project_with_db`) whose payload declares a module, a struct,
    /// a function and a file. `PreviousScan::capture` reads the recorded kinds
    /// from that database alone — this test writes and parses no `graph.jsonl`
    /// export.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn code_kinds_from_export_reads_the_four_implementation_types() {
        let (repo, wt, wt_apg) = testutil::project_with_db("kinds-four-kinds");

        // One function row on top of the fixture payload (module + struct +
        // file): the recorded kinds must span all four Implementation labels.
        let seed = wt.join("code/seed.scan.jsonl");
        let mut payload = testutil::code_payload("fixture.mod", "/abs/store.go", &["Store"]);
        payload.push_str(&testutil::function_line(
            "n4",
            "fixture.mod",
            "Lookup",
            "/abs/store.go",
        ));
        payload.push('\n');
        std::fs::write(&seed, payload).unwrap();
        testutil::wt_commit(&wt, &["code/seed.scan.jsonl"], "function payload");
        testutil::scan_checkout(&wt).unwrap();

        let snapshot = PreviousScan::capture(&wt_apg).expect("a clean scanned database captures");

        let kinds: BTreeSet<&str> = snapshot.kinds.values().map(String::as_str).collect();
        assert_eq!(
            kinds,
            BTreeSet::from(["module", "file", "struct", "function"]),
            "the database records exactly the four Implementation kinds: {:?}",
            snapshot.kinds
        );
        for (fqn, kind) in [
            ("go.fixture.mod", "module"),
            ("/abs/store.go", "file"),
            ("go.fixture.mod.Store", "struct"),
            ("go.fixture.mod.Lookup", "function"),
        ] {
            assert_eq!(
                snapshot.kinds.get(fqn).map(String::as_str),
                Some(kind),
                "{fqn} must record its Implementation kind: {:?}",
                snapshot.kinds
            );
        }

        testutil::remove(&repo);
    }

    /// The Implementation kind a code FQN **records in the previous
    /// `db.lbug`** is what a caller materialises it at — a planned
    /// row keeps its own label's kind (`struct`) and never falls back to
    /// `module` — and an FQN the database does not record stays **absent** from
    /// the map, so no `module` kind is invented for it.
    ///
    /// The fixture is a REAL database: a hermetic scan of a scratch repo
    /// (`testutil::project_with_db`) whose plan store declares one planned
    /// Struct, which the scan projects as a `status = planned` code row in
    /// `apg/.trans/db.lbug`. `PreviousScan::capture` reads the recorded kinds
    /// from that database alone — this test writes and parses no
    /// `graph.jsonl` export.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn code_kinds_from_export_prefers_the_recorded_planned_kind_over_the_module_fallback() {
        let (repo, wt, wt_apg) = testutil::project_with_db("kinds-from-db");

        // The plan store's declaration: the next scan projects it as a
        // `status = planned` Struct row in `db.lbug`. Its `parent` is the
        // scanned module FQN, so the Contains edge resolves.
        let planned_fqn = "go.fixture.mod.Future";
        specs::write_jsonl(
            &specs::plan_jsonl_path(&wt_apg, "foo"),
            &[Record::PlannedNode {
                fqn: planned_fqn.to_string(),
                kind: "struct".to_string(),
                name: "Future".to_string(),
                parent: "go.fixture.mod".to_string(),
            }],
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();

        // The fixture's recorded state is the database alone: no export is
        // written, and none is read below.
        assert!(
            !wt_apg.join(specs::TRANS).join("graph.jsonl").exists(),
            "the fixture carries no graph.jsonl export"
        );

        let snapshot = PreviousScan::capture(&wt_apg).expect("a clean scanned database captures");

        assert_eq!(
            snapshot.kinds.get(planned_fqn).map(String::as_str),
            Some("struct"),
            "the planned row's recorded kind wins — the FQN is not materialised at `module`"
        );
        assert!(
            snapshot.planned.contains(planned_fqn),
            "the recorded row is the planned one: {:?}",
            snapshot.planned
        );
        assert!(
            !snapshot.kinds.contains_key("go.fixture.mod.Gone"),
            "an FQN the database does not record stays absent — no `module` kind is invented"
        );

        testutil::remove(&repo);
    }

    /// A durable write is one `--durable` session write: the session applies the
    /// change to its held database at once and its durable step writes the node
    /// file, lands exactly ONE commit and refreshes the Scan row before the
    /// command returns — there is no buffer and no save step. A separate
    /// `apg query` client attached to the live session sees the mutation as soon
    /// as the writer returns, and a later read-only query commits nothing and
    /// leaves the node file byte-identical while the session stays live.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn per_invocation_write_is_committed_once_and_immediately_projected() {
        let (wt_apg, repo, wt) = project_fixture("per-invocation-write");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        let before = testutil::commit_count(&wt);

        // The `--durable` session write completes its durable step — node files,
        // exactly one commit, Scan-row refresh — before replying. The anchor is
        // a lone `global.constraint` (an unconstrained type, so the written
        // model is whole-model-valid at the SPEC §8.1 boundary).
        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "written-through",
            "--body",
            "lands in one invocation",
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

        // Durable on return: the node file is on disk and exactly one commit
        // landed — no save step exists to defer either.
        let node_file =
            layers::node_file_path(&wt_apg, Layer::Global, "constraint", "written-through");
        assert!(
            node_file.exists(),
            "the durable session write must write its node file to apg/layers/**"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before + 1,
            "the durable session write must land exactly one commit"
        );

        // Immediately projected: a separate `apg query` client attached to the
        // live session sees it.
        let q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.written-through'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            q.status.success(),
            "read-only query: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the write must be queryable as soon as its command returns"
        );

        // A later read-only query commits nothing and leaves the durable write
        // byte-identical — there is no buffer left to flush.
        let bytes = std::fs::read(&node_file).unwrap();
        let again = testutil::spawn_apg(
            &[
                "query",
                "MATCH (n:Constraint {fqn: 'global.constraint.written-through'}) RETURN count(n)",
            ],
            &wt,
        );
        assert!(
            again.status.success(),
            "{}",
            String::from_utf8_lossy(&again.stderr)
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before + 1,
            "a read-only query must make no commit"
        );
        assert_eq!(
            std::fs::read(&node_file).unwrap(),
            bytes,
            "a read-only query must leave the node file byte-identical"
        );

        // The worktree's live session stays live and discoverable.
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// Int: a forced mid-apply re-ingest failure rolls the projection back to
    /// the prior state and reports failure. The projection hook is a
    /// process-local thread-local, so the failure is injected at the in-process
    /// projection seam (`reingest_layers_on`) while the live session is closed
    /// under the rebuild guard; the durable file write lands FIRST
    /// (commit-then-project), so the committed JSONL holds the new state while
    /// the projection stays prior — the DB is deliberately behind the tree.
    /// The write gate compares the tree's content key against the recorded
    /// `Scan` row (never the DB's authored digest), so a `.trans`-only
    /// divergence does not stale the graph; a tracked-file edit moves the
    /// content key and the session-routed funnel refuses the next write until
    /// the edit is reverted and the DB is resynced; once level again, the
    /// committed state is reproducible.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn projection_apply_failure_rolls_back_and_reports() {
        let (apg_root, repo, wt) = project_fixture("projection-rollback");
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let baseline = baseline_records();
        write_jsonl_and_reingest(&apg_root, &path, "foo", &baseline).unwrap();

        let mut mutated = baseline.clone();
        mutated.push(Record::Note {
            fqn: "foo/note-2".into(),
            body: "second".into(),
            kind: "background".into(),
            properties: NodeProperties::default(),
        });
        mutated.push(Record::Details {
            from: "foo/note-2".into(),
            to: "github.com/x/y.Store".into(),
            properties: NodeProperties::default(),
        });

        {
            // Close the live session under session.lock so the in-process
            // write handle and the thread-local projection hook can run.
            let _guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
            specs::write_jsonl(&path, &mutated).unwrap();
            install_projection_hook(|| anyhow::bail!("forced mid-apply re-ingest failure"));
            let err = reingest_layers(&apg_root, &BTreeSet::new(), &mutated).unwrap_err();
            assert!(format!("{err:#}").contains("forced mid-apply"), "{err:#}");

            // The projection rolled back to the prior state.
            {
                let db = ArtifactDb::open_read_only(&apg_root).unwrap();
                assert_eq!(
                    count(&db.db, "MATCH (n:Note {fqn: 'foo/note-2'}) RETURN count(*)"),
                    0,
                    "the failed mutation must not leave a projected row"
                );
                assert_eq!(
                    count(&db.db, "MATCH (n:Note {fqn: 'foo/note-1'}) RETURN count(*)"),
                    1,
                    "the prior projection must survive the rollback"
                );
                assert_eq!(orphan_notes(&db), 0);
            }
            // The durable write landed FIRST: the committed JSONL is the new state.
            assert_eq!(specs::read_jsonl::<Record>(&path).unwrap(), mutated);
            let leftovers: Vec<_> = specs::jsonl_files(&apg_root.join(specs::TRANS).join("plans"))
                .into_iter()
                .filter(|p| p.extension().is_some_and(|e| e == "tmp"))
                .collect();
            assert!(leftovers.is_empty(), "temp residue: {leftovers:?}");
        }

        // Commit-then-project deliberately leaves the DB behind the committed
        // JSONL after the rollback. The write gate is content-key-only: it
        // compares the tree's content key to the recorded `Scan` row, so a
        // `.trans`-only divergence stays fresh and is not refused. A tracked-
        // file edit moves the content key, and the session-routed funnel then
        // REFUSES the next write-through with a stale refusal.
        let tracked = wt.join(".gitignore");
        let original = std::fs::read_to_string(&tracked).unwrap();
        std::fs::write(&tracked, format!("{original}# content-key move\n")).unwrap();
        let err = write_jsonl_and_reingest(&apg_root, &path, "foo", &mutated).unwrap_err();
        assert!(
            format!("{err:#}").contains("stale"),
            "a moved content key must refuse the next write: {err:#}"
        );
        std::fs::write(&tracked, original).unwrap();

        // Resync the fixture DB to the committed JSONL — the projection the
        // rolled-back attempt would have applied — so the tree and DB agree
        // again, then assert the failure was one-shot: the next apply reproduces
        // the committed state.
        {
            let _guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
            let db = ArtifactDb::open(&apg_root).unwrap();
            let conn = db.conn().unwrap();
            conn.query("BEGIN TRANSACTION").unwrap();
            db.merge_records(&conn, &mutated).unwrap();
            conn.query("COMMIT").unwrap();
        }
        write_jsonl_and_reingest(&apg_root, &path, "foo", &mutated).unwrap();
        {
            let db = ArtifactDb::open_read_only(&apg_root).unwrap();
            assert_eq!(
                count(&db.db, "MATCH (n:Note {fqn: 'foo/note-2'}) RETURN count(*)"),
                1,
                "the committed state must be reproducible"
            );
        }

        testutil::remove(&repo);
    }

    /// Acceptance: the next scan rebuilds `db.lbug` from source and every
    /// metadata mutation stays visible in the query index.
    ///
    /// The mutation is projected write-through first (immediately queryable),
    /// then the index is deleted and the real post-code scan leg re-run: the
    /// rebuilt DB is a fresh file carrying both the scanned code and the
    /// durable node-file mutation — no re-scan is needed for the metadata, and
    /// the scan never loses it.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn acceptance_next_scan_rebuilds_db_from_source_and_keeps_mutations_visible() {
        use std::os::unix::fs::MetadataExt;

        let (repo, wt, wt_apg) = testutil::project_with_db("accept-scan-rebuild");
        register_project(&repo, "foo");

        // A durable session write (drained through the durable barrier) lands
        // its node file and commit: immediately queryable with no scan. The
        // write gate's predecessor reviews are current first.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        layers::write_project(
            &wt_apg,
            &[layers::NodeFile {
                layer: "requirements".to_string(),
                node_type: "requirement".to_string(),
                name: "rebuilt".to_string(),
                body: "survives the rebuild".to_string(),
                properties: std::collections::BTreeMap::new(),
                out: Vec::new(),
                in_edges: Vec::new(),
            }],
            &[],
        )
        .unwrap();
        drain_session_durable(&wt_apg);
        {
            let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
            assert!(db.has_node("requirements.requirement.rebuilt"));
            // PHASE_09: the hermetic scan roots the frontend-emitted module
            // identity under its lang_switch id (`go` — testutil::scan_checkout),
            // so the scanned FQN is `go.fixture.mod.Store`.
            assert!(db.has_node("go.fixture.mod.Store"));
        }

        // The next scan REBUILDS `db.lbug` from source: close the live session
        // under session.lock, remove the index (a scan unlinks and recreates
        // it) and run the real post-code scan leg.
        let db_path = wt_apg.join(specs::TRANS).join("db.lbug");
        let inode_before = std::fs::metadata(&db_path).unwrap().ino();
        {
            let _guard = apg::session::RebuildGuard::acquire(&wt_apg).unwrap();
            std::fs::remove_file(&db_path).unwrap();
        }
        testutil::scan_checkout(&wt).unwrap();
        let inode_after = std::fs::metadata(&db_path).unwrap().ino();
        assert_ne!(
            inode_before, inode_after,
            "the scan must rebuild db.lbug as a fresh file"
        );

        // Every mutation remains visible in the rebuilt index, alongside the
        // freshly scanned code.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        assert!(
            db.has_node("requirements.requirement.rebuilt"),
            "the metadata mutation must survive the scan rebuild"
        );
        assert!(
            db.has_node("go.fixture.mod.Store"),
            "the scanned code must be rebuilt from source"
        );
        drop(db);

        testutil::remove(&repo);
    }

    /// The durable node-file set projected into a REAL `db.lbug`: the metadata
    /// nodes are written as node files, committed and projected by a real scan
    /// (the canonical `layers::ingest_tree` → `create_schema`/`build_load_files`
    /// path), and read back through the durable node-file read
    /// (`layers::read_existing_nodes`) plus direct database reads.
    ///
    /// This pins the subset the CURRENT columns carry: `body`, the projected
    /// typed property keys (`Requirement` `id`/`feature`, `Note` `kind`,
    /// `Container` `kind`, `Group` `attribute`/`root`, the `Constraint`'s
    /// authored metadata (`scope`) serialized in the properties column), and
    /// BOTH halves of every AUTHORED-pair edge. The code-targeted edge kinds
    /// (`implemented-by`, `details`) carry only the source's out half — a code
    /// identity has no node file. The serialized-properties column carries the
    /// authored `driven-by` edge property; the durable node-file read of the
    /// written set is asserted lossless (`assert_lossless_round_trip`).
    ///
    /// The live-session write-through contract is pinned over the same real
    /// `db.lbug`: each write is one session `write` request drained through the
    /// durable barrier, which writes exactly the affected node files, lands
    /// exactly ONE commit and applies the delta on the session's held handle — a
    /// code-target edge rewrites its source node file alone, an authored edge
    /// rewrites both endpoints, and a delete removes the removed identity's node
    /// file and rewrites exactly its authored neighbours. "Exactly" is measured
    /// from the durable tree (a before/after `apg/layers/**` snapshot), never
    /// from a change's own `writes` roster, so a write that reached another file
    /// fails here.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn durable_node_files_reconstruct_the_projected_columns_and_write_through_exactly() {
        let (repo, wt, wt_apg) = testutil::project_with_db("node-files-from-db");
        register_project(&repo, "foo");

        let props = |pairs: &[(&str, &str)]| -> layers::NodeProperties {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let out_edge =
            |kind: &str, target: &str, properties: layers::NodeProperties| layers::OutEdge {
                kind: kind.to_string(),
                target: target.to_string(),
                properties,
            };
        let in_edge =
            |kind: &str, source: &str, properties: layers::NodeProperties| layers::InEdge {
                kind: kind.to_string(),
                source: source.to_string(),
                properties,
            };

        // The `driven-by` edge carries an authored edge property on BOTH halves
        // (the pairing invariant demands identical properties); the current
        // schema has no rel property column, so the reconstruction must drop it.
        let drives_props = || props(&[("flavor", "context-map")]);

        // Each node carries exactly the typed metadata keys the schema projects.
        let requirement = layers::NodeFile {
            layer: "requirements".to_string(),
            node_type: "requirement".to_string(),
            name: "checkout".to_string(),
            body: "the checkout flow".to_string(),
            properties: props(&[("id", "REQ-1"), ("feature", "feature-checkout")]),
            out: Vec::new(),
            in_edges: vec![
                in_edge("requires", "requirements.stakeholder.customer", props(&[])),
                in_edge("driven-by", "domain.service.billing", drives_props()),
            ],
        };
        let stakeholder = layers::NodeFile {
            layer: "requirements".to_string(),
            node_type: "stakeholder".to_string(),
            name: "customer".to_string(),
            body: "the customer".to_string(),
            properties: props(&[("tier", "gold")]),
            out: vec![out_edge(
                "requires",
                "requirements.requirement.checkout",
                props(&[]),
            )],
            in_edges: Vec::new(),
        };
        let note = layers::NodeFile {
            layer: "implementation".to_string(),
            node_type: "note".to_string(),
            name: "note-1".to_string(),
            body: "a note".to_string(),
            properties: props(&[("kind", "background")]),
            // `details` names a single CODE identity (a code endpoint is
            // pairing-exempt): only this source's out half exists.
            out: vec![out_edge("details", "go.fixture.mod.Store", props(&[]))],
            in_edges: Vec::new(),
        };
        let group = layers::NodeFile {
            layer: "domain".to_string(),
            node_type: "group".to_string(),
            name: "core".to_string(),
            body: "the core domain".to_string(),
            properties: props(&[("attribute", "core"), ("root", "checkout")]),
            out: Vec::new(),
            in_edges: Vec::new(),
        };
        let service = layers::NodeFile {
            layer: "domain".to_string(),
            node_type: "service".to_string(),
            name: "billing".to_string(),
            body: "the billing service".to_string(),
            properties: props(&[("runtime", "rust")]),
            out: vec![out_edge(
                "driven-by",
                "requirements.requirement.checkout",
                drives_props(),
            )],
            in_edges: Vec::new(),
        };
        let container = layers::NodeFile {
            layer: "solution".to_string(),
            node_type: "container".to_string(),
            name: "api".to_string(),
            body: "the api service".to_string(),
            properties: props(&[("kind", "service")]),
            out: vec![out_edge(
                "contains",
                "solution.component.worker",
                props(&[]),
            )],
            in_edges: Vec::new(),
        };
        let component = layers::NodeFile {
            layer: "solution".to_string(),
            node_type: "component".to_string(),
            name: "worker".to_string(),
            body: "the worker component".to_string(),
            properties: props(&[("runtime", "rust")]),
            // A code endpoint: the target has no node file, so only this
            // source-side `out` half exists.
            out: vec![out_edge(
                "implemented-by",
                "go.fixture.mod.Store",
                props(&[]),
            )],
            in_edges: vec![in_edge("contains", "solution.container.api", props(&[]))],
        };
        let constraint = layers::NodeFile {
            layer: "requirements".to_string(),
            node_type: "constraint".to_string(),
            name: "local-rule".to_string(),
            body: "the local rule".to_string(),
            properties: props(&[("scope", "local")]),
            out: Vec::new(),
            in_edges: Vec::new(),
        };

        for node in [
            &requirement,
            &stakeholder,
            &note,
            &group,
            &service,
            &container,
            &component,
            &constraint,
        ] {
            layers::write_node(&wt_apg, node).unwrap();
        }
        // The seeded tree is committed so the worktree database the scan records
        // is fresh: the write-through contract below refuses a stale database.
        wt_commit_paths(&wt, &["apg/layers"], "seed the projected node set");
        // Project the durable tree into a real db.lbug through the real scan
        // path (the canonical schema/load projection).
        testutil::scan_checkout(&wt).unwrap();

        // The durable node-file read: the node-file set on disk.
        let nodes = layers::read_existing_nodes(&wt_apg).unwrap();

        // Only the durable authored nodes are reconstructed — the scanned code
        // and the transient rows are not durable node files.
        assert_eq!(nodes.len(), 8, "durable node files: {nodes:#?}");
        assert_lossless_round_trip(
            &nodes,
            &[
                requirement.clone(),
                stakeholder.clone(),
                note.clone(),
                group.clone(),
                service.clone(),
                container.clone(),
                component.clone(),
                constraint.clone(),
            ],
        );

        let find = |layer: &str, node_type: &str, name: &str| -> layers::NodeFile {
            nodes
                .iter()
                .find(|n| n.layer == layer && n.node_type == node_type && n.name == name)
                .cloned()
                .unwrap_or_else(|| {
                    panic!("the durable node-file read is missing `{layer}.{node_type}.{name}`")
                })
        };
        let out = |n: &layers::NodeFile, kind: &str, target: &str| -> layers::OutEdge {
            n.out
                .iter()
                .find(|e| e.kind == kind && e.target == target)
                .cloned()
                .unwrap_or_else(|| {
                    panic!(
                        "missing out edge `{kind}` -> `{target}` on `{}.{}.{}`",
                        n.layer, n.node_type, n.name
                    )
                })
        };
        let incoming = |n: &layers::NodeFile, kind: &str, source: &str| -> layers::InEdge {
            n.in_edges
                .iter()
                .find(|e| e.kind == kind && e.source == source)
                .cloned()
                .unwrap_or_else(|| {
                    panic!(
                        "missing in edge `{source}` -{kind}-> on `{}.{}.{}`",
                        n.layer, n.node_type, n.name
                    )
                })
        };

        // Body + the projected typed property keys, per node type.
        let r = find("requirements", "requirement", "checkout");
        assert_eq!(r.body, "the checkout flow");
        assert_eq!(
            r.properties,
            props(&[("id", "REQ-1"), ("feature", "feature-checkout")])
        );

        let n = find("implementation", "note", "note-1");
        assert_eq!(n.body, "a note");
        assert_eq!(n.properties, props(&[("kind", "background")]));

        let g = find("domain", "group", "core");
        assert_eq!(g.body, "the core domain");
        assert_eq!(
            g.properties,
            props(&[("attribute", "core"), ("root", "checkout")])
        );

        let c = find("solution", "container", "api");
        assert_eq!(c.body, "the api service");
        assert_eq!(c.properties, props(&[("kind", "service")]));

        let k = find("requirements", "constraint", "local-rule");
        assert_eq!(k.body, "the local rule");
        assert_eq!(k.properties, props(&[("scope", "local")]));

        // Both halves of `driven-by`, with the authored edge property intact: the
        // serialized-properties column carries it, and it feeds both halves.
        let drives_out = out(&service, "driven-by", "requirements.requirement.checkout");
        assert_eq!(
            drives_out.properties,
            drives_props(),
            "the serialized-properties column round-trips an edge property: {drives_out:?}"
        );
        let drives_in = incoming(&r, "driven-by", "domain.service.billing");
        assert_eq!(
            drives_in.properties,
            drives_props(),
            "the serialized-properties column round-trips an edge property: {drives_in:?}"
        );

        // Both halves of `requires`.
        out(
            &stakeholder,
            "requires",
            "requirements.requirement.checkout",
        );
        incoming(&r, "requires", "requirements.stakeholder.customer");

        // Both halves of `contains` Container → Component.
        out(&c, "contains", "solution.component.worker");
        incoming(&component, "contains", "solution.container.api");

        // `implemented-by`: only the source's out half (the code endpoint has no
        // node file to hold the in half).
        let implemented_out = out(&component, "implemented-by", "go.fixture.mod.Store");
        assert!(implemented_out.properties.is_empty());

        // `details` to a code identity: only the note's out half (mirrors
        // `implemented-by` — a code endpoint has no node file).
        let details_out = out(&n, "details", "go.fixture.mod.Store");
        assert!(details_out.properties.is_empty());

        // The database projection describes the same durable set: the typed
        // columns carry the authored metadata, and the serialized-properties
        // column carries the authored edge property.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        for fqn in [
            "requirements.requirement.checkout",
            "requirements.stakeholder.customer",
            "implementation.note.note-1",
            "domain.group.core",
            "domain.service.billing",
            "solution.container.api",
            "solution.component.worker",
            "requirements.constraint.local-rule",
        ] {
            assert!(db.has_node(fqn), "the database must describe `{fqn}`");
        }
        let row = db
            .q("MATCH (r:Requirement {fqn: 'requirements.requirement.checkout'}) RETURN r.body, r.id, r.feature")
            .unwrap();
        assert!(
            row.contains("the checkout flow")
                && row.contains("REQ-1")
                && row.contains("feature-checkout"),
            "Requirement projection: {row}"
        );
        let row = db
            .q("MATCH (n:Note {fqn: 'implementation.note.note-1'}) RETURN n.body, n.kind")
            .unwrap();
        assert!(
            row.contains("a note") && row.contains("background"),
            "Note projection: {row}"
        );
        let row = db
            .q("MATCH (g:DomainGroup {fqn: 'domain.group.core'}) RETURN g.body, g.attribute, g.root")
            .unwrap();
        assert!(
            row.contains("the core domain") && row.contains("core") && row.contains("checkout"),
            "DomainGroup projection: {row}"
        );
        let row = db
            .q("MATCH (c:Container {fqn: 'solution.container.api'}) RETURN c.body, c.kind")
            .unwrap();
        assert!(
            row.contains("the api service") && row.contains("service"),
            "Container projection: {row}"
        );
        // A key with no dedicated column (`Constraint.scope`) rides the
        // serialized-properties column.
        let row = db
            .q("MATCH (k:Constraint {fqn: 'requirements.constraint.local-rule'}) RETURN k.body, k.properties")
            .unwrap();
        assert!(
            row.contains("the local rule") && row.contains("\"scope\":\"local\""),
            "Constraint projection: {row}"
        );
        // The authored `driven-by` rel row carries the edge property, and both
        // endpoint rows resolve (the one DB row feeds both halves).
        let row = db
            .q("MATCH (:Service {fqn: 'domain.service.billing'})-[r:DrivenBy]->(:Requirement {fqn: 'requirements.requirement.checkout'}) RETURN r.properties")
            .unwrap();
        assert!(
            row.contains("\"flavor\":\"context-map\""),
            "DrivenBy projection: {row}"
        );
        let row = db
            .q("MATCH (:Stakeholder {fqn: 'requirements.stakeholder.customer'})-[:Requires]->(:Requirement {fqn: 'requirements.requirement.checkout'}) RETURN count(*)")
            .unwrap();
        assert_eq!(row.lines().last().map(str::trim), Some("1"), "{row}");
        let row = db
            .q("MATCH (:Container {fqn: 'solution.container.api'})-[:Contains]->(:Component {fqn: 'solution.component.worker'}) RETURN count(*)")
            .unwrap();
        assert_eq!(row.lines().last().map(str::trim), Some("1"), "{row}");
        let row = db
            .q("MATCH (:Component {fqn: 'solution.component.worker'})-[:SpecImplementedBy]->(x) RETURN x.fqn")
            .unwrap();
        assert!(row.contains("go.fixture.mod.Store"), "{row}");
        let row = db
            .q("MATCH (:Note {fqn: 'implementation.note.note-1'})-[:Details]->(x) RETURN x.fqn")
            .unwrap();
        assert!(row.contains("go.fixture.mod.Store"), "{row}");
        drop(db);

        // ------------------------------------------------------------------
        // The live-session write-through contract: one session `write` request,
        // drained through the durable barrier, writes exactly the affected node
        // files, lands exactly ONE commit, applies the delta on the session's
        // held handle and re-anchors the DB `Scan` row before returning.
        //
        // "Exactly the named files" is measured from the durable tree: a
        // before/after `apg/layers/**` snapshot, so a write that reached a
        // neighbour file fails here even when the code believed its write set
        // was the named one.
        let layers_root = wt_apg.join(layers::LAYERS_DIR);
        let snap =
            |root: &Path| -> BTreeMap<String, Vec<u8>> { snapshot(root).into_iter().collect() };
        let rel = |path: PathBuf| -> String {
            path.strip_prefix(&layers_root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let change = |kind: &str, argv: &[&str]| {
            let base = layers::read_existing_nodes(&wt_apg).unwrap();
            let args: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            apg::node_cmd::build_change_over(&base, &[], &wt_apg, kind, &args).unwrap()
        };

        // One session write, drained through the durable barrier: apply the
        // change, then assert exactly the named files changed and exactly one
        // single-parent commit landed carrying that delta.
        let apply = |kind: &str, argv: &[&str], changed: &[String], removed: &[String]| {
            let before = snap(&layers_root);
            let commits_before = testutil::commit_count(&wt);
            let head_before = git2::Repository::open(&wt)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string();
            let built = change(kind, argv);
            // Each apply's predecessor reviews must be current over the node
            // files the prior applies committed.
            testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
            layers::write_project(&wt_apg, &built.writes, &built.deletes).unwrap();
            drain_session_durable(&wt_apg);
            let after = snap(&layers_root);
            let changed_set: BTreeSet<String> = after
                .iter()
                .filter(|(p, b)| before.get(*p) != Some(*b))
                .map(|(p, _)| p.clone())
                .collect();
            assert_eq!(
                changed_set,
                changed.iter().cloned().collect::<BTreeSet<_>>(),
                "the write must rewrite exactly the named node files"
            );
            let removed_set: BTreeSet<String> = before
                .keys()
                .filter(|p| !after.contains_key(*p))
                .cloned()
                .collect();
            assert_eq!(
                removed_set,
                removed.iter().cloned().collect::<BTreeSet<_>>(),
                "the write must remove exactly the named node files"
            );
            assert_eq!(
                testutil::commit_count(&wt),
                commits_before + 1,
                "one drained session write must land exactly one commit"
            );
            let repo = git2::Repository::open(&wt).unwrap();
            let new_head = repo.head().unwrap().peel_to_commit().unwrap();
            assert_eq!(
                new_head.parent_count(),
                1,
                "the write commit is a normal single-parent commit"
            );
            assert_eq!(
                new_head.parent(0).unwrap().id().to_string(),
                head_before,
                "the write commit's parent must be the prior HEAD"
            );
            let prefix = format!("{}/{}", specs::LAYOUT, layers::LAYERS_DIR);
            let committed: BTreeSet<String> = repo
                .diff_tree_to_tree(
                    Some(&new_head.parent(0).unwrap().tree().unwrap()),
                    Some(&new_head.tree().unwrap()),
                    None,
                )
                .unwrap()
                .deltas()
                .filter_map(|delta| {
                    let path = delta.new_file().path()?;
                    let rel = path.strip_prefix(&prefix).ok()?;
                    Some(rel.to_string_lossy().into_owned())
                })
                .collect();
            let expected: BTreeSet<String> =
                changed.iter().chain(removed.iter()).cloned().collect();
            assert_eq!(
                committed, expected,
                "the one write commit must carry exactly the named files"
            );
        };

        // (1) A code-target write (`implemented-by` → a scanned code identity)
        // rewrites the source's node file alone: the code endpoint has no node
        // file.
        apply(
            "edge",
            &[
                "add",
                "implemented-by",
                "solution.component.worker",
                "go.fixture.mod",
            ],
            &[rel(layers::node_file_path(
                &wt_apg,
                Layer::Solution,
                "component",
                "worker",
            ))],
            &[],
        );

        // (2) An authored-edge write (`realises` Component → Service) rewrites
        // BOTH endpoint node files.
        apply(
            "edge",
            &[
                "add",
                "realises",
                "solution.component.worker",
                "domain.service.billing",
            ],
            &[
                rel(layers::node_file_path(
                    &wt_apg,
                    Layer::Solution,
                    "component",
                    "worker",
                )),
                rel(layers::node_file_path(
                    &wt_apg,
                    Layer::Domain,
                    "service",
                    "billing",
                )),
            ],
            &[],
        );

        // (3) A delete removes the removed identity's node file and rewrites
        // every authored neighbour whose edge half names it — and nothing else.
        apply(
            "node",
            &["rm", "requirements", "requirement", "checkout"],
            &[
                rel(layers::node_file_path(
                    &wt_apg,
                    Layer::Requirements,
                    "stakeholder",
                    "customer",
                )),
                rel(layers::node_file_path(
                    &wt_apg,
                    Layer::Domain,
                    "service",
                    "billing",
                )),
            ],
            &[rel(layers::node_file_path(
                &wt_apg,
                Layer::Requirements,
                "requirement",
                "checkout",
            ))],
        );

        // The tree is the base minus exactly the removed identity, and the
        // neighbour lost its dangling out half.
        let deleted = rel(layers::node_file_path(
            &wt_apg,
            Layer::Requirements,
            "requirement",
            "checkout",
        ));
        let after = snap(&layers_root);
        assert!(
            !after.contains_key(&deleted),
            "the delete must remove the identity's node file"
        );
        assert_eq!(
            after.len(),
            7,
            "the delete leaves the seven other node files: {after:?}"
        );
        let customer =
            layers::read_node_file(&wt_apg, Layer::Requirements, "stakeholder", "customer")
                .unwrap();
        assert!(
            !customer
                .out
                .iter()
                .any(|e| e.kind == "requires" && e.target == "requirements.requirement.checkout"),
            "the delete rewrites the neighbour's dangling out half"
        );

        // The database projection converged atomically with disk: the removed
        // row and its edge are gone, the rewritten neighbour stays.
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        assert!(
            !db.has_node("requirements.requirement.checkout"),
            "the deleted identity must be projected away"
        );
        assert_eq!(
            count(
                &db.db,
                "MATCH (:Stakeholder)-[:Requires]->(:Requirement {fqn: 'requirements.requirement.checkout'}) RETURN count(*)"
            ),
            0,
            "the deleted identity's edge must be projected away"
        );
        assert!(
            db.has_node("requirements.stakeholder.customer"),
            "the rewritten neighbour row stays"
        );
        // No pending state is left behind: no dirty mark and no pending-removal
        // identity — a drained write-through has no pending set left to flush.
        let mut dirty = 0i64;
        for label in load::node_labels() {
            let Ok(out) = db.q(&format!(
                "MATCH (n:{label}) WHERE n.updated = 1 RETURN count(*)"
            )) else {
                continue;
            };
            dirty += out
                .lines()
                .last()
                .map(str::trim)
                .and_then(|n| n.parse::<i64>().ok())
                .unwrap_or(0);
        }
        assert_eq!(dirty, 0, "a drained write-through leaves no dirty mark");
        assert_eq!(
            count(&db.db, "MATCH (n:PendingRemoval) RETURN count(*)"),
            0,
            "a drained write-through leaves no pending-removal identity"
        );
        drop(db);

        // A completed write re-anchored the DB `Scan` row to its commit, so the
        // worktree is fresh with no rescan.
        assert!(
            git::is_fresh(&wt_apg),
            "a completed write must leave the worktree fresh"
        );

        testutil::remove(&repo);
    }

    /// `PreviousScan::capture` is the previous database's snapshot over
    /// **one** read — the scanned and planned code universes,
    /// every code FQN's recorded kind, and the `Agent` roster — captured from a
    /// REAL `db.lbug` (a hermetic scan of real source,
    /// `testutil::project_with_db`, plus a plan-writer-authored planned
    /// Implementation node the scan projects as a `status = planned` code row).
    /// A completed `--durable` session write leaves no pending state behind, so
    /// the capture still succeeds over a database that just took a durable write
    /// — never a partial snapshot.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/temp dir/process); run via cargo test-e2e"]
    fn previous_scan_capture_yields_a_real_scan_snapshot() {
        let (repo, wt, wt_apg) = testutil::project_with_db("code-universes-from-db");

        // A planned Implementation node declared in the plan store: the next
        // scan projects it as a `status = planned` Struct row into `db.lbug`.
        // `parent` is the scanned module FQN, so the Contains edge resolves.
        let planned_fqn = "go.fixture.mod.Future";
        specs::write_jsonl(
            &specs::plan_jsonl_path(&wt_apg, "foo"),
            &[Record::PlannedNode {
                fqn: planned_fqn.to_string(),
                kind: "struct".to_string(),
                name: "Future".to_string(),
                parent: "go.fixture.mod".to_string(),
            }],
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();

        let snapshot = PreviousScan::capture(&wt_apg).expect("a clean scanned database captures");

        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let (db_scanned, db_planned) = db.code_universes_from_db().unwrap();

        // The captured universes are the database's own, and carry the real
        // code from the source payload (PHASE_09: the frontend module identity
        // is language-rooted).
        assert_eq!(
            snapshot.scanned, db_scanned,
            "the capture's scanned universe is the database's"
        );
        assert_eq!(
            snapshot.planned, db_planned,
            "the capture's planned universe is the database's"
        );
        for fqn in ["go.fixture.mod", "go.fixture.mod.Store", "/abs/store.go"] {
            assert!(
                snapshot.scanned.contains(fqn),
                "{fqn} is scanned code: {:?}",
                snapshot.scanned
            );
        }
        // The planned placeholder is planned, never real code.
        assert!(
            !snapshot.scanned.contains(planned_fqn),
            "a status:planned node is not scanned code: {:?}",
            snapshot.scanned
        );
        assert!(
            snapshot.planned.contains(planned_fqn),
            "{:?}",
            snapshot.planned
        );

        // Every universe FQN carries the kind its database row records.
        for (fqn, kind) in [
            ("go.fixture.mod", "module"),
            ("go.fixture.mod.Store", "struct"),
            ("/abs/store.go", "file"),
            (planned_fqn, "struct"),
        ] {
            assert_eq!(
                snapshot.kinds.get(fqn).map(String::as_str),
                Some(kind),
                "{fqn} must record its Implementation kind: {:?}",
                snapshot.kinds
            );
        }
        for fqn in snapshot.scanned.iter().chain(snapshot.planned.iter()) {
            assert!(
                snapshot.kinds.contains_key(fqn),
                "{fqn} has no recorded kind: {:?}",
                snapshot.kinds
            );
        }

        // The Agent roster is the database's own `Agent` rows, as the export
        // records the rebuild re-emits (`agent.` prefix stripped).
        let (_, agent_rows) = apg::artifacts::probe::query_rows(
            &db.conn().unwrap(),
            "MATCH (n:Agent) RETURN n.fqn, n.path, n.start_line, n.end_line ORDER BY n.fqn",
        )
        .unwrap();
        let db_agents: Vec<Record> = agent_rows
            .iter()
            .filter_map(|row| {
                let fqn = apg::artifacts::probe::cell(row, 0);
                let name = fqn.strip_prefix("agent.")?.to_string();
                Some(Record::Agent {
                    name,
                    path: apg::artifacts::probe::cell(row, 1),
                    start_line: apg::artifacts::probe::cell(row, 2).parse().unwrap_or(0),
                    end_line: apg::artifacts::probe::cell(row, 3).parse().unwrap_or(0),
                })
            })
            .collect();
        assert_eq!(
            snapshot.agents, db_agents,
            "the capture carries the database's Agent roster"
        );
        drop(db);

        // A completed `--durable` session write leaves no pending state to fail
        // the capture closed: its durable step lands the node file, exactly one
        // commit and the Scan-row refresh before the command returns, so a
        // committed write never seeds a rebuild from a partial snapshot.
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "captured",
            "--body",
            "a committed write",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            add.status.success(),
            "durable session write: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        let captured =
            PreviousScan::capture(&wt_apg).expect("a committed write leaves no pending state");
        let db = ArtifactDb::open_read_only(&wt_apg).unwrap();
        let (db_scanned, db_planned) = db.code_universes_from_db().unwrap();
        drop(db);
        assert_eq!(
            captured.scanned, db_scanned,
            "a committed write leaves the capture the database's own universes"
        );
        assert_eq!(
            captured.planned, db_planned,
            "a committed write leaves the capture the database's own planned set"
        );

        // An absent database has no previous scan either. Close the live
        // session under session.lock before removing the database file.
        {
            let _guard = apg::session::RebuildGuard::acquire(&wt_apg).unwrap();
            std::fs::remove_file(wt_apg.join(specs::TRANS).join("db.lbug")).unwrap();
            assert!(
                PreviousScan::capture(&wt_apg).is_none(),
                "an absent database does not capture"
            );
        }

        testutil::remove(&repo);
    }

    /// Scan-force acceptance (scratch /tmp repo, CANDIDATE binary only —
    /// `global.constraint.no-real-project-test`): `apg scan --force` is a TRUE
    /// REBUILD. It discards `db.lbug` (with its `.wal`/`.shm`
    /// sidecars) through the one shared discard and rebuilds it from freshly
    /// emitted facts, while every `apg/layers/**` node file and every source
    /// file stays byte-identical and the shared fact store's per-language
    /// records and fact sets survive untouched (only the re-scan's `scanned_at`
    /// is re-stamped). The database is the only derived
    /// artifact: a scan writes no `graph.jsonl`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/facts store); run via cargo test-e2e"]
    fn forced_scan_discards_the_derived_index_and_rebuilds_it_from_scratch() {
        use std::os::unix::fs::MetadataExt;

        let repo = Repo::new("forced-rebuild");
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("main.go", "package main\n\nfunc main() {}\n");
        repo.commit_all("source");
        // A real project worktree (branch `foo`): durable node-file writes are
        // refused on the default branch, and the whole forced rebuild runs here.
        let wt = repo.start_project("foo");
        let apg_root = wt.join(specs::LAYOUT);
        // One durable node file: the authored state the rebuild must preserve.
        // Authored with the single-file writer, not the validated multi-file
        // `write_project`: the latter resolves its code universes from the
        // worktree database, which does not exist before the cold scan — yet the
        // authored `apg/layers/**` node must already be on disk when that scan
        // records the shared fact store's per-worktree `scans` row baseline, or
        // the forced rebuild cannot reproduce it byte-identically.
        layers::write_node(
            &apg_root,
            &layers::NodeFile {
                layer: "requirements".to_string(),
                node_type: "requirement".to_string(),
                name: "keep".to_string(),
                body: "survives --force".to_string(),
                properties: std::collections::BTreeMap::new(),
                out: Vec::new(),
                in_edges: Vec::new(),
            },
        )
        .unwrap();

        let run = |args: &[&str]| -> String {
            let out = testutil::ApgCommand::new(args).cwd(&wt).output();
            assert!(
                out.status.success(),
                "{args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        // The cold scan: a real pipeline run that builds the database and
        // records the shared store's per-worktree scans row baseline.
        assert!(
            run(&["scan", "."]).contains("[scan] running go frontend"),
            "the cold scan must run the go frontend"
        );
        let trans = apg_root.join(specs::TRANS);
        let db = trans.join("db.lbug");
        assert!(db.exists(), "the cold scan must produce db.lbug");
        assert!(
            !trans.join("graph.jsonl").exists(),
            "a scan writes no graph.jsonl export"
        );

        // Plant the sidecars so their discard is observable whatever lbug
        // leaves behind after a clean close.
        let sentinel: &[u8] = b"planted sidecar";
        std::fs::write(trans.join("db.lbug.wal"), sentinel).unwrap();
        std::fs::write(trans.join("db.lbug.shm"), sentinel).unwrap();

        let layers_before = snapshot(&apg_root.join(layers::LAYERS_DIR));
        assert!(!layers_before.is_empty(), "the node files must exist");
        let sources_before: Vec<(String, Vec<u8>)> =
            ["go.mod", "main.go", ".gitignore", "apg/config.json"]
                .iter()
                .map(|rel| (rel.to_string(), std::fs::read(wt.join(rel)).unwrap()))
                .collect();
        // Every stored stream's record metadata and fact set, with the
        // re-stamped `scanned_at` normalised: the store is read through a fresh
        // open so no handle is held across the child scan.
        let stored_streams = || -> Vec<(String, apg::cache::LanguageRecord, Vec<Record>)> {
            let store =
                apg::cache::FactStore::resolve(&apg_root).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-language streams")
        };
        let normalise = |streams: Vec<(String, apg::cache::LanguageRecord, Vec<Record>)>| {
            streams
                .into_iter()
                .map(|(language, mut record, facts)| {
                    record.scanned_at.clear();
                    (language, record, facts)
                })
                .collect::<Vec<_>>()
        };
        let streams_before = normalise(stored_streams());
        assert!(
            !streams_before.is_empty(),
            "the cold scan records at least one language stream"
        );
        let inode_before = std::fs::metadata(&db).unwrap().ino();

        // The forced rebuild: the pre-force verdict is still printed, then the
        // discard + full pipeline run (no fast-path reuse).
        let err = run(&["scan", ".", "--force"]);
        assert!(
            err.contains("[scan] forced rebuild (--force) — full scan"),
            "the forced reason must be logged: {err}"
        );
        assert!(
            err.contains("[scan] running go frontend"),
            "the forced scan must re-run the frontend: {err}"
        );
        assert!(
            !err.contains("fast-path"),
            "the forced scan must bypass the unchanged-tree fast path: {err}"
        );

        // The derived artifact is back, `db.lbug` as a NEW file — and the scan
        // writes no export beside it.
        assert!(db.exists(), "the forced scan must rebuild db.lbug");
        assert!(
            !trans.join("graph.jsonl").exists(),
            "a scan writes no graph.jsonl export"
        );
        assert_ne!(
            std::fs::metadata(&db).unwrap().ino(),
            inode_before,
            "db.lbug must be discarded and rebuilt, never reused"
        );
        for sidecar in ["db.lbug.wal", "db.lbug.shm"] {
            let path = trans.join(sidecar);
            assert!(
                !path.exists() || std::fs::read(&path).unwrap() != sentinel,
                "the planted {sidecar} must be discarded, not carried over"
            );
        }

        // The durable node files, every source file and the shared store's
        // per-language records are untouched.
        assert_eq!(
            snapshot(&apg_root.join(layers::LAYERS_DIR)),
            layers_before,
            "apg/layers/** must stay byte-identical"
        );
        let sources_after: Vec<(String, Vec<u8>)> =
            ["go.mod", "main.go", ".gitignore", "apg/config.json"]
                .iter()
                .map(|rel| (rel.to_string(), std::fs::read(wt.join(rel)).unwrap()))
                .collect();
        assert_eq!(
            sources_after, sources_before,
            "the scanned sources must stay byte-identical"
        );
        let streams_after = normalise(stored_streams());
        assert_eq!(
            streams_after, streams_before,
            "the shared fact store's per-language records and fact sets must survive --force \
             unchanged"
        );

        testutil::remove(&repo);
    }
}
