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
use common::with_cwd;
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

/// The filing sha of `target` over a fresh status walk of the fixture's main
/// checkout — the probe the feedback-target-sha test compares across plan-store
/// writes. The plan store hangs off the project worktree's `apg` root; the
/// status walk is the main checkout's, exactly as the plan stamp suites build
/// their [`WorktreeContent`](apg::artifacts::stamp::identity::WorktreeContent).
fn feedback_target_sha_at(repo: &Repo, apg_root: &Path, target: &str) -> String {
    use apg::artifacts::stamp::identity::WorktreeContent;
    use apg::artifacts::stamp::relevant_set::feedback_target_sha;
    use apg::git::{RepoStatusSource, StatusSource};

    let git = testutil::git2_repo(repo);
    let status = RepoStatusSource::scan(&git)
        .capture()
        .expect("the fixture's one status walk must succeed");
    let content = WorktreeContent {
        repo: &git,
        status: &status,
    };
    let plan_files: Vec<String> = {
        let workdir = git
            .workdir()
            .expect("the fixture main checkout has a working tree");
        specs::plan_files(apg_root)
            .iter()
            .map(|path| apg::cache::rel_path_of(workdir, path.to_string_lossy().as_ref()))
            .collect()
    };
    let plan_store = if target.starts_with("foo/plan") {
        WorktreeContent::plan_store_bytes(apg_root, "foo")
    } else {
        None
    };
    feedback_target_sha(
        target,
        apg_root,
        "foo",
        &content,
        &std::collections::BTreeMap::new(),
        None,
        None,
        &plan_files,
        plan_store.as_deref(),
    )
    .expect("the fixture plan target resolves")
}

/// The filing sha of a durable authored-node `target` over a fresh status walk
/// of the project worktree that holds its node file — the probe the
/// durable-node feedback-target test compares across cross-tier node-file
/// writes. A durable node target folds its node file under the worktree that
/// owns it, so the status walk and `feedback_target_sha` both run against that
/// worktree.
fn feedback_node_target_sha_in_worktree(apg_root: &Path, wt: &Path, target: &str) -> String {
    use apg::artifacts::stamp::identity::WorktreeContent;
    use apg::artifacts::stamp::relevant_set::feedback_target_sha;
    use apg::git::{RepoStatusSource, StatusSource};

    let git = git2::Repository::open(wt).expect("the fixture worktree opens");
    let status = RepoStatusSource::scan(&git)
        .capture()
        .expect("the fixture's one status walk must succeed");
    let content = WorktreeContent {
        repo: &git,
        status: &status,
    };
    let plan_files: Vec<String> = {
        let workdir = git
            .workdir()
            .expect("the fixture worktree has a working tree");
        specs::plan_files(apg_root)
            .iter()
            .map(|path| apg::cache::rel_path_of(workdir, path.to_string_lossy().as_ref()))
            .collect()
    };
    feedback_target_sha(
        target,
        apg_root,
        "foo",
        &content,
        &std::collections::BTreeMap::new(),
        None,
        None,
        &plan_files,
        None,
    )
    .expect("the fixture durable node target resolves")
}

/// e2e tier -- real I/O: every test here writes/reads the transient tier
/// mirrors on disk and opens `db.lbug`. Each is `#[ignore]`d, so a plain
/// `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// A plan-family feedback target folds the plan's **definition** identity,
    /// never the store's raw bytes: a phase/task-definition edit moves the filing
    /// sha, while a `progress.jsonl` status flip and an issued
    /// `review:implementation-phase-<n>` review stamp (which lands in the stamp
    /// log, never the store's projection) move nothing. The bare
    /// `<project>/plan` target folds the whole-plan definition and behaves the
    /// same way.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/db.lbug/git); run via cargo test-e2e"]
    fn feedback_plan_target_sha_folds_the_definition_not_the_store_bytes() {
        use apg::plan_cmd::store::save_store;

        let (apg_root, repo, _wt) = plan_fixture("feedback-sha");

        // Phase 1 carries a second, permanently non-done task: the phase can
        // never derive complete — completion requires a non-empty task set (a
        // phase owning at least one task), every task `done` or `cancelled`, a
        // valid `review:implementation-phase-<n>` stamp and zero open Feedback —
        // so its one-way completion latch never flips and the phase file gains
        // no `completion` field — the definition fold pinned stays clean.
        let records = |phase_one_title: &str,
                       phase_two_title: &str,
                       task_one_title: &str,
                       task_one_status: &str| {
            let mut records = feedback_sha_plan_records(
                phase_one_title,
                phase_two_title,
                task_one_title,
                task_one_status,
            );
            records.push(Record::Task {
                fqn: "foo/plan.phase-01.task-2".to_string(),
                title: "guard".to_string(),
                status: "planned".to_string(),
            });
            for task in ["foo/plan.phase-01.task-1", "foo/plan.phase-01.task-2"] {
                records.push(Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: task.to_string(),
                    properties: layers::NodeProperties::default(),
                });
            }
            records
        };

        let targets = ["foo/plan.phase-01.task-1", "foo/plan.phase-01", "foo/plan"];
        let shas = |records: &[Record]| {
            save_store(&apg_root, "foo", records).unwrap();
            targets.map(|target| feedback_target_sha_at(&repo, &apg_root, target))
        };

        // The authored definition.
        let before = shas(&records("P1", "P2", "T1", "pending"));

        // Editing the sibling phase moves only the whole-plan fold: the bare
        // `<project>/plan` target folds every phase and task, while phase 1's
        // target and its task's target see nothing.
        let sibling = shas(&records("P1", "P2b", "T1", "pending"));
        assert_ne!(
            sibling[2], before[2],
            "the whole-plan target must fold phase 2's definition"
        );
        assert_eq!(
            sibling[0], before[0],
            "a sibling phase edit must not move phase 1's task target"
        );
        assert_eq!(
            sibling[1], before[1],
            "a sibling phase edit must not move phase 1's target"
        );

        // A task-definition edit moves every plan target: the task's own sha, its
        // phase's and the whole-plan fold.
        let edited = shas(&records("P1", "P2b", "T1b", "pending"));
        for (i, target) in targets.iter().enumerate() {
            assert_ne!(
                edited[i], before[i],
                "a definition edit must move `{target}`"
            );
        }

        // A `progress.jsonl` status flip is not content: no target moves.
        let flipped = shas(&records("P1", "P2b", "T1b", "done"));
        assert_eq!(
            flipped, edited,
            "a progress.jsonl status flip must move no plan target"
        );

        // An issued `review:implementation-phase-<n>` stamp is the phase
        // review's evidence: it lands in the stamp log, never in the plan
        // store's definition projection, so no target moves.
        testutil::issue_implementation_phase_stamps(&apg_root, "foo").unwrap();
        let reviewed = targets.map(|target| feedback_target_sha_at(&repo, &apg_root, target));
        assert_eq!(
            reviewed, flipped,
            "an issued implementation-phase review stamp must move no plan target"
        );

        testutil::remove(&repo);
    }

    /// A plan-family feedback target's content sha folds its plan definition
    /// alone: a tracked commit editing the code file a task's `file modify`
    /// operation edge targets (`store.go`) leaves the task, phase and whole-plan
    /// targets' filing shas unchanged, while a task-definition edit still moves
    /// them.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/plan store/db.lbug/git); run via cargo test-e2e"]
    fn plan_family_feedback_target_sha_ignores_touched_code() {
        use apg::plan_cmd::store::save_store;

        let (apg_root, repo, _wt) = plan_fixture("feedback-touched-code");
        let task = "foo/plan.phase-01.task-1";
        let targets = [task, "foo/plan.phase-01", "foo/plan"];

        // The code file `task` targets exists and is tracked before the sha is
        // taken, so the later edit is a content change to an existing file.
        repo.write("store.go", "package store\n\nfunc initial() {}\n");
        repo.commit_all("add the code file the task targets");

        let records = |task_title: &str| {
            let mut records = feedback_sha_plan_records("P1", "P2", task_title, "pending");
            records.push(Record::FileModify {
                from: task.to_string(),
                to: "store.go".to_string(),
            });
            records
        };
        let shas = |task_title: &str| {
            save_store(&apg_root, "foo", &records(task_title)).unwrap();
            targets.map(|target| feedback_target_sha_at(&repo, &apg_root, target))
        };

        let before = shas("T1");

        // Editing the code file the task's operation edge targets moves no
        // plan-family target's filing sha: the plan definition alone is folded.
        repo.write("store.go", "package store\n\nfunc edited() {}\n");
        repo.commit_all("edit the code file the task targets");
        assert_eq!(
            std::fs::read_to_string(repo.root.join("store.go")).unwrap(),
            "package store\n\nfunc edited() {}\n",
            "the commit must land the edited code file"
        );
        let touched = targets.map(|target| feedback_target_sha_at(&repo, &apg_root, target));
        assert_eq!(
            touched, before,
            "a plan-family feedback target's content sha must not fold a code file its task targets"
        );

        // A task-definition edit still moves every plan-family target: the sha
        // folds the plan definition alone.
        let defined = shas("T1b");
        for (i, target) in targets.iter().enumerate() {
            assert_ne!(
                defined[i], before[i],
                "a task-definition edit must move the plan-family target `{target}`"
            );
        }

        testutil::remove(&repo);
    }

    /// A durable authored-node feedback target folds its node file through
    /// `feedback_target_sha`'s structured node entry (`entry_for_path` →
    /// `node_entry_for_path` → the node's canonical bytes: body, properties and
    /// out-edges, in-edges excluded). A later-tier edge write into the reviewed
    /// predecessor node — the domain service's `driven-by` out half paired with
    /// the matching in half written into the requirement's node file — leaves
    /// the filing sha unchanged, while a body edit and a property edit each move
    /// it.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn feedback_durable_node_target_sha_ignores_a_later_tier_edge_and_moves_on_own_edits() {
        use apg::artifacts::stamp::identity::WorktreeContent;
        use apg::artifacts::stamp::relevant_set::entry_for_path;
        use apg::artifacts::stamp::sha::content_sha;
        use apg::git::{RepoStatusSource, StatusSource};

        let (apg_root, repo, wt) = fixture("feedback-node-fold");
        let target = "requirements.requirement.timer";
        let req_rel = "apg/layers/requirements/requirement/timer.json";
        let req_file = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "timer",
        );
        let filing_sha = || feedback_node_target_sha_in_worktree(&apg_root, &wt, target);
        let initial = filing_sha();

        // The target's filing sha is exactly the content sha of its node file's
        // structured entry — `entry_for_path` over the reviewed requirement's
        // node file, never the raw node-file bytes.
        let git = git2::Repository::open(&wt).unwrap();
        let status = RepoStatusSource::scan(&git).capture().unwrap();
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };
        let entry = entry_for_path(req_rel, &content).unwrap();
        assert_eq!(
            initial,
            content_sha(&[entry]),
            "a durable node feedback target folds its entry_for_path entry"
        );

        let parse = || -> apg::layers::NodeFile {
            serde_json::from_str(
                &std::fs::read_to_string(&req_file).expect("the requirement node file is on disk"),
            )
            .expect("the requirement node file parses as a NodeFile")
        };
        let mut req = parse();
        let raw_before = std::fs::read_to_string(&req_file).unwrap();

        // A later-tier edge write: the domain service's `driven-by` out half
        // paired with the matching in half written into the reviewed
        // requirement's node file. The node file on disk changes, but only its
        // excluded `in` half, so the structured node entry — and the filing
        // sha — do not move.
        let mut svc = testutil::node("domain", "service", "order-service");
        svc.body = "take orders".to_string();
        svc.out.push(testutil::out_edge("driven-by", target));
        req.in_edges.push(testutil::in_edge(
            "driven-by",
            "domain.service.order-service",
        ));
        apg::layers::write_node(&apg_root, &svc).unwrap();
        apg::layers::write_node(&apg_root, &req).unwrap();
        let raw_after = std::fs::read_to_string(&req_file).unwrap();
        assert_ne!(
            raw_before, raw_after,
            "the later-tier edge's in half lands in the reviewed requirement node file"
        );
        assert_eq!(
            filing_sha(),
            initial,
            "a later-tier edge write into the reviewed requirement leaves the filing sha unchanged"
        );

        // A body edit on the reviewed requirement moves the filing sha.
        req.body = "timer, revised".to_string();
        apg::layers::write_node(&apg_root, &req).unwrap();
        let after_body = filing_sha();
        assert_ne!(
            after_body, initial,
            "a body edit on the reviewed requirement moves the filing sha"
        );

        // A property edit on the reviewed requirement moves the filing sha again.
        req.properties.insert("short".to_string(), "T".to_string());
        apg::layers::write_node(&apg_root, &req).unwrap();
        let after_property = filing_sha();
        assert_ne!(
            after_property, after_body,
            "a property edit on the reviewed requirement moves the filing sha"
        );

        testutil::remove(&repo);
    }

    /// `apg review add` files the item against the reviewed target's current
    /// content identity: it resolves the target's sha through the one shared
    /// feedback resolver and appends a `feedback-opened` event naming it,
    /// through the store's typed append path. The event's sha is exactly what
    /// the resolver computes for that target over the same worktree — not a
    /// caller input, and not the target's name.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_appends_a_feedback_opened_event_naming_the_computed_target_sha() {
        use apg::artifacts::stamp::event::StampEvent;
        use apg::artifacts::stamp::store::StampStore;
        use apg::plan_cmd::store::save_store;

        let (apg_root, repo, _wt) = plan_fixture("opened-event");
        save_store(
            &apg_root,
            "foo",
            &feedback_sha_plan_records("P1", "P2", "T1", "pending"),
        )
        .unwrap();

        let target = "foo/plan.phase-01.task-1";
        let expected = feedback_target_sha_at(&repo, &apg_root, target);

        let p = parse_args(&[target.to_string(), "--body".to_string(), "x".to_string()]);
        apply_review_add(&apg_root, &p).unwrap();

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
                    "the opened event must name the target's computed content sha"
                );
            }
            other => panic!("expected a feedback-opened event, got {other:?}"),
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn wont_fix_is_not_terminal_until_reviewer_resolves() {
        let (apg_root, repo, _wt) = fixture("wont-fix");

        // A transient plan with a task, plus an open Feedback reviewing it.
        let path = specs::plan_jsonl_path(&apg_root, "foo");
        let records = [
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
            Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
            },
        ];
        // The plan itself lands in the split store and only the feedback pair in
        // the plans-tier companion: a plan-family target's filing sha folds the
        // store, and a legacy single-file plan in the companion would collide
        // with the store's records on projection.
        let (plan_records, feedback_records) = records.split_at(records.len() - 2);
        seed_plan_store(&apg_root, plan_records);
        artifacts::write_jsonl_and_reingest(&apg_root, &path, "foo", feedback_records).unwrap();

        // Writer actions with --wont-fix: a *proposal*, not terminal.
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("wont-fix".to_string()),
        )
        .unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        let f = recs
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
        assert_eq!(f, ("actioned".to_string(), "wont-fix".to_string()));

        // A wont-fix actioned item is NOT terminal: the reviewer must approve.
        // Reject reopens it (writer must rework).
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "open",
            Some("rejected".to_string()),
        )
        .unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        let f = recs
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
        assert_eq!(f, ("open".to_string(), "rejected".to_string()));

        // The reviewer may instead approve (resolve) — terminal.
        set_feedback_at(&apg_root, "foo/feedback-1", "foo", "resolved", None).unwrap();
        let recs = specs::read_jsonl(&path).unwrap();
        let f = recs
            .iter()
            .find_map(|r| match r {
                Record::Feedback { fqn, status, .. } if fqn == "foo/feedback-1" => {
                    Some(status.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(f, "resolved");

        testutil::remove(&repo);
    }

    /// The status verbs append the matching event naming the reviewed target's
    /// **current** content sha, and the mirror status is the fold's, not the
    /// verb's: the four-event lifecycle `open → actioned → resolved → rejected`
    /// reads the store back at every step, the mirror agrees with the fold each
    /// time, and a rejection reopens the item in `apg review list`.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn feedback_lifecycle_appends_each_event_with_the_current_target_sha() {
        use apg::artifacts::stamp::event::StampEvent;
        use apg::artifacts::stamp::fold::fold_events;
        use apg::artifacts::stamp::store::StampStore;
        use apg::plan_cmd::store::save_store;

        let (apg_root, repo, wt) = plan_fixture("lifecycle");
        // The store's own bucket layout, not a flat phase-1 file: a resolve on
        // the plan-family item re-derives the latch through the store's one
        // write, which rebuckets the whole store — a canonical seed keeps every
        // re-seed beside it free of a duplicate phase record.
        save_store(
            &apg_root,
            "foo",
            &feedback_sha_plan_records("P1", "P2", "T1", "pending"),
        )
        .unwrap();
        let target = "foo/plan.phase-01.task-1";
        let fqn = "foo/feedback-1";
        let mirror = specs::transient_feedback_path(&apg_root, "foo", layers::Layer::Plans);

        // Every read is the store on disk, never a value captured off the write.
        let events_at = |n: usize| -> Vec<(u64, StampEvent)> {
            let events: Vec<(u64, StampEvent)> = StampStore::open(&apg_root)
                .unwrap()
                .expect("the event log exists")
                .events()
                .unwrap();
            assert_eq!(events.len(), n, "one appended event per lifecycle step");
            events
        };
        let folded_status = |events: &[(u64, StampEvent)]| {
            fold_events(events, &[fqn.to_string()])
                .feedback
                .get(fqn)
                .map(|(s, _)| s.clone())
        };

        // open — `review add` files the item and its `feedback-opened` event.
        let p = parse_args(&[
            target.to_string(),
            "--body".to_string(),
            "lifecycle".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();
        let events = events_at(1);
        let opened_sha = match &events[0].1 {
            StampEvent::FeedbackOpened { sha, feedback } => {
                assert_eq!(feedback, fqn);
                sha.clone()
            }
            other => panic!("expected a feedback-opened event, got {other:?}"),
        };
        assert_eq!(folded_status(&events).as_deref(), Some("open"));
        assert_eq!(feedback_status(&mirror, fqn).0, "open");

        // actioned — the coordinator actions; the target is unchanged, so the
        // event names the same content sha the item was filed against.
        set_feedback_at(&apg_root, fqn, "foo", "actioned", Some("fixed".to_string())).unwrap();
        let events = events_at(2);
        match &events[1].1 {
            StampEvent::FeedbackActioned { sha, feedback } => {
                assert_eq!(feedback, fqn);
                assert_eq!(
                    sha, &opened_sha,
                    "an unchanged target must not move the sha"
                );
            }
            other => panic!("expected a feedback-actioned event, got {other:?}"),
        }
        assert_eq!(folded_status(&events).as_deref(), Some("actioned"));
        assert_eq!(
            feedback_status(&mirror, fqn),
            ("actioned".to_string(), "fixed".to_string())
        );

        // resolved — terminal, and the resolve event's sha is the fold's trusted
        // sha for the item.
        set_feedback_at(&apg_root, fqn, "foo", "resolved", None).unwrap();
        let events = events_at(3);
        match &events[2].1 {
            StampEvent::FeedbackResolved { sha, feedback } => {
                assert_eq!(feedback, fqn);
                assert_eq!(
                    sha, &opened_sha,
                    "an unchanged target must not move the sha"
                );
            }
            other => panic!("expected a feedback-resolved event, got {other:?}"),
        }
        let (status, trusted) = fold_events(&events, &[fqn.to_string()])
            .feedback
            .get(fqn)
            .cloned()
            .expect("the item has a folded lifecycle");
        assert_eq!(status, "resolved");
        assert_eq!(trusted.as_deref(), Some(opened_sha.as_str()));
        assert_eq!(feedback_status(&mirror, fqn).0, "resolved");

        // rejected — the reviewed target's definition moved first, so the event
        // must name the *current* sha, and the fold reopens the item. The store
        // write carries the companion's live item beside the moved definition,
        // so re-seeding never drops the Feedback it is about to reject.
        let mut reseeded: Vec<Record> = specs::read_jsonl(&mirror).unwrap();
        reseeded.extend(feedback_sha_plan_records("P1", "P2", "T1b", "pending"));
        save_store(&apg_root, "foo", &reseeded).unwrap();
        set_feedback_at(&apg_root, fqn, "foo", "open", Some("rejected".to_string())).unwrap();
        let events = events_at(4);
        match &events[3].1 {
            StampEvent::FeedbackRejected { sha, feedback } => {
                assert_eq!(feedback, fqn);
                assert_ne!(
                    sha, &opened_sha,
                    "a rejection after a target edit must name the target's current sha"
                );
            }
            other => panic!("expected a feedback-rejected event, got {other:?}"),
        }
        assert_eq!(folded_status(&events).as_deref(), Some("open"));
        assert_eq!(
            feedback_status(&mirror, fqn),
            ("open".to_string(), "rejected".to_string())
        );

        // `apg review list` reads that mirror status: the rejection shows the
        // item open again.
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines()
                .any(|l| l == "foo/feedback-1,open,rejected,foo/plan.phase-01.task-1"),
            "the reopened item must list as open: {out}"
        );

        testutil::remove(&repo);
    }

    /// Resolving the **bare** `<project>/plan` item survives the plan store
    /// losing its phase records: `apg plan phase rm … --force` cascades only a
    /// departing phase/task/planned target's items, so the bare-plan item and a
    /// plan-wide planned node no task names stay behind. The resolve must still
    /// succeed, persisting the resolution with no plan-store write — the latch
    /// read runs before the event append, and a store holding no phase has
    /// nothing to latch.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn bare_plan_resolve_without_a_phase_persists_the_resolution_and_latches_nothing() {
        use apg::artifacts::stamp::event::StampEvent;
        use apg::artifacts::stamp::store::StampStore;
        use apg::plan_cmd::store::{load_store, save_store};

        let (apg_root, repo, wt) = plan_fixture("bare-plan-resolve");
        // One phase with one task, so `plan phase rm --force` can empty the phase
        // records — beside a plan-wide planned node no task names, which the
        // removal leaves behind (the store stays non-empty and phase-free).
        save_store(
            &apg_root,
            "foo",
            &[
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
                Record::PlannedNode {
                    fqn: "github.com/x/y.Future".to_string(),
                    kind: "struct".to_string(),
                    name: "Future".to_string(),
                    parent: "github.com/x/y".to_string(),
                },
            ],
        )
        .unwrap();
        let fqn = "foo/feedback-1";
        let mirror = specs::transient_feedback_path(&apg_root, "foo", layers::Layer::Plans);

        // The implicit plan is the target: no phase record names it.
        let p = parse_args(&[
            "foo/plan".to_string(),
            "--body".to_string(),
            "plan review".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // `--force` removes the store's only phase; the item on the bare plan
        // target survives, because the cascade removes only a departing
        // phase/task/planned target's items.
        let removed = spawn_apg(&["plan", "phase", "rm", "foo", "1", "--force"], &wt);
        assert!(
            removed.status.success(),
            "{}",
            String::from_utf8_lossy(&removed.stderr)
        );
        assert!(
            !load_store(&apg_root, "foo")
                .unwrap()
                .iter()
                .any(|r| matches!(r, Record::PlanPhase { .. })),
            "the store must hold no phase after the forced removal"
        );
        assert_eq!(feedback_status(&mirror, fqn).0, "open");

        // The store's content before the resolve: the resolve must add nothing.
        let store_dir = specs::plan_store_dir(&apg_root);
        let snapshot = || -> Vec<(PathBuf, Vec<u8>)> {
            specs::jsonl_files(&store_dir)
                .into_iter()
                .map(|path| {
                    let bytes = std::fs::read(&path).unwrap();
                    (path, bytes)
                })
                .collect()
        };
        let before = snapshot();
        assert!(
            !before.is_empty(),
            "the phase-free store must still hold the planned node"
        );

        set_feedback_at(&apg_root, fqn, "foo", "resolved", None).unwrap();

        // The resolution is persisted once — never a write followed by a refusal.
        let events = StampStore::open(&apg_root)
            .unwrap()
            .expect("the event log exists")
            .events()
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|(_, e)| matches!(e, StampEvent::FeedbackResolved { .. }))
                .count(),
            1,
            "the resolve must append exactly one event"
        );
        assert_eq!(feedback_status(&mirror, fqn).0, "resolved");
        assert_eq!(
            snapshot(),
            before,
            "a plan-family resolve with no phase has nothing to latch and writes nothing to the plan store"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn first_review_without_transient_files_numbers_feedback_1() {
        // Numbering quirk fix (note-27): the shared `<project>/feedback-<n>`
        // namespace starts at 1 even when NO transient file exists yet — a
        // plan-less project reviewing a durable/code node. The first review
        // must land `foo/feedback-1` (never `feedback-0`); a second review
        // lands `foo/feedback-2` (the counter is shared across mirrors).
        let (apg_root, repo, _wt) = fixture("first-number");

        // The fixture starts with no plan store and no tier mirrors at all.
        for f in specs::project_transient_files(&apg_root, "foo") {
            assert!(
                !f.exists(),
                "fixture must start with no transient file: {}",
                f.display()
            );
        }

        // First review: a code node → the implementation tier mirror.
        let p = parse_args(&[
            "github.com/x/y.Store".to_string(),
            "--body".to_string(),
            "code review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // Second review: a durable node → the requirements tier mirror.
        let p = parse_args(&[
            "requirements.requirement.timer".to_string(),
            "--body".to_string(),
            "req review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // The mirrors carry feedback-1 then feedback-2 — no 0 slot.
        let impl_mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let req_mirror = apg_root
            .join(specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        let impl_recs = specs::read_jsonl(&impl_mirror).unwrap();
        let req_recs = specs::read_jsonl(&req_mirror).unwrap();
        assert!(
            impl_recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-1"
            )),
            "the first review of a plan-less project must number feedback-1"
        );
        assert!(
            req_recs.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-2"
            )),
            "the second review must number feedback-2"
        );

        // Both round-trip into the branch DB; the 0 slot never exists.
        let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        assert!(db.has_node("foo/feedback-1"), "feedback-1 node dropped");
        assert!(db.has_node("foo/feedback-2"), "feedback-2 node dropped");
        assert!(
            !db.has_node("foo/feedback-0"),
            "feedback-0 must never be created"
        );
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("github.com/x/y.Store"),
            "feedback-1 reviews edge dropped: {out}"
        );
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-2'})-[:Reviews]->(n) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("requirements.requirement.timer"),
            "feedback-2 reviews edge dropped: {out}"
        );
        drop(db);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_roundtrips_reviews_edge_to_task_and_code() {
        // `apg review add <target>` attaches an open Feedback with a Reviews
        // edge; the edge survives the re-ingest for both a plan/task target
        // and a code target (which needs an explicit --project). Both halves
        // land in `.trans` — the plan store for the task, the implementation
        // tier mirror for the code node.
        let (apg_root, repo, _wt) = fixture("roundtrip");

        // A transient plan with one task, seeded into the split store (a plan
        // target's filing sha reads the store, not the companion).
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
        let p = parse_args(&[
            "foo/plan.phase-01.task-1".to_string(),
            "--body".to_string(),
            "task review".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // Review a code node (needs --project — routes to the implementation
        // tier mirror, NOT the plan file).
        let p = parse_args(&[
            "github.com/x/y.Store".to_string(),
            "--body".to_string(),
            "code review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // The Feedback nodes round-trip WITH their Reviews edges.
        let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        assert!(db.has_node("foo/feedback-1"), "feedback-1 node dropped");
        assert!(db.has_node("foo/feedback-2"), "feedback-2 node dropped");
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("foo/plan.phase-01.task-1"),
            "task reviews edge dropped: {out}"
        );
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-2'})-[:Reviews]->(n:Struct) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("github.com/x/y.Store"),
            "code reviews edge dropped: {out}"
        );
        drop(db);

        // Both halves live in `.trans`: the task review in the plan store,
        // the code review in the implementation tier mirror — and the legacy
        // durable stores never exist.
        let task_recs = specs::read_jsonl(&specs::plan_jsonl_path(&apg_root, "foo")).unwrap();
        assert!(
            task_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "foo/plan.phase-01.task-1"
            )),
            "task review must co-locate with the plan records"
        );
        let impl_mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let code_recs = specs::read_jsonl(&impl_mirror).unwrap();
        assert!(
            code_recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-2" && to == "github.com/x/y.Store"
            )),
            "code review must land in the implementation tier mirror"
        );
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );
        assert!(
            !apg_root.join("notes").exists(),
            "apg/notes must never be written"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_add_roundtrips_reviews_edge_to_note() {
        // A review of a durable `Note` target must land a
        // `Feedback-[:Reviews]->Note` edge in db.lbug. Before the Reviews-only
        // `(Feedback, Note)` pair existed, `rel_pair_allowed` refused the pair
        // and `merge_edge` silently dropped the edge — the Feedback survived
        // but `apg review list` could not show it.
        let (apg_root, repo, _wt) = fixture("note-roundtrip");

        let p = parse_args(&[
            "implementation.note.design".to_string(),
            "--body".to_string(),
            "note review".to_string(),
            "--project".to_string(),
            "foo".to_string(),
        ]);
        apply_review_add(&apg_root, &p).unwrap();

        // A fresh DB read (equivalent to a new apg_query process) sees both the
        // Feedback node and the Reviews edge to the Note.
        let db = artifacts::ArtifactDb::open_read_only(&apg_root).unwrap();
        assert!(db.has_node("foo/feedback-1"), "feedback-1 node dropped");
        let out = db
            .conn()
            .unwrap()
            .query("MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(n:Note) RETURN n.fqn")
            .unwrap()
            .to_string();
        assert!(
            out.contains("implementation.note.design"),
            "note reviews edge dropped: {out}"
        );
        drop(db);

        // Both halves live in the implementation tier mirror (the reviewed
        // node's tier), not the plan store.
        let mirror = apg_root
            .join(specs::TRANS)
            .join("implementation")
            .join("foo.jsonl");
        let recs = specs::read_jsonl(&mirror).unwrap();
        assert!(
            recs.iter().any(|r| matches!(
                r,
                Record::Reviews { from, to }
                    if from == "foo/feedback-1" && to == "implementation.note.design"
            )),
            "the note review must land in the implementation tier mirror"
        );

        testutil::remove(&repo);
    }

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

    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_all_tier_mirrors_and_status_verbs_never_commit() {
        // Transience surface completion (SPEC §5): the task-1 test covers the
        // requirements/implementation tier mirrors, the plan store, and one
        // action; this closes the rest — a review of a domain, a solution,
        // and a global target each land their Feedback + Reviews halves in
        // that tier's `.trans` mirror, and the action/resolve/reject status
        // verbs write through the same transient files. Review state dies
        // with the branch: the project branch HEAD (where an auto-commit
        // would land), the main HEAD, and the tree all stay untouched.
        let (apg_root, repo, wt) = fixture("all-tiers");
        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // One review per untested tier mirror (the fixture DB carries one
        // durable node per file-backed tier).
        for (target, tier, n) in [
            ("domain.entity.order", "domain", 1u64),
            ("solution.system.checkout", "solution", 2),
            ("global.constraint.law", "global", 3),
        ] {
            let p = parse_args(&[
                target.to_string(),
                "--body".to_string(),
                format!("{tier} review"),
                "--project".to_string(),
                "foo".to_string(),
            ]);
            apply_review_add(&apg_root, &p).unwrap();

            // Both halves land in the tier dir of the attached node.
            let mirror = apg_root.join(specs::TRANS).join(tier).join("foo.jsonl");
            let recs = specs::read_jsonl(&mirror).unwrap();
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::Feedback { fqn, .. } if fqn == &format!("foo/feedback-{n}")
                )),
                "{tier} mirror must carry feedback-{n}"
            );
            assert!(
                recs.iter().any(|r| matches!(
                    r,
                    Record::Reviews { from, to }
                        if from == &format!("foo/feedback-{n}") && to == target
                )),
                "{tier} mirror must carry the Reviews edge beside its Feedback"
            );
        }

        // The status verbs find feedback across the mirrors and write through
        // the same transient files: action, resolve (terminal), reject.
        set_feedback_at(
            &apg_root,
            "foo/feedback-1",
            "foo",
            "actioned",
            Some("fixed".to_string()),
        )
        .unwrap();
        set_feedback_at(&apg_root, "foo/feedback-2", "foo", "resolved", None).unwrap();
        set_feedback_at(
            &apg_root,
            "foo/feedback-3",
            "foo",
            "open",
            Some("rejected".to_string()),
        )
        .unwrap();
        let status_of = |recs: &[Record], fqn: &str| -> (String, String) {
            recs.iter()
                .find_map(|r| match r {
                    Record::Feedback {
                        fqn: f,
                        status,
                        disposition,
                        ..
                    } if f == fqn => Some((status.clone(), disposition.clone())),
                    _ => None,
                })
                .unwrap()
        };
        let dom = specs::read_jsonl(&apg_root.join(specs::TRANS).join("domain").join("foo.jsonl"))
            .unwrap();
        let sol = specs::read_jsonl(
            &apg_root
                .join(specs::TRANS)
                .join("solution")
                .join("foo.jsonl"),
        )
        .unwrap();
        let glo = specs::read_jsonl(&apg_root.join(specs::TRANS).join("global").join("foo.jsonl"))
            .unwrap();
        assert_eq!(
            status_of(&dom, "foo/feedback-1"),
            ("actioned".to_string(), "fixed".to_string())
        );
        assert_eq!(
            status_of(&sol, "foo/feedback-2"),
            ("resolved".to_string(), String::new())
        );
        assert_eq!(
            status_of(&glo, "foo/feedback-3"),
            ("open".to_string(), "rejected".to_string())
        );

        // Never in the legacy durable stores.
        assert!(
            !apg_root.join("specs").exists(),
            "apg/specs must never be written"
        );
        assert!(
            !apg_root.join("notes").exists(),
            "apg/notes must never be written"
        );

        // Review state dies with the branch: nothing was committed.
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "feedback writes are transient — the project branch HEAD must not move"
        );
        assert_eq!(
            repo.head_sha(),
            head_before,
            "feedback writes must never move the main HEAD either"
        );
        assert!(
            repo.is_clean(),
            "the tree must stay clean — the mirrors are gitignored"
        );

        testutil::remove(&repo);
    }

    /// `cmd_review` dispatches exactly
    /// `add`/`action`/`resolve`/`reject`/`list`, rejects any other subcommand,
    /// and the feedback body is immutable across the status verbs (only
    /// status/disposition change). Review writes stay transient.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_surface_dispatch_unchanged() {
        let (apg_root, repo, wt) = fixture("surface");

        // No subcommand: usage names exactly the five verbs.
        let err = cmd_review(&[]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("add|action|resolve|reject|list"), "{msg}");

        // Any other subcommand is rejected (no create/update/rm vocabulary).
        for bogus in ["update", "rm", "create", "attach"] {
            let err = cmd_review(&av(&[bogus])).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("unknown apg review subcommand: {bogus}")),
                "{err}"
            );
        }

        let head_before = repo.head_sha();
        let branch_head_before = wt_head(&wt);

        // One cwd hold for the whole surface: `cmd_review` resolves `apg/`
        // by walking up from cwd, so every command fits under a single
        // `CWD_LOCK` acquisition instead of one per call. The test's own
        // work is sub-second; it was the five separate re-queues on the
        // process-wide lock that pushed it past libtest's 60s warning.
        with_cwd(&wt, || {
            // `add` dispatches and routes the Feedback + Reviews halves to
            // the attached node's tier mirror.
            cmd_review(&av(&[
                "add",
                "domain.entity.order",
                "--body",
                "surface body",
                "--project",
                "foo",
            ]))
            .unwrap();
            let mirror = apg_root.join(specs::TRANS).join("domain").join("foo.jsonl");
            let (feedback_fqn, body) = {
                let recs = specs::read_jsonl(&mirror).unwrap();
                let feedback = recs
                    .iter()
                    .find_map(|r| match r {
                        Record::Feedback {
                            fqn, body, status, ..
                        } => Some((fqn.clone(), body.clone(), status.clone())),
                        _ => None,
                    })
                    .expect("add lands a Feedback record");
                assert_eq!(feedback.2, "open", "a new Feedback starts open");
                assert!(
                    recs.iter().any(|r| matches!(
                        r,
                        Record::Reviews { from, to }
                            if from == &feedback.0 && to == "domain.entity.order"
                    )),
                    "the Reviews edge lands beside its Feedback"
                );
                (feedback.0, feedback.1)
            };
            assert_eq!(body, "surface body");

            // `list` dispatches (read-only) — no store change.
            let mirror_before = std::fs::read_to_string(&mirror).unwrap();
            cmd_review(&av(&["list", "domain.entity.order"])).unwrap();
            assert_eq!(std::fs::read_to_string(&mirror).unwrap(), mirror_before);

            // `action` → `actioned`/`fixed`; the body never changes.
            cmd_review(&av(&["action", &feedback_fqn, "--fix"])).unwrap();
            assert_eq!(
                feedback_status(&mirror, &feedback_fqn),
                ("actioned".to_string(), "fixed".to_string())
            );
            assert_eq!(
                feedback_body(&mirror, &feedback_fqn),
                "surface body",
                "the feedback body is immutable across action"
            );

            // `reject` → back to `open`/`rejected`; body still immutable.
            cmd_review(&av(&["reject", &feedback_fqn])).unwrap();
            assert_eq!(
                feedback_status(&mirror, &feedback_fqn),
                ("open".to_string(), "rejected".to_string())
            );
            assert_eq!(feedback_body(&mirror, &feedback_fqn), "surface body");

            // `resolve` → terminal `resolved`; the prior disposition is preserved
            // (resolve passes no disposition — unchanged semantics); body immutable.
            cmd_review(&av(&["resolve", &feedback_fqn])).unwrap();
            assert_eq!(
                feedback_status(&mirror, &feedback_fqn),
                ("resolved".to_string(), "rejected".to_string())
            );
            assert_eq!(feedback_body(&mirror, &feedback_fqn), "surface body");
        });

        // Review writes stay transient: neither the main nor the project branch
        // HEAD moves and the tree stays clean.
        assert_eq!(repo.head_sha(), head_before, "the main HEAD must not move");
        assert_eq!(
            wt_head(&wt),
            branch_head_before,
            "the project branch HEAD must not move"
        );
        assert!(
            repo.is_clean(),
            "the mirror is gitignored — tree stays clean"
        );

        testutil::remove(&repo);
    }

    /// A Feedback whose target is removed **out of band** is a *retained*
    /// record, not a policed one: `feedback-follows-its-target`
    /// (`global.constraint.feedback-follows-its-target`) deletes an item
    /// together with its `Reviews` edge only through the paths it governs — an
    /// explicit removal (`apg node rm`) and a whole-tree scan that sees its
    /// target depart from the scanned tree — so an out-of-band target removal
    /// is the case the law does not police. This test constructs exactly that
    /// case through the **direct** `apg::layers::write_project` primitive,
    /// which writes and projects the node-file delta alone and never runs the
    /// explicit-removal cascade (`apg node rm` would delete the item and its
    /// `Reviews` edge in one operation).
    ///
    /// The branch DB projection drops the removed node and therefore cannot
    /// project the `Reviews` edge, while the transient record set still holds
    /// both halves — which is why `apg review list` reports the retained item
    /// and marks its absent target with the exact
    /// `<target> (removed target)` cell, and an item carrying no `Reviews`
    /// reference at all `(no target)`. The item still closes through the same
    /// `apg review reject|resolve <fqn>` surfaces as any other.
    ///
    /// Durable node writes and transient `apg review …` writes both route
    /// through the worktree's live session (lazily started on the first
    /// request), whose one held connection serves every request in order, so
    /// the reviewed node's add and removal and the review writes run between
    /// the add (which the review attaches to) and the removal (which leaves
    /// the item retained).
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_list_marks_orphaned_target_and_closes_by_fqn() {
        let (apg_root, repo, wt) = fixture("orphan");

        // The reviewed node is seeded through the DIRECT primitive: the review
        // fixture's base is deliberately partial, so it is not whole-model
        // valid (a judgement `apg spec lint` and the merge gate make, not the
        // write boundary — that contract is pinned in `node_cmd_e2e`), and
        // review's own subject is the transient record set, not the durable
        // write path. The write gate still demands a current predecessor: the
        // fixture delta is fail-safe-true (its base tree carries no
        // `apg/layers/**`), so a requirements write needs a current
        // `review:global`.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(
            &apg_root,
            &[testutil::node("requirements", "requirement", "gone")],
            &[],
        )
        .unwrap();

        // Review it while it exists: both halves land in the requirements
        // mirror and the Reviews edge resolves in the DB.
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
        // the explicit-removal cascade: `apg node rm` deletes the item and its
        // `Reviews` edge in one operation, so it cannot construct this retained
        // case. The primitive projects the node-file delta alone — the branch DB
        // drops the node and cannot project the `Reviews` edge — while the
        // transient record set keeps both halves.
        let gone_path = apg::layers::node_file_path(
            &apg_root,
            layers::Layer::Requirements,
            "requirement",
            "gone",
        );
        // The removal is a requirements-layer write too, and the add above staled
        // the tier names the seed issued, so re-issue immediately before it.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &[], &[gone_path]).unwrap();

        // The retained record is still reported, with the exact marker cell for
        // its now-absent target.
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(
                |l| l == "foo/feedback-1,open,,requirements.requirement.gone (removed target)"
            ),
            "the orphaned item must be listed with its removed-target marker: {out}"
        );

        // It still closes through the same reject/resolve-by-FQN surfaces as
        // any other item: reject is non-terminal (`open`, disposition
        // `rejected`) and the removed-target marker persists.
        let rejected = spawn_apg(&["review", "reject", "foo/feedback-1"], &wt);
        assert!(
            rejected.status.success(),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(|l| l
                == "foo/feedback-1,open,rejected,requirements.requirement.gone (removed target)"),
            "rejecting by FQN must reach the orphaned item: {out}"
        );

        // Resolve turns it terminal (`resolved`), preserving the rejected
        // disposition, and the marker persists.
        let resolved = spawn_apg(&["review", "resolve", "foo/feedback-1"], &wt);
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines()
                .any(|l| l
                    == "foo/feedback-1,resolved,rejected,requirements.requirement.gone (removed target)"),
            "resolving by FQN must close the orphaned item: {out}"
        );

        // A Feedback record with no `Reviews` reference at all is still
        // reported, with an explicit `(no target)` marker in the target column,
        // never skipped.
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

        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(|l| l == "foo/feedback-2,open,,(no target)"),
            "a Feedback with no Reviews reference must be listed with a (no target) marker: {out}"
        );

        testutil::remove(&repo);
    }

    /// On the MAIN checkout (no project context) every
    /// review mutation refuses with the project-context refusal — the message
    /// begins `mutation refused —`, never target-not-found — even though the
    /// target is absent too: the guard runs before any target or feedback-store
    /// resolution. `review list` stays a legal read on main and succeeds.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_mutations_refuse_context_before_target_on_main() {
        let repo = Repo::new("review-main-context");
        // The read path opens the DB; an empty one with the full schema is
        // enough for `list` (no records on main's branch-local store).
        testutil::touch_db(&repo.apg_root());

        let assert_context_refusal = |out: &std::process::Output| {
            assert!(!out.status.success(), "the mutation must refuse");
            let msg = String::from_utf8_lossy(&out.stderr);
            assert!(
                msg.contains("mutation refused — "),
                "the refusal must be the project-context one, not target-not-found: {msg}"
            );
            assert!(msg.contains("branch `main`"), "{msg}");
            assert!(
                !msg.contains("does not exist in the graph"),
                "main's absent target must not be reported as an absent target: {msg}"
            );
            assert!(
                !msg.contains("not found in"),
                "main's absent feedback must not be reported as an absent item: {msg}"
            );
        };

        // `review add` with a plan-family target absent from main's graph: the
        // guard fires before the DB lookup.
        assert_context_refusal(&spawn_apg(
            &["review", "add", "ghost/plan.phase-01.task-1", "--body", "x"],
            &repo.root,
        ));

        // `action`/`resolve`/`reject` with an absent feedback fqn: the guard
        // fires before the transient-store search.
        for verb in ["action", "resolve", "reject"] {
            let mut args = vec!["review", verb, "ghost/feedback-1"];
            if verb == "action" {
                args.push("--fix");
            }
            assert_context_refusal(&spawn_apg(&args, &repo.root));
        }

        // `review list` is a legal read on main (a read is never a mutation
        // place) — the guard leaves it unguarded.
        let listed = spawn_apg(&["review", "list"], &repo.root);
        assert!(
            listed.status.success(),
            "review list must stay legal on main: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.starts_with("f.fqn,f.status,f.disposition,n.fqn"),
            "the list header must be printed: {out}"
        );

        testutil::remove(&repo);
    }

    /// On the MAIN checkout `apg review list` is a legal
    /// read of MAIN's own branch-local transient store — the content remainder
    /// beyond the bare exit-0 control. The Feedback record seeded in
    /// main's `.trans/plans/main.jsonl` (the branch name is the project key)
    /// is listed with its status, disposition and reviewed target, and no
    /// `mutation refused` text is printed.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_list_on_main_lists_main_branch_local_feedback() {
        let repo = Repo::new("review-main-list");
        let apg_root = repo.apg_root();
        // The read opens main's DB; seed it with the records so the reviewed
        // target resolves (an unprojected target would read `(removed target)`).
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
    }

    /// `apg review add <project>/plan` — the bare whole-plan target — attaches
    /// on a real plan store even though the plan is implicit and has no `Plan`
    /// node: existence is proved through the store's `PlanPhase`, the item lands
    /// in the plans-tier companion, and `apg review list` shows the target as
    /// itself rather than as a removed target.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_add_bare_plan_target_attaches_and_lists_as_itself() {
        use apg::plan_cmd::store::save_store;

        let (apg_root, repo, wt) = plan_fixture("bare-plan");
        save_store(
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

        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "review list must succeed in the project worktree: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines().any(|l| l == "foo/feedback-1,open,,foo/plan"),
            "the bare plan target must list as itself: {out}"
        );

        testutil::remove(&repo);
    }

    /// A ghost project's bare `<project>/plan` target refuses: the plan store
    /// resolves the named project and requires a `PlanPhase`, so the missing
    /// project reads as a genuinely absent target naming the target — never as
    /// a shape accepted without a live plan.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_add_ghost_bare_plan_target_refuses_naming_it() {
        let (_apg_root, repo, wt) = fixture("ghost-bare-plan");

        let out = spawn_apg(&["review", "add", "ghost/plan", "--body", "x"], &wt);
        assert!(
            !out.status.success(),
            "a ghost project's bare plan target must refuse"
        );
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(
            msg.contains("ghost/plan"),
            "the refusal must name the target: {msg}"
        );
        assert!(
            msg.contains("does not exist in the graph"),
            "the refusal must be the absent-target one: {msg}"
        );

        testutil::remove(&repo);
    }

    /// Inside a project worktree the guard admits the
    /// mutation, so a genuinely absent target reports its own absence naming
    /// the searched project root and branch — distinct from the context
    /// refusal — and `review add` plus `review list` still succeed there.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git); run via cargo test-e2e"]
    fn review_absent_target_names_searched_project_context() {
        let (_apg_root, repo, wt) = fixture("absent-context");
        let project_root = std::fs::canonicalize(&wt).unwrap();
        let searched_root = format!("project root {}", project_root.display());

        let assert_absent = |out: &std::process::Output, absent: &str| {
            assert!(!out.status.success(), "the absent {absent} must error");
            let msg = String::from_utf8_lossy(&out.stderr);
            assert!(msg.contains(absent), "the error must name it: {msg}");
            assert!(
                msg.contains(&searched_root),
                "the error must name the searched project root: {msg}"
            );
            assert!(
                msg.contains("on branch `foo`"),
                "the error must name the branch searched: {msg}"
            );
            assert!(
                !msg.contains("mutation refused"),
                "inside the project this is an absent-target error, not a context refusal: {msg}"
            );
        };

        // An absent plan-family target.
        assert_absent(
            &spawn_apg(
                &["review", "add", "ghost/plan.phase-01.task-1", "--body", "x"],
                &wt,
            ),
            "ghost/plan.phase-01.task-1",
        );

        // An absent feedback fqn for each status verb.
        for verb in ["action", "resolve", "reject"] {
            let mut args = vec!["review", verb, "foo/feedback-99"];
            if verb == "action" {
                args.push("--fix");
            }
            assert_absent(&spawn_apg(&args, &wt), "foo/feedback-99");
        }

        // The guard admits the worktree: a real review attaches and lists.
        let added = spawn_apg(
            &[
                "review",
                "add",
                "domain.entity.order",
                "--body",
                "in project",
                "--project",
                "foo",
            ],
            &wt,
        );
        assert!(
            added.status.success(),
            "review add must succeed in the project worktree: {}",
            String::from_utf8_lossy(&added.stderr)
        );
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "review list must succeed in the project worktree: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
        assert!(
            out.lines()
                .any(|l| l == "foo/feedback-1,open,,domain.entity.order"),
            "the attached review must list in the worktree: {out}"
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

    /// `apg review list` resolves a Feedback row's reviewed target over the
    /// worktree's **live session** — a read-only `query` request; the command
    /// opens no database handle of its own. With a Feedback row seeded so the
    /// list sends its session query: beside a held read-write handle the live
    /// session cannot start (lbug refuses its read-write open with `Could not
    /// set lock … Lock is held by PID …`), so the command fails instead of
    /// opening the database read-only itself; with the writer released the
    /// session opens read-write beside the held read-only reader and the list
    /// completes through it.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_list_runs_beside_a_held_read_only_database() {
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
        let listed = spawn_apg(&["review", "list"], &wt);
        assert!(
            listed.status.success(),
            "review list must complete beside a held read-only database: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let out = String::from_utf8(listed.stdout).unwrap();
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

    /// The narrowed review-filing surface keeps located code, durable layer
    /// nodes and plan-family nodes filable: each `apg review add` succeeds and
    /// records a `feedback-opened` event naming the target's computed filing sha.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_add_code_durable_plan_targets_remain_filable() {
        use apg::artifacts::stamp::event::StampEvent;
        use apg::artifacts::stamp::identity::WorktreeContent;
        use apg::artifacts::stamp::relevant_set::feedback_target_sha;
        use apg::artifacts::stamp::store::StampStore;
        use apg::git::{RepoStatusSource, StatusSource};

        let (apg_root, repo, wt) = fixture("filable-targets");
        seed_plan_store(
            &apg_root,
            &feedback_sha_plan_records("P1", "P2", "T1", "pending"),
        );

        let code_paths: std::collections::BTreeMap<String, Vec<String>> = [(
            "github.com/x/y.Store".to_string(),
            vec!["store.go".to_string()],
        )]
        .into_iter()
        .collect();
        let expected_sha = |target: &str| {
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
            let plan_store = if target.starts_with("foo/plan") {
                WorktreeContent::plan_store_bytes(&apg_root, "foo")
            } else {
                None
            };
            feedback_target_sha(
                target,
                &apg_root,
                "foo",
                &content,
                &code_paths,
                None,
                None,
                &plan_files,
                plan_store.as_deref(),
            )
            .unwrap_or_else(|e| panic!("{target} must resolve a filing sha: {e}"))
        };

        let targets = [
            "github.com/x/y.Store",
            "implementation.note.design",
            "foo/plan.phase-01.task-1",
        ];
        for (i, target) in targets.into_iter().enumerate() {
            let sha = expected_sha(target);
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
                "review add against {target} must remain filable: {}",
                String::from_utf8_lossy(&added.stderr)
            );

            let store = StampStore::open(&apg_root)
                .unwrap()
                .expect("review add must create the event log");
            let events: Vec<(u64, StampEvent)> = store.events().unwrap();
            assert_eq!(
                events.len(),
                i + 1,
                "review add appends exactly one event per add"
            );
            match &events[i].1 {
                StampEvent::FeedbackOpened {
                    sha: recorded,
                    feedback,
                } => {
                    assert_eq!(feedback, &format!("foo/feedback-{}", i + 1));
                    assert_eq!(
                        recorded, &sha,
                        "the feedback-opened event for {target} must name its computed filing sha"
                    );
                }
                other => panic!("expected a feedback-opened event, got {other:?}"),
            }
        }

        testutil::remove(&repo);
    }

    /// `apg review add` refuses the three unreviewable target classes — planned
    /// code, a `Feedback` node and an `UnresolvedTarget` — naming the target's
    /// class and the reason it has no reviewable file, and files nothing.
    #[test]
    #[ignore = "e2e tier: real I/O (transient mirrors/db.lbug/git/process); run via cargo test-e2e"]
    fn review_add_refuses_unreviewable_targets_naming_class_and_reason() {
        let (apg_root, repo, wt) = fixture("unreviewable-targets");

        // Seed the three unreviewable target classes in the branch graph: a
        // planned code placeholder (no source file yet), a Feedback node, and
        // an UnresolvedTarget (an unresolved symbol reference).
        {
            let db = artifacts::ArtifactDb::open(&apg_root).unwrap();
            let conn = db.conn().unwrap();
            for statement in [
                "CREATE (s:Struct {fqn: 'github.com/x/y.Planned', path: '', start: 0, `end`: 0, start_line: 0, end_line: 0, code_type: '', status: 'planned'})",
                "CREATE (f:Feedback {fqn: 'foo/feedback-seed', body: 'seed', status: 'open', disposition: ''})",
                "CREATE (u:UnresolvedTarget {fqn: 'fmt.Errorf', category: 'stdlib'})",
                "CREATE (u:UnresolvedTarget {fqn: 'domain.entity.Foo', category: 'unknown'})",
            ] {
                conn.query(statement)
                    .unwrap_or_else(|e| panic!("fixture statement failed: {e}\n{statement}"));
            }
        }

        let cases = [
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
            (
                "domain.entity.Foo",
                "an UnresolvedTarget",
                "an unresolved symbol reference has no source file",
            ),
        ];
        for (target, class, reason) in cases {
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
            assert!(
                stderr.contains("has no reviewable file"),
                "the refusal for {target} must say it has no reviewable file: {stderr}"
            );
            assert!(
                stderr.contains(class),
                "the refusal for {target} must name its class `{class}`: {stderr}"
            );
            assert!(
                stderr.contains(reason),
                "the refusal for {target} must name the reason `{reason}`: {stderr}"
            );
        }

        // No Feedback item was filed: no transient mirror and no event log.
        for layer in [
            layers::Layer::Implementation,
            layers::Layer::Global,
            layers::Layer::Requirements,
            layers::Layer::Domain,
            layers::Layer::Solution,
        ] {
            let mirror = specs::transient_feedback_path(&apg_root, "foo", layer);
            assert!(
                !mirror.exists(),
                "a refused review add must write no transient mirror: {}",
                mirror.display()
            );
        }
        let events = apg::artifacts::stamp::store::StampStore::open(&apg_root)
            .unwrap()
            .map(|store| {
                store
                    .events::<apg::artifacts::stamp::event::StampEvent>()
                    .unwrap()
                    .len()
            })
            .unwrap_or(0);
        assert_eq!(
            events, 0,
            "a refused review add must append no feedback-opened event"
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

/// The `Vec<String>` argv shape `cmd_review` takes (the slice the top-level
/// dispatch hands it).
fn av(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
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

/// The body of `fqn` in a transient mirror.
fn feedback_body(mirror: &Path, fqn: &str) -> String {
    specs::read_jsonl(mirror)
        .unwrap()
        .iter()
        .find_map(|r| match r {
            Record::Feedback { fqn: f, body, .. } if f == fqn => Some(body.clone()),
            _ => None,
        })
        .expect("feedback record present")
}
