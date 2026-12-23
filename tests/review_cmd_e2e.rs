mod common;

use apg::artifacts;
use apg::artifacts::parse_args;
use apg::graph::{Graph, Location, Node, NodeKind};
use apg::layers;
use apg::load;
use apg::review_cmd::*;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, ApgCommand, Repo, spawn_apg};
use lbug::Connection;
use std::path::{Path, PathBuf};

/// A temp repo with a real project context for `foo` (R4 — non-git
/// fixtures are gone): the worktree on branch `foo` carries a real DB
/// with a minimal code graph and a fresh scan_meta.
fn fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("review-{name}"));
    let wt = repo.start_project("foo");
    // The registry row `apg project start` writes: a project worktree always
    // has one, and the plan-store seam a plan-family review reaches resolves
    // the named project through it.
    register_project(&repo, "foo");
    db_at(&wt);
    // The fixture's durable `apg/layers/**` node files are untracked, so the
    // worktree is legitimately DIRTY. Record the scan as dirty so the
    // recorded git half agrees with the tree (`is_fresh` compares the recorded
    // cleanliness to the live worktree), and the DB's authored/transient
    // digest — projected by `db_at` — agrees with `tree_authored_identity`.
    testutil::write_scan_meta(
        &wt.join(specs::LAYOUT),
        Some(&repo.head_sha()),
        false,
        "2026-09-07T00:00:00Z",
    );
    (wt.join(specs::LAYOUT), repo, wt)
}

/// A temp repo with a project context for `foo` whose branch DB carries the
/// minimal code graph alone — no durable `apg/layers/**` rows — so the
/// whole-model spec lint is clean and `apg plan verify` reaches its feedback
/// gate. The registry row is the one the plan commands' named-project store
/// resolution reads.
fn plan_fixture(name: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("review-{name}"));
    let wt = repo.start_project("foo");
    register_project(&repo, "foo");
    code_db_at(&wt);
    let apg_root = wt.join(specs::LAYOUT);
    // Seed the DB's authored digest to the (empty) durable tree, exactly as
    // `db_at` does for its layer-bearing sibling.
    let (scanned, planned) = artifacts::code_universes(&apg_root).unwrap();
    let records = layers::ingest_tree(&apg_root, &scanned, &planned).unwrap();
    // `code_universes` reads through the worktree's live session (lazily
    // starting one); the direct DB open below needs the session closed, so
    // take the rebuild guard (session.lock) across it.
    {
        let _guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
        artifacts::reingest_layers(&apg_root, &std::collections::BTreeSet::new(), &records)
            .unwrap();
    }
    testutil::write_scan_meta(
        &apg_root,
        Some(&repo.head_sha()),
        true,
        "2026-09-07T00:00:00Z",
    );
    (apg_root, repo, wt)
}

/// Registers `project` at its linked worktree on branch `project` in this
/// checkout's registry — the row `apg project start` writes, which every plan
/// command's named-project resolution requires. The raw git2 worktree fixture
/// does not register itself.
fn register_project(repo: &Repo, project: &str) {
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).unwrap();
}

/// Write one durable `apg/layers/**` node file with the given identity and body
/// (the raw file write the review fixtures use; the production node/edge path is
/// exercised by layers' own tests). The file is the durable identity a review
/// resolves against, so backing the DB's authored rows with real files keeps the
/// DB and `tree_authored_identity` in agreement.
fn write_layer_node(
    apg_root: &Path,
    layer: layers::Layer,
    node_type: &str,
    name: &str,
    body: &str,
) {
    let node = layers::NodeFile {
        layer: layer.layer_dir().to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: body.to_string(),
        properties: std::collections::BTreeMap::new(),
        out: Vec::new(),
        in_edges: Vec::new(),
    };
    layers::write_node(apg_root, &node).unwrap();
}

/// Author the plan fixture's mandatory `implements` Component: one real
/// `solution.component.<name>` node in the scenario's own worktree — the
/// target `validate_task_assignment` resolves out of the solution layer — with
/// the new node projected and the recorded scan re-anchored, because the node
/// file moves the tree's authored identity and a following plan write-through
/// would otherwise read the branch graph as stale.
fn author_component(apg_root: &Path, name: &str) {
    write_layer_node(apg_root, layers::Layer::Solution, "component", name, "");
    let (scanned, planned) = artifacts::code_universes(apg_root).unwrap();
    let records = layers::ingest_tree(apg_root, &scanned, &planned).unwrap();
    // `code_universes` reads through the worktree's live session (lazily
    // starting one); the direct DB open below needs the session closed, so
    // take the rebuild guard (session.lock) across it.
    {
        let _guard = apg::session::RebuildGuard::acquire(apg_root).unwrap();
        artifacts::reingest_layers(apg_root, &std::collections::BTreeSet::new(), &records).unwrap();
    }
    testutil::write_scan_meta(
        apg_root,
        Some(&wt_head(apg_root.parent().unwrap())),
        false,
        "2026-09-07T00:00:00Z",
    );
}

/// Builds the fixture's code-only database at `dir/apg/.trans/db.lbug` from its
/// load files: a minimal code graph plus the Agent the plan fixtures assign a
/// task to. The durable-layer projection is `db_at`'s half; a plan fixture needs
/// the graph without any durable rows so the whole-model spec lint is clean.
fn code_db_at(dir: &Path) {
    let mut g = Graph::default();
    g.nodes.insert(
        "github.com/x/y".to_string(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(
        "store.go".to_string(),
        Node {
            kind: NodeKind::File,
            location: Some(Location {
                path: "store.go".into(),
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
                path: "store.go".into(),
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
        .insert(("github.com/x/y".to_string(), "store.go".to_string()));
    g.contains
        .insert(("store.go".to_string(), "github.com/x/y.Store".to_string()));
    // The Agent roster a plan task's `--assigned-to` validates against.
    g.nodes.insert(
        "agent.implementer".to_string(),
        Node {
            kind: NodeKind::Agent,
            location: Some(Location {
                path: ".opencode/agents/implementer.md".into(),
                start: 0,
                end: 10,
                start_line: 1,
                end_line: 10,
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
}

/// Builds the fixture's database at `dir/apg/.trans/db.lbug` from its load
/// files, then projects the authored node files into it (used by `fixture`).
fn db_at(dir: &Path) {
    code_db_at(dir);

    // The durable layer nodes the review fixtures resolve against are REAL
    // `apg/layers/**` node files, not DB-only graph rows: the DB must carry the
    // same authored rows `tree_authored_identity` assembles (the phase-2
    // authored/transient reconciliation `is_fresh` enforces), or every mutation
    // is refused "graph is stale". One node per file-backed tier (SPEC §3.1): a
    // requirements requirement, an implementation note, a domain entity, a
    // solution system, and a global constraint — so reviews of every tier route
    // to their own `.trans` mirror.
    let apg_root = dir.join(specs::LAYOUT);
    write_layer_node(
        &apg_root,
        layers::Layer::Requirements,
        "requirement",
        "timer",
        "x",
    );
    write_layer_node(
        &apg_root,
        layers::Layer::Implementation,
        "note",
        "design",
        "",
    );
    write_layer_node(&apg_root, layers::Layer::Domain, "entity", "order", "");
    write_layer_node(&apg_root, layers::Layer::Solution, "system", "checkout", "");
    write_layer_node(&apg_root, layers::Layer::Global, "constraint", "law", "");

    // The fixture's code universe already lives in `db.lbug` above — the sole
    // code-identity source `code_universes` reads — then the durable authored
    // rows are projected through the funnel (`layers::ingest_tree` +
    // `artifacts::reingest_layers`). The code graph above holds no authored
    // rows, so the detach set is empty.
    let (scanned, planned) = artifacts::code_universes(&apg_root).unwrap();
    let records = layers::ingest_tree(&apg_root, &scanned, &planned).unwrap();
    // `code_universes` reads through the worktree's live session (lazily
    // starting one); the direct DB open below needs the session closed, so
    // take the rebuild guard (session.lock) across it.
    {
        let _guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
        artifacts::reingest_layers(&apg_root, &std::collections::BTreeSet::new(), &records)
            .unwrap();
    }
}

/// The plan store the feedback-target-sha test folds: two phases with one task
/// each, the two definitions the test edits, and the status a progress-only
/// rewrite flips. `save_store` buckets it into `phase-<n>.jsonl` /
/// `tasks-<n>.jsonl` / `progress.jsonl` by exactly the plan verbs' rule.
fn feedback_sha_plan_records(
    phase_one_title: &str,
    phase_two_title: &str,
    task_one_title: &str,
    task_one_status: &str,
) -> Vec<Record> {
    vec![
        Record::PlanPhase {
            fqn: "foo/plan.phase-01".to_string(),
            number: 1,
            title: phase_one_title.to_string(),
            deliverable: "D1".to_string(),
            status: "pending".to_string(),
            completion: None,
        },
        Record::Task {
            fqn: "foo/plan.phase-01.task-1".to_string(),
            title: task_one_title.to_string(),
            status: task_one_status.to_string(),
        },
        Record::PlanPhase {
            fqn: "foo/plan.phase-02".to_string(),
            number: 2,
            title: phase_two_title.to_string(),
            deliverable: "D2".to_string(),
            status: "pending".to_string(),
            completion: None,
        },
        Record::Task {
            fqn: "foo/plan.phase-02.task-1".to_string(),
            title: "T2".to_string(),
            status: String::new(),
        },
    ]
}

/// Seed the split plan store a plan-family feedback target's filing sha reads.
/// A plan target folds `specs::plan_files` — the store's own `phase-<n>.jsonl`
/// / `tasks-<n>.jsonl` / `planned.jsonl` — never the plans-tier companion, so
/// the fixtures that review a plan target write the store (the companion only
/// receives the feedback item). The records land flat in phase 1's file, which
/// `parse_plan_records` reads exactly as the plan verbs' buckets do.
fn seed_plan_store(apg_root: &Path, records: &[Record]) {
    let path = specs::plan_store_dir(apg_root).join("phase-1.jsonl");
    artifacts::write_jsonl_and_reingest(apg_root, &path, "foo", records).unwrap();
}

/// e2e tier -- real I/O: every test here writes/reads the transient tier
/// mirrors on disk and opens `db.lbug`. Each is `#[ignore]`d, so a plain
/// `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// Feedback on a plan phase and on a task lives in the plans-tier companion
    /// `.trans/plans/<project>.jsonl` — never in the split store's bucket files
    /// — and survives the store's own rewrites: it loads back through
    /// `load_store` beside the phases and tasks, a store write leaves the
    /// companion byte-identical (change-only) with no duplicate, the verify gate
    /// still reports it unresolved, and `apg plan phase rm` deletes the item
    /// whose target departed while the surviving phase's item stays. The issued
    /// `review:implementation-phase-<n>` review stamp survives a task status
    /// flip, and a task-definition edit stales only the definition-scoped
    /// `review:plan-phase-<n>` stamp evidence.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn plan_feedback_lives_in_the_companion_across_store_writes() {
        use apg::plan_cmd::status::phase_completion;
        use apg::plan_cmd::store::{load_store, save_store};
        use apg::plan_cmd::verify::plan_verify_at;

        let (apg_root, repo, wt) = plan_fixture("plan-feedback");

        // Two phases with a task each: phase 1 is the target that departs, phase
        // 2 survives. The store write projects them so a review resolves.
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
                status: String::new(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.implementer".to_string(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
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
                status: String::new(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-02.task-1".to_string(),
                to: "agent.implementer".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-02".to_string(),
                to: "foo/plan.phase-02.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        save_store(&apg_root, "foo", &records).unwrap();

        let store_dir = specs::plan_store_dir(&apg_root);
        let companion = specs::plan_jsonl_path(&apg_root, "foo");
        assert!(
            store_dir.join("phase-1.jsonl").exists(),
            "the phase bucket must exist"
        );
        assert!(
            store_dir.join("tasks-1.jsonl").exists(),
            "the task bucket must exist"
        );
        assert!(!companion.exists(), "the plans-tier companion starts empty");

        // One review per target: phase 1, its task, and the surviving phase 2.
        for (target, body) in [
            ("foo/plan.phase-01", "phase-one review"),
            ("foo/plan.phase-01.task-1", "task review"),
            ("foo/plan.phase-02", "phase-two review"),
        ] {
            let p = parse_args(&[target.to_string(), "--body".to_string(), body.to_string()]);
            apply_review_add(&apg_root, &p).unwrap();
        }

        // Every Feedback + Reviews pair lands in the plans-tier companion, and
        // the store's bucket files carry neither half.
        let companion_recs = specs::read_jsonl::<Record>(&companion).unwrap();
        for (feedback, target) in [
            ("foo/feedback-1", "foo/plan.phase-01"),
            ("foo/feedback-2", "foo/plan.phase-01.task-1"),
            ("foo/feedback-3", "foo/plan.phase-02"),
        ] {
            assert!(
                companion_recs.iter().any(|r| matches!(
                    r,
                    Record::Feedback { fqn, .. } if fqn == feedback
                )),
                "{feedback} must land in the plans-tier companion"
            );
            assert!(
                companion_recs.iter().any(|r| matches!(
                    r,
                    Record::Reviews { from, to } if from == feedback && to == target
                )),
                "{feedback}'s Reviews edge to {target} must land beside it"
            );
        }
        for path in specs::jsonl_files(&store_dir) {
            let bucket = specs::read_jsonl::<Record>(&path).unwrap();
            assert!(
                !bucket
                    .iter()
                    .any(|r| matches!(r, Record::Feedback { .. } | Record::Reviews { .. })),
                "the store bucket {} must never carry plan feedback",
                path.display()
            );
        }

        // `load_store` returns the feedback beside the store's phases and tasks.
        let loaded = load_store(&apg_root, "foo").unwrap();
        for phase in [1u32, 2] {
            assert!(
                loaded
                    .iter()
                    .any(|r| matches!(r, Record::PlanPhase { number, .. } if *number == phase)),
                "phase {phase} must load from the store"
            );
        }
        for (task, title) in [
            ("foo/plan.phase-01.task-1", "T1"),
            ("foo/plan.phase-02.task-1", "T2"),
        ] {
            assert!(
                loaded.iter().any(|r| matches!(
                    r,
                    Record::Task { fqn, title: t, status, .. }
                        if fqn == task && t == title && status == "planned"
                )),
                "task {task} must load from the store with its definition"
            );
        }
        assert_eq!(
            loaded
                .iter()
                .filter(|r| matches!(r, Record::Feedback { .. }))
                .count(),
            3,
            "all three Feedback records must load beside the store"
        );
        assert_eq!(
            loaded
                .iter()
                .filter(|r| matches!(r, Record::Reviews { .. }))
                .count(),
            3,
            "all three Reviews edges must load beside the store"
        );

        // Each Reviews edge resolves to its plan target in the branch DB.
        {
            let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
            for (feedback, target) in [
                ("foo/feedback-1", "foo/plan.phase-01"),
                ("foo/feedback-2", "foo/plan.phase-01.task-1"),
                ("foo/feedback-3", "foo/plan.phase-02"),
            ] {
                let out = db
                    .conn()
                    .unwrap()
                    .query(&format!(
                        "MATCH (:Feedback {{fqn: '{feedback}'}})-[:Reviews]->(n) RETURN n.fqn"
                    ))
                    .unwrap()
                    .to_string();
                assert!(
                    out.contains(target),
                    "{feedback}'s Reviews edge must resolve to {target}: {out}"
                );
            }
        }

        // A store rewrite — a second task added to phase 1 through `apg plan
        // task add` — leaves the companion byte-identical and repeats no record.
        author_component(&apg_root, "implementer");
        let companion_bytes = std::fs::read(&companion).unwrap();
        let added = spawn_apg(
            &[
                "plan",
                "task",
                "add",
                "foo",
                "1",
                "2",
                "--title",
                "T1b",
                "--assigned-to",
                "agent.implementer",
                "--implements",
                "solution.component.implementer",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert_eq!(
            std::fs::read(&companion).unwrap(),
            companion_bytes,
            "an unrelated store write must leave the companion byte-identical"
        );
        let reloaded = load_store(&apg_root, "foo").unwrap();
        assert_eq!(
            reloaded
                .iter()
                .filter(|r| matches!(r, Record::Feedback { .. }))
                .count(),
            3,
            "the store rewrite must not duplicate the companion's Feedback records"
        );
        assert_eq!(
            reloaded
                .iter()
                .filter(|r| matches!(r, Record::Reviews { .. }))
                .count(),
            3,
            "the store rewrite must not duplicate the companion's Reviews edges"
        );
        assert!(
            reloaded.iter().any(|r| matches!(
                r,
                Record::Task { fqn, title, .. }
                    if fqn == "foo/plan.phase-01.task-2" && title == "T1b"
            )),
            "the added task must land in the store"
        );

        // The verify gate still sees all three as unresolved feedback: the
        // phases' review evidence is their issued
        // `review:implementation-phase-<n>` stamps beside the required
        // tier/plan stamps, so no review arm masks the feedback refusal.
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err().to_string();
        assert!(
            err.contains(
                "unresolved review feedback: foo/feedback-1, foo/feedback-2, foo/feedback-3"
            ),
            "the verify gate must see the companion's unresolved feedback: {err}"
        );

        // Removing phase 1 cascades its tasks and deletes the feedback whose
        // target departed; the item on the surviving phase stays.
        let removed = spawn_apg(&["plan", "phase", "rm", "foo", "1", "--force"], &wt);
        assert!(
            removed.status.success(),
            "{}",
            String::from_utf8_lossy(&removed.stderr)
        );
        assert!(
            !store_dir.join("phase-1.jsonl").exists(),
            "the removed phase's file must be deleted"
        );
        assert!(
            !store_dir.join("tasks-1.jsonl").exists(),
            "the removed phase's task file must be deleted"
        );
        assert!(
            store_dir.join("phase-2.jsonl").exists(),
            "the surviving phase's file must stay"
        );
        let companion_recs = specs::read_jsonl::<Record>(&companion).unwrap();
        assert!(
            !companion_recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. }
                    if fqn == "foo/feedback-1" || fqn == "foo/feedback-2"
            )),
            "feedback on the departed phase and its task must be deleted"
        );
        assert!(
            companion_recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-3"
            )),
            "feedback on the surviving phase must stay"
        );
        assert!(
            companion_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-3" && to == "foo/plan.phase-02"
            )),
            "the surviving feedback keeps its Reviews edge"
        );
        let surviving = load_store(&apg_root, "foo").unwrap();
        assert!(
            !surviving.iter().any(|r| matches!(
                r,
                Record::Task { fqn, .. }
                    if fqn == "foo/plan.phase-01.task-1" || fqn == "foo/plan.phase-01.task-2"
            )),
            "the departed phase's tasks must be gone from the store read"
        );
        assert!(
            !surviving.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. }
                    if fqn == "foo/feedback-1" || fqn == "foo/feedback-2"
            )),
            "the departed feedback must be gone from the store read"
        );

        // The surviving phase's review evidence is its issued
        // `review:implementation-phase-2` stamp — re-issued after the removal so
        // it is current for the store the removal left — beside the required
        // tier/plan stamps re-issued over that same store.
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let review_stamps =
            || apg::artifacts::stamp::gate::implementation_phase_stamps(&apg_root).unwrap();
        let review_sha = review_stamps()
            .get(&2)
            .cloned()
            .expect("phase 2's issued implementation-phase review stamp is current");
        // `plan task status … done` admits only a `started` task, so seed that
        // status through the store's own writer: the removal left the plan
        // declaring no phase-1 completion latch, the predecessor a CLI first
        // start in phase 2 requires, so the CLI refuses that start by design.
        let mut seeded = load_store(&apg_root, "foo").unwrap();
        let seeded_task = seeded
            .iter_mut()
            .find(|r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-02.task-1"))
            .expect("the surviving phase's task must load from the store");
        if let Record::Task { status, .. } = seeded_task {
            *status = "started".to_string();
        }
        save_store(&apg_root, "foo", &seeded).unwrap();
        let done = spawn_apg(
            &[
                "plan",
                "task",
                "status",
                "foo",
                "foo/plan.phase-02.task-1",
                "done",
            ],
            &wt,
        );
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
        let flipped = load_store(&apg_root, "foo").unwrap();
        assert!(
            flipped.iter().any(|r| matches!(
                r,
                Record::Task { fqn, status, .. }
                    if fqn == "foo/plan.phase-02.task-1" && status == "done"
            )),
            "the status flip must land in progress.jsonl's fold"
        );
        assert_eq!(
            review_stamps().get(&2).cloned(),
            Some(review_sha.clone()),
            "a task status flip must not move the phase's implementation-phase review stamp"
        );
        assert!(
            phase_completion(
                &flipped,
                &std::collections::BTreeSet::new(),
                &review_stamps(),
                2
            )
            .is_ok(),
            "the issued green review stays valid: the phase owns at least one task, every task is `done` or `cancelled`, the `review:implementation-phase-2` stamp is valid and zero open Feedback reviews it"
        );
        let companion_before_edits = std::fs::read(&companion).unwrap();
        let err = plan_verify_at(&apg_root, "foo").unwrap_err().to_string();
        assert!(
            err.contains("unresolved review feedback: foo/feedback-3"),
            "the status flip must not stale the phase review: {err}"
        );
        assert!(
            !err.contains("stale (the content changed since the stamp was issued)"),
            "the status flip must not stale the phase review: {err}"
        );
        assert_eq!(
            std::fs::read(&companion).unwrap(),
            companion_before_edits,
            "a status flip must not touch the companion"
        );

        // A task-definition edit is plan content: the definition-scoped
        // `review:plan-phase-2` stamp (and the whole-plan `review:plan-holistic`)
        // no longer match what they were issued over, so verify names them
        // stale, while the companion stays untouched by the store write. The
        // implementation-phase stamp folds the tracked implementation tree, not
        // the plan store, so it stays current. The fixture's seeded task carries
        // no stored implements edge, so the update names the authored Component —
        // a task implements exactly one.
        let retitled = spawn_apg(
            &[
                "plan",
                "task",
                "update",
                "foo",
                "2",
                "1",
                "--title",
                "T2b",
                "--implements",
                "solution.component.implementer",
            ],
            &wt,
        );
        assert!(
            retitled.status.success(),
            "{}",
            String::from_utf8_lossy(&retitled.stderr)
        );
        assert_eq!(
            review_stamps().get(&2).cloned(),
            Some(review_sha),
            "a task-definition edit must leave the implementation-phase review stamp current"
        );
        assert_eq!(
            std::fs::read(&companion).unwrap(),
            companion_before_edits,
            "a definition edit must not touch the companion either"
        );
        let err = plan_verify_at(&apg_root, "foo").unwrap_err().to_string();
        assert!(
            err.contains("stale (the content changed since the stamp was issued):"),
            "a task-definition edit must stale the definition-scoped review stamps: {err}"
        );
        assert!(
            err.contains("review:plan-phase-2"),
            "the moved review stamp is the phase's own `review:plan-phase-2`: {err}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_routes_to_transient_mirrors_and_never_commits() {
        // Transience enforcement (SPEC §5): a review of a durable layer node,
        // a code node, and a plan task each lands its Feedback + Reviews
        // halves under `apg/.trans/` — the tier mirror of the attached node
        // (requirements/implementation) or the plan store — never in
        // `apg/specs/`/`apg/notes/`, never polluting the committed node file,
        // and never committed (the branch HEAD does not move).
        let (apg_root, repo, _wt) = fixture("mirrors");

        // The durable side of the requirement review: the node file in the
        // layers store (committed identity — must stay untouched).
        let req_file = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "timer",
        );
        std::fs::create_dir_all(req_file.parent().unwrap()).unwrap();
        let req_json = r#"{"name":"timer","type":"requirement","layer":"requirements","body":"x","properties":{},"out":[],"in":[]}"#;
        std::fs::write(&req_file, req_json).unwrap();
        // The untracked node file dirties the worktree tree: re-record the
        // scan_meta as dirty so the branch DB stays fresh under the mutations
        // (a recorded dirty matching a dirty tree is fresh — git.rs).
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            false,
            "2026-09-07T00:00:00Z",
        );

        // A transient plan with one task (plan-family target), seeded into the
        // split store a plan target's filing sha reads.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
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
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        seed_plan_store(&apg_root, &records);
        let head_before = repo.head_sha();

        // 1. A durable requirement (--project required: layer FQNs carry no
        //    project prefix) → the requirements tier mirror.
        let p = parse_args(&[
            "requirements.requirement.timer".to_string(),
            "--body".to_string(),
            "req review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // 2. A code node → the implementation tier mirror.
        let p = parse_args(&[
            "github.com/x/y.Store".to_string(),
            "--body".to_string(),
            "code review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // 3. A plan task → the plan store (co-located with the plan records).
        let p = parse_args(&[
            "foo/plan.phase-01.task-1".to_string(),
            "--body".to_string(),
            "task review".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // Both halves land in the tier dir of the attached node.
        let req_mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        let impl_mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let req_recs = specs::read_jsonl(&req_mirror).unwrap();
        assert!(
            req_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "requirement review Feedback must land in the requirements mirror"
        );
        assert!(
            req_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "requirements.requirement.timer"
            )),
            "requirement review Reviews edge must land beside its Feedback"
        );
        let impl_recs = specs::read_jsonl(&impl_mirror).unwrap();
        assert!(
            impl_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-2")),
            "code review Feedback must land in the implementation mirror"
        );
        assert!(
            impl_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-2" && to == "github.com/x/y.Store"
            )),
            "code review Reviews edge must land beside its Feedback"
        );
        let plan_recs = specs::read_jsonl(&path).unwrap();
        assert!(
            plan_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-3")),
            "task review Feedback must co-locate with the plan records"
        );
        assert!(
            plan_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-3" && to == "foo/plan.phase-01.task-1"
            )),
            "task review Reviews edge must land beside its Feedback"
        );

        // Never in the legacy durable stores; the committed node file is
        // byte-identical (transient references never pollute node files).
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );
        assert!(
            !apg_root.join("notes").exists(),
            "apg/notes must never be written"
        );
        assert_eq!(
            std::fs::read_to_string(&req_file).unwrap(),
            req_json,
            "the durable node file must never carry transient references"
        );

        // Review state dies with the branch: nothing was committed.
        assert_eq!(
            repo.head_sha(),
            head_before,
            "feedback writes are transient — the branch HEAD must not move"
        );

        // The write-throughs re-ingested every mirror: all three feedback
        // nodes + their edges are in the branch DB, and the requirement
        // review pairs against the durable node.
        let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        for f in ["foo/feedback-1", "foo/feedback-2", "foo/feedback-3"] {
            assert!(db.has_node(f), "{f} must survive the re-ingest");
        }
        let out = db
            .conn()
            .unwrap()
            .query(
                "MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(:Requirement {fqn: 'requirements.requirement.timer'}) RETURN count(*)",
            )
            .unwrap()
            .to_string();
        assert_eq!(
            out.lines().last().map(str::trim),
            Some("1"),
            "the requirement review must pair against the durable node: {out}"
        );
        drop(db);

        // Status updates also find feedback across the mirrors: action the
        // mirror-resident review (feedback-1, requirements mirror).
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("fixed".to_string()),
        )
        .unwrap();
        let req_recs = specs::read_jsonl(&req_mirror).unwrap();
        let f = req_recs
            .iter()
            .find_map(|r| match r {
                Record::Feedback {
                    fqn,
                    status,
                    disposition,
                    ..
                } if fqn == "foo/feedback-1" => Some((status.clone(), disposition.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(f, ("actioned".to_string(), "fixed".to_string()));
        assert_eq!(
            repo.head_sha(),
            head_before,
            "feedback status writes are transient too"
        );

        testutil::remove(&repo);
    }

    /// Every `apg review` verb run from a **nested directory inside the project
    /// worktree**, with no `APG_PROJECT` binding, resolves the branch
    /// worktree's own transient store: the Feedback lands in and lists from
    /// `<worktree>/apg/.trans/...`, never the main checkout's store.
    ///
    /// `require_apg_root` walks up from the cwd and disambiguates the layout
    /// root by its `.trans/` marker, so the walk stops at the worktree's `apg/`
    /// (three levels above the worktree root is the main checkout's `apg/`);
    /// with the binding blank the store root, the project key (`foo`, the
    /// worktree branch) and the database open all stay cwd-resolved.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_verbs_from_a_nested_worktree_cwd_resolve_its_own_store() {
        let (apg_root, repo, wt) = fixture("nested-cwd");

        // A transient plan with one task in the WORKTREE's own plan store; a
        // plan-family target's FQN carries the project, so `review add` needs
        // no `--project`.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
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
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::ModuleModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "github.com/x/y".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: layers::NodeProperties::default(),
            },
        ];
        seed_plan_store(&apg_root, &records);

        // A nested directory inside the worktree, below its `apg/` layout root:
        // the walk-up must stop at the worktree's layout, not climb past it to
        // the main checkout's `apg/`.
        let nested = wt.join("src").join("nested").join("deep");
        std::fs::create_dir_all(&nested).unwrap();

        // Run one verb from `nested` with the project binding explicitly blank
        // (the raw, cwd-resolved form `apg review` documents).
        let run = |args: &[&str]| {
            ApgCommand::new(args)
                .env("APG_PROJECT", "")
                .cwd(&nested)
                .output()
        };

        // `add`: the Feedback + Reviews halves land in the WORKTREE's plan
        // store — read back from that exact file, not merely assumed.
        let added = run(&[
            "review",
            "add",
            "foo/plan.phase-01.task-1",
            "--body",
            "nested-cwd review",
        ]);
        assert!(
            added.status.success(),
            "review add from the nested cwd must resolve the worktree store: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        let wt_recs = specs::read_jsonl(&path).unwrap();
        assert!(
            wt_recs
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "the Feedback must land in the worktree's plan store"
        );
        assert!(
            wt_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )),
            "the Reviews edge must land beside the Feedback in the worktree's plan store"
        );

        // The main checkout's transient store never receives the item.
        let main_plan = specs::plan_jsonl_path(&repo.apg_root(), "foo");
        assert!(
            !main_plan.exists(),
            "the item must never land in the main checkout's store: {}",
            main_plan.display()
        );

        // `list`: the item lists from the worktree's store at the nested cwd.
        let listed = run(&["review", "list"]);
        assert!(
            listed.status.success(),
            "review list from the nested cwd must resolve the worktree store: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the list header must be printed: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l == "foo/feedback-1,open,,foo/plan.phase-01.task-1"),
            "the worktree item must list from the nested cwd: {out}"
        );

        // `action`, `reject`, `resolve`: each verb edits the WORKTREE's store.
        let actioned = run(&["review", "action", "foo/feedback-1", "--fix"]);
        assert!(
            actioned.status.success(),
            "review action from the nested cwd must resolve the worktree store: {}",
            String::from_utf8_lossy(&actioned.stderr)
        );
        assert_eq!(
            feedback_status(&path, "foo/feedback-1"),
            ("actioned".to_string(), "fixed".to_string())
        );

        let rejected = run(&["review", "reject", "foo/feedback-1"]);
        assert!(
            rejected.status.success(),
            "review reject from the nested cwd must resolve the worktree store: {}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        assert_eq!(
            feedback_status(&path, "foo/feedback-1"),
            ("open".to_string(), "rejected".to_string())
        );

        let resolved = run(&["review", "resolve", "foo/feedback-1"]);
        assert!(
            resolved.status.success(),
            "review resolve from the nested cwd must resolve the worktree store: {}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        assert_eq!(feedback_status(&path, "foo/feedback-1").0, "resolved");

        // No verb leaked into the main checkout's store.
        assert!(
            !main_plan.exists(),
            "no review verb may write the main checkout's store: {}",
            main_plan.display()
        );
        assert!(
            !repo
                .apg_root()
                .join(specs::TRANS)
                .join("implementation")
                .join("foo.jsonl")
                .exists(),
            "no review verb may write a main-checkout tier mirror"
        );

        testutil::remove(&repo);
    }

    /// The one surviving `apg review list` e2e arm: the list resolves a
    /// Feedback row's reviewed target over the worktree's **live session** — a
    /// read-only `query` request; the command opens no database handle of its
    /// own — and renders the row and marker cases the pure rows decide.
    ///
    /// Beside a held read-write handle the live session cannot start (lbug
    /// refuses its read-write open with `Could not set lock … Lock is held by
    /// PID …`), so the command fails instead of opening the database read-only
    /// itself; with the writer released the session opens read-write beside
    /// the held read-only reader and the list completes through it.
    ///
    /// An orphaned target is a retained record: a Feedback whose target is
    /// removed out of band (the direct `write_project` primitive, never the
    /// explicit-removal cascade) still lists with its `<target> (removed
    /// target)` marker and still closes through `review reject|resolve <fqn>`;
    /// an item carrying no `Reviews` reference lists as `(no target)`. On the
    /// main checkout `review list` is a legal read of main's own branch-local
    /// store, and a bare `<project>/plan` target proved by the plan store's
    /// `PlanPhase` lists as itself.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_list_runs_beside_a_held_read_only_database() {
        let list_rows = |dir: &Path| -> String {
            let listed = spawn_apg(&["review", "list"], dir);
            assert!(
                listed.status.success(),
                "review list must succeed: {}",
                String::from_utf8_lossy(&listed.stderr)
            );
            String::from_utf8(listed.stdout).unwrap()
        };

        // --- A held read-write handle blocks the session's read-write open. ---
        let (apg_root, repo, wt) = fixture("readonly-concurrent");

        // One Feedback row with a Reviews target, written straight to the
        // requirements mirror so no session starts here: with no rows the list
        // sends no session request, so seeding it is what exercises routing.
        let mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        specs::write_jsonl(
            &mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "concurrent".to_string(),
                    status: "open".to_string(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".to_string(),
                    to: "requirements.requirement.timer".to_string(),
                },
            ],
        )
        .unwrap();

        // A read-only reader and the exclusive read-write class, both held in
        // this process. The seeded Feedback row routes `review list` through
        // the live session, whose own database handle is read-write, so the
        // held writer blocks the session start: the list refuses rather than
        // opening the database read-only itself.
        let reader = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        let writer = artifacts::ArtifactDb::open(&apg_root).unwrap();
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            !listed.status.success(),
            "review list must route through the live session, which cannot open db.lbug beside the held writer"
        );
        let stderr = String::from_utf8_lossy(&listed.stderr);
        assert!(
            stderr.contains("Could not set lock on file") || stderr.contains("Lock is held by PID"),
            "the held writer must block the live session's read-write open: {stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&listed.stdout)
                .starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the list must not print its CSV header when the session cannot start"
        );
        drop(writer);

        // With the writer released the live session opens read-write beside
        // the held read-only reader, and the list completes through it.
        let out = list_rows(&wt);
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the header is printed once the session serves the list: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l == "foo/feedback-1,open,,requirements.requirement.timer"),
            "the seeded feedback must resolve its target through the live session: {out}"
        );
        drop(reader);

        testutil::remove(&repo);

        // --- An orphaned target is retained, marked, and still closes by FQN. ---
        let (apg_root, repo, wt) = fixture("orphan");
        // The reviewed node is seeded through the DIRECT primitive: the fixture
        // base is deliberately partial (a judgement `apg spec lint` and the
        // merge gate make, not the write boundary), so the seed re-issues the
        // predecessor stamps the write gate demands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(
            &apg_root,
            &[testutil::node("requirements", "requirement", "gone")],
            &[],
        )
        .unwrap();
        let reviewed = spawn_apg(
            &[
                "review",
                "add",
                "requirements.requirement.gone",
                "--body",
                "orphan me",
                "--project",
                "foo",
            ],
            &wt,
        );
        assert!(
            reviewed.status.success(),
            "{}",
            String::from_utf8_lossy(&reviewed.stderr)
        );

        // Remove the reviewed node through the direct primitive, which bypasses
        // the explicit-removal cascade (`apg node rm` deletes the item and its
        // `Reviews` edge in one operation): the branch DB drops the node and
        // cannot project the Reviews edge, while the transient record set keeps
        // both halves.
        let gone_path = apg::layers::node_file_path(
            &apg_root,
            layers::Layer::Requirements,
            "requirement",
            "gone",
        );
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &[], &[gone_path]).unwrap();

        let out = list_rows(&wt);
        assert!(
            out.lines()
                .any(|l| l == "foo/feedback-1,open,,requirements.requirement.gone (removed target)"),
            "the orphaned item must be listed with its removed-target marker: {out}"
        );

        // It still closes through the same reject/resolve-by-FQN surfaces as
        // any other item.
        let rejected = spawn_apg(&["review", "reject", "foo/feedback-1"], &wt);
        assert!(
            rejected.status.success(),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        let out = list_rows(&wt);
        assert!(
            out.lines().any(|l| l
                == "foo/feedback-1,open,rejected,requirements.requirement.gone (removed target)"),
            "rejecting by FQN must reach the orphaned item: {out}"
        );
        let resolved = spawn_apg(&["review", "resolve", "foo/feedback-1"], &wt);
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        let out = list_rows(&wt);
        assert!(
            out.lines().any(|l| l
                == "foo/feedback-1,resolved,rejected,requirements.requirement.gone (removed target)"),
            "resolving by FQN must close the orphaned item: {out}"
        );

        // A Feedback record with no `Reviews` reference at all is still
        // reported, with an explicit `(no target)` marker, never skipped.
        let mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        let mut recs = specs::read_jsonl(&mirror).unwrap();
        recs.push(Record::Feedback {
            fqn: "foo/feedback-2".to_string(),
            body: "no target".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        });
        artifacts::write_jsonl_and_reingest(&apg_root, &mirror, "foo", &recs).unwrap();
        let out = list_rows(&wt);
        assert!(
            out.lines().any(|l| l == "foo/feedback-2,open,,(no target)"),
            "a Feedback with no Reviews reference must be listed with a (no target) marker: {out}"
        );

        testutil::remove(&repo);

        // --- On the main checkout the list reads main's own branch-local store. ---
        let repo = Repo::new("review-main-list");
        let apg_root = repo.apg_root();
        testutil::touch_db(&apg_root);
        let records = vec![
            Record::PlanPhase {
                fqn: "main/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Feedback {
                fqn: "main/feedback-1".to_string(),
                body: "main-branch review".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "main/feedback-1".to_string(),
                to: "main/plan.phase-01".to_string(),
            },
        ];
        // Main's own branch-local transient store, seeded with the plain JSONL
        // primitive — `write_jsonl_and_reingest` refuses on main by design.
        specs::write_jsonl(&specs::plan_jsonl_path(&apg_root, "main"), &records).unwrap();
        artifacts::reingest_layers(&apg_root, &std::collections::BTreeSet::new(), &records)
            .unwrap();
        let listed = spawn_apg(&["review", "list"], &repo.root);
        assert!(
            listed.status.success(),
            "review list must stay legal on main: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let stderr = String::from_utf8_lossy(&listed.stderr);
        assert!(!stderr.contains("mutation refused"), "{stderr}");
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the list header must be printed: {out}"
        );
        assert!(
            out.lines()
                .any(|l| l == "main/feedback-1,open,,main/plan.phase-01"),
            "main's own branch-local Feedback must be listed with its reviewed target: {out}"
        );
        testutil::remove(&repo);

        // --- A bare `<project>/plan` target proved by the store lists as itself. ---
        let (apg_root, repo, wt) = plan_fixture("bare-plan");
        apg::plan_cmd::store::save_store(
            &apg_root,
            "foo",
            &feedback_sha_plan_records("P1", "P2", "T1", "pending"),
        )
        .unwrap();
        let added = spawn_apg(&["review", "add", "foo/plan", "--body", "whole plan"], &wt);
        assert!(
            added.status.success(),
            "review add foo/plan must attach on a real store: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        let out = list_rows(&wt);
        assert!(
            out.lines().any(|l| l == "foo/feedback-1,open,,foo/plan"),
            "the bare plan target must list as itself: {out}"
        );

        testutil::remove(&repo);
    }

    /// `apg review add` files an item against an Agent target by resolving the
    /// agent's `.opencode/agents/<stem>.md` definition file from the branch's
    /// located `Agent` row, and records a filing sha that folds that definition
    /// file's content. The feedback lands in the global tier mirror (Agent
    /// targets route to Global) with its `Reviews` edge naming the Agent target.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_add_agent_target_files_against_its_definition_file() {
        use apg::artifacts::stamp::event::StampEvent;
        use apg::artifacts::stamp::identity::WorktreeContent;
        use apg::artifacts::stamp::relevant_set::feedback_target_sha;
        use apg::artifacts::stamp::store::StampStore;
        use apg::git::{RepoStatusSource, StatusSource};

        let (apg_root, repo, wt) = plan_fixture("agent-target");

        // The scratch worktree carries the agent's real definition file — the
        // path the fixture's located `Agent` row names — committed on the
        // project branch, with the scan re-anchored so the review write reads a
        // fresh graph.
        let definition = ".opencode/agents/implementer.md";
        std::fs::create_dir_all(wt.join(".opencode").join("agents")).unwrap();
        std::fs::write(wt.join(definition), "# implementer\n").unwrap();
        testutil::wt_commit(&wt, &[definition], "add implementer definition");
        testutil::write_scan_meta(&apg_root, Some(&wt_head(&wt)), true, "2026-09-07T00:00:00Z");

        let target = "agent.implementer";
        let expected = {
            let wt_repo = git2::Repository::open(&wt).unwrap();
            let status = RepoStatusSource::scan(&wt_repo)
                .capture()
                .expect("the scratch worktree status capture must succeed");
            let content = WorktreeContent {
                repo: &wt_repo,
                status: &status,
            };
            let plan_files: Vec<String> = {
                let workdir = wt_repo
                    .workdir()
                    .expect("the scratch worktree has a working tree");
                specs::plan_files(&apg_root)
                    .iter()
                    .map(|path| apg::cache::rel_path_of(workdir, path.to_string_lossy().as_ref()))
                    .collect()
            };
            feedback_target_sha(
                target,
                &apg_root,
                "foo",
                &content,
                &std::collections::BTreeMap::new(),
                None,
                Some(definition),
                &plan_files,
                None,
            )
            .expect("an Agent target resolves to its definition file")
        };

        let added = spawn_apg(
            &[
                "review",
                "add",
                target,
                "--body",
                "agent review",
                "--project",
                "foo",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "review add against an Agent target must attach: {}",
            String::from_utf8_lossy(&added.stderr)
        );

        let store = StampStore::open(&apg_root)
            .unwrap()
            .expect("review add must create the event log");
        let events: Vec<(u64, StampEvent)> = store.events().unwrap();
        assert_eq!(events.len(), 1, "review add appends exactly one event");
        match &events[0].1 {
            StampEvent::FeedbackOpened { sha, feedback } => {
                assert_eq!(feedback, "foo/feedback-1");
                assert_eq!(
                    sha, &expected,
                    "the opened event must name the definition file's computed content sha"
                );
            }
            other => panic!("expected a feedback-opened event, got {other:?}"),
        }

        let mirror = specs::transient_feedback_path(&apg_root, "foo", layers::Layer::Global);
        let recs = specs::read_jsonl::<Record>(&mirror).unwrap();
        assert!(
            recs.iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-1")),
            "the agent review must land in the global tier mirror"
        );
        assert!(
            recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == target
            )),
            "the Reviews edge to {target} must land beside the Feedback"
        );

        testutil::remove(&repo);
    }

    /// Pins the documented review-filable surface end to end: the `apg review
    /// add` usage names the four filable target classes and the refused ones,
    /// and each class behaves as documented — located code, a durable layer
    /// node, a plan-family node and an Agent definition file successfully,
    /// while planned code, a `Feedback` node and an `UnresolvedTarget` are
    /// refused naming class and reason and file nothing.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_add_filable_surface_is_pinned() {
        let (apg_root, repo, wt) = fixture("filable-surface");

        // The documented surface: the CLI usage names every filable class and
        // the refused ones.
        let usage_run = spawn_apg(&["review", "add"], &wt);
        assert!(
            !usage_run.status.success(),
            "review add with no target must refuse with its usage"
        );
        let usage = String::from_utf8_lossy(&usage_run.stderr);
        for expected in [
            "usage: apg review add <target-fqn>",
            "located code (Module/File/Struct/Function)",
            "durable layer node (<layer>.<type>.<name>)",
            "plan-family node (<project>/plan, <project>/plan.phase-<n>, \
             <project>/plan.phase-<n>.task-<k>)",
            "Agent definition (agent.<stem>)",
            "planned code nodes, Feedback nodes and UnresolvedTargets are refused",
        ] {
            assert!(
                usage.contains(expected),
                "review add usage must name `{expected}`, got:\n{usage}"
            );
        }

        // The fixture worktree carries the agent's real definition file, the
        // path its located `Agent` row names, with the scan re-anchored so the
        // review write reads a fresh graph.
        let definition = ".opencode/agents/implementer.md";
        std::fs::create_dir_all(wt.join(".opencode").join("agents")).unwrap();
        std::fs::write(wt.join(definition), "# implementer\n").unwrap();
        testutil::wt_commit(&wt, &[definition], "add implementer definition");
        testutil::write_scan_meta(
            &apg_root,
            Some(&wt_head(&wt)),
            false,
            "2026-09-07T00:00:00Z",
        );

        seed_plan_store(
            &apg_root,
            &feedback_sha_plan_records("P1", "P2", "T1", "pending"),
        );

        // Each documented filable class attaches.
        for target in [
            "github.com/x/y.Store",
            "implementation.note.design",
            "foo/plan.phase-01.task-1",
            "agent.implementer",
        ] {
            let body = format!("review {target}");
            let args: Vec<&str> = if target.starts_with("foo/plan") {
                vec!["review", "add", target, "--body", body.as_str()]
            } else {
                vec![
                    "review",
                    "add",
                    target,
                    "--body",
                    body.as_str(),
                    "--project",
                    "foo",
                ]
            };
            let added = spawn_apg(&args, &wt);
            assert!(
                added.status.success(),
                "review add against the filable target {target} must attach: {}",
                String::from_utf8_lossy(&added.stderr)
            );
        }

        // The three unreviewable classes seed into the branch graph and refuse
        // with the same class and reason the surface documents; a pathless code
        // node exercises the generic fallback refusal. Every refusal names the
        // same four review-filable target classes the usage does.
        {
            let _guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
            let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
            let conn = db.conn().unwrap();
            for statement in [
                "CREATE (s:Struct {fqn: 'github.com/x/y.Planned', path: '', start: 0, `end`: 0, start_line: 0, end_line: 0, code_type: '', status: 'planned'})",
                "CREATE (s:Struct {fqn: 'github.com/x/y.Pathless', path: '', start: 0, `end`: 0, start_line: 0, end_line: 0, code_type: ''})",
                "CREATE (f:Feedback {fqn: 'foo/feedback-seed', body: 'seed', status: 'open', disposition: ''})",
                "CREATE (u:UnresolvedTarget {fqn: 'fmt.Errorf', category: 'stdlib'})",
            ] {
                conn.query(statement)
                    .unwrap_or_else(|e| panic!("fixture statement failed: {e}\n{statement}"));
            }
        }
        let filable_classes = [
            "located code (Module/File/Struct/Function)",
            "durable layer node (<layer>.<type>.<name>)",
            "plan-family node (<project>/plan, <project>/plan.phase-<n>, \
             <project>/plan.phase-<n>.task-<k>)",
            "Agent definition (agent.<stem>)",
        ];
        for (target, class, reason) in [
            (
                "github.com/x/y.Planned",
                "planned code",
                "a `status: planned` code node has no source file until it is realized",
            ),
            (
                "foo/feedback-seed",
                "a Feedback node",
                "a Feedback node is a review item, not a file-backed review target",
            ),
            (
                "fmt.Errorf",
                "an UnresolvedTarget",
                "an unresolved symbol reference has no source file",
            ),
        ] {
            let added = spawn_apg(
                &[
                    "review",
                    "add",
                    target,
                    "--body",
                    "must refuse",
                    "--project",
                    "foo",
                ],
                &wt,
            );
            assert!(
                !added.status.success(),
                "review add against the unreviewable target {target} must be refused"
            );
            let stderr = String::from_utf8_lossy(&added.stderr);
            for expected in ["has no reviewable file", class, reason] {
                assert!(
                    stderr.contains(expected),
                    "the refusal for {target} must name `{expected}`: {stderr}"
                );
            }
            for expected in filable_classes {
                assert!(
                    stderr.contains(expected),
                    "the refusal for {target} must name the filable class `{expected}`: {stderr}"
                );
            }
        }
        {
            let target = "github.com/x/y.Pathless";
            let added = spawn_apg(
                &[
                    "review",
                    "add",
                    target,
                    "--body",
                    "must refuse",
                    "--project",
                    "foo",
                ],
                &wt,
            );
            assert!(
                !added.status.success(),
                "review add against the pathless target {target} must be refused"
            );
            let stderr = String::from_utf8_lossy(&added.stderr);
            assert!(
                stderr.contains("resolves to no tracked file"),
                "the fallback refusal for {target} must say it resolves to no tracked file: {stderr}"
            );
            for expected in filable_classes {
                assert!(
                    stderr.contains(expected),
                    "the fallback refusal for {target} must name the filable class `{expected}`: {stderr}"
                );
            }
        }

        // Exactly one event per successful add; the refusals filed nothing.
        let store = apg::artifacts::stamp::store::StampStore::open(&apg_root)
            .unwrap()
            .expect("review add must create the event log");
        let events: Vec<(u64, apg::artifacts::stamp::event::StampEvent)> = store.events().unwrap();
        assert_eq!(
            events.len(),
            4,
            "the four filable adds append one event each and the three refusals append none"
        );

        testutil::remove(&repo);
    }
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

/// The `(status, disposition)` of `fqn` in a transient mirror.
fn feedback_status(mirror: &Path, fqn: &str) -> (String, String) {
    specs::read_jsonl(mirror)
        .unwrap()
        .iter()
        .find_map(|r| match r {
            Record::Feedback {
                fqn: f,
                status,
                disposition,
                ..
            } if f == fqn => Some((status.clone(), disposition.clone())),
            _ => None,
        })
        .expect("feedback record present")
}
