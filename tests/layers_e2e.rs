//! E2E tests for the `layers` module. Real I/O only; every test is
//! `#[ignore]`d and runs through `cargo test-e2e`.

mod common;

use apg::artifacts;
use apg::layers::*;
use apg::schema::Record;
use apg::testutil::{self, Repo, in_edge, node, out_edge};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The module/fqn namespace the scan payloads use.
const SCAN_MOD: &str = "fixture.mod";
const SCAN_FILE: &str = "/abs/store.go";

/// A sample requirement node file mirroring the §4.1 example.
fn sample_node() -> NodeFile {
    NodeFile {
        layer: "requirements".to_string(),
        node_type: "requirement".to_string(),
        name: "place-order".to_string(),
        body: "A customer can place an order.".to_string(),
        properties: BTreeMap::new(),
        out: vec![OutEdge {
            kind: "driven-by".to_string(),
            target: "domain.service.checkout".to_string(),
            properties: BTreeMap::new(),
        }],
        in_edges: vec![InEdge {
            kind: "contains".to_string(),
            source: "requirements.user.customer".to_string(),
            properties: BTreeMap::new(),
        }],
    }
}

/// The small paired node set the rewrite regression authors: A --contains-->
/// B, with A's out and B's in matching (the SPEC §4.1 pairwise invariant).
fn authored_pair(a_name: &str, b_name: &str) -> (NodeFile, NodeFile) {
    let a_fqn = fqn(Layer::Requirements, "requirement", a_name);
    let b_fqn = fqn(Layer::Requirements, "requirement", b_name);
    let mut a = node("requirements", "requirement", a_name);
    a.out.push(out_edge("contains", &b_fqn));
    let mut b = node("requirements", "requirement", b_name);
    b.in_edges.push(in_edge("contains", &a_fqn));
    (a, b)
}

/// Read one node file back from its derived path (the file name IS the
/// identity) — the post-rewrite state the pairing check runs on.
fn read_node_file(root: &Path, layer: &str, node_type: &str, name: &str) -> NodeFile {
    let path = root
        .join("layers")
        .join(layer)
        .join(node_type)
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// Write a set of node files under `<root>/layers/…` at their derived
/// paths — the durable tree `ingest_tree` walks.
fn write_tree(root: &Path, nodes: &[NodeFile]) {
    for n in nodes {
        write_node(root, n).unwrap();
    }
}

/// A real project context for `write_project` tests: the scan fixture's
/// repo plus a worktree `foo` branched off it and a branch DB built by the
/// hermetic scan (mirrors node_cmd's mutation fixture). Returns
/// `(wt_apg_root, repo, wt_root)`.
fn mutation_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = scan_repo(tag);
    let wt = repo.start_project("foo");
    testutil::scan_checkout(&wt).unwrap();
    (wt.join(apg::specs::LAYOUT), repo, wt)
}

/// A fixture repo carrying a scanned-code payload, committed.
fn scan_repo(tag: &str) -> Repo {
    let repo = Repo::new(&format!("layers-scan-{tag}"));
    repo.write(
        "code/seed.scan.jsonl",
        &apg::testutil::code_payload(SCAN_MOD, SCAN_FILE, &["Store"]),
    );
    repo.commit_all("seed code");
    repo
}

/// A file-local `foo` project row — the entry `apg project start` writes, which
/// [`mutation_fixture`]'s raw git2 [`Repo::start_project`] never writes and
/// [`testutil::issue_plan_stamps`]'s `load_store` → `project_apg_root`
/// resolution reads.
fn register_fixture_project(repo: &Repo) {
    // Scoped so the handle releases the registry DB before the store read
    // reopens it.
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut entry = apg::registry::RegistryEntry::new("foo", repo.project_worktree_dir("foo"));
    entry.branch = Some("foo".to_string());
    registry.put(&entry).unwrap();
}

/// [`mutation_fixture`] plus the `foo` project row its raw git2 worktree skips,
/// so the fixture can issue its predecessor stamps.
fn gated_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let (wt_apg, repo, wt) = mutation_fixture(tag);
    register_fixture_project(&repo);
    (wt_apg, repo, wt)
}

/// The requirements content sha over the fixture checkout's live worktree —
/// the same `WorktreeContent` capture the stamp issuer and the verify gate
/// build, folded through the node-aware resolver.
fn requirements_stamp_sha(apg_root: &Path, project: &str) -> String {
    use apg::artifacts::stamp::identity::WorktreeContent;
    use apg::artifacts::stamp::relevant_set::{self, StampName};
    use apg::git::{RepoStatusSource, StatusSource};

    let git = git2::Repository::discover(apg_root).unwrap();
    let status = RepoStatusSource::scan(&git)
        .capture()
        .expect("the fixture checkout captures a worktree status");
    let content = WorktreeContent {
        repo: &git,
        status: &status,
    };
    relevant_set::stamp_sha(
        StampName::Requirements,
        apg_root,
        project,
        &content,
        &BTreeMap::new(),
    )
    .unwrap()
}

/// e2e tier -- real I/O: every test here writes node files / `apg/layers`
/// trees under the temp dir, reads them back, or opens `db.lbug` / runs
/// git. Each is `#[ignore]`d, so a plain `cargo test` never runs one; the
/// only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    // --- In/out edge pairing (phase-3 task-9) ---

    // --- Code-endpoint validation (phase-3 task-10) ---

    // --- write_project orchestration (phase-3 task-16) ---

    /// SPEC §4.1: the code-ref drift check runs BEFORE anything is written —
    /// `write_project` with `implemented-by` targeting a FQN gone from the
    /// scanned graph is refused with no file and no commit; the same edge to a
    /// `.trans` planned FQN is
    /// pending, not an error, and is accepted at write time.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn write_project_checks_code_ref_drift_before_writing_or_committing() {
        let (wt_apg, repo, wt) = gated_fixture("write-drift");

        // (a) implemented-by -> a FQN neither scanned nor planned: drift.
        let mut ghost = node("solution", "component", "ghost-sys");
        ghost
            .out
            .push(out_edge("implemented-by", "fixture.mod.Gone"));
        let head_before = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let err = write_project(&wt_apg, &[ghost], &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("spec drift"), "{msg}");
        assert!(msg.contains("fixture.mod.Gone"), "{msg}");
        let ghost_path = node_file_path(&wt_apg, Layer::Solution, "component", "ghost-sys");
        assert!(
            !ghost_path.exists(),
            "a refused drift write must not land a file"
        );
        let head_after = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();
        assert_eq!(
            head_after, head_before,
            "a refused drift write must not commit"
        );

        // (b) The same edge to a `.trans` planned FQN is pending, not an
        // error: declare the planned node, re-scan (the DB carries it), and
        // the write is accepted and re-merged.
        let plan_path = wt_apg
            .join(apg::specs::TRANS)
            .join("plans")
            .join("foo.jsonl");
        apg::specs::write_jsonl(
            &plan_path,
            &[Record::PlannedNode {
                fqn: "fixture.mod.Widget".to_string(),
                kind: "struct".to_string(),
                name: "Widget".to_string(),
                parent: SCAN_MOD.to_string(),
            }],
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();

        let mut pending = node("solution", "component", "pending-sys");
        pending
            .out
            .push(out_edge("implemented-by", "fixture.mod.Widget"));
        write_project(&wt_apg, &[pending], &[]).unwrap();
        let back = read_node_file(&wt_apg, "solution", "component", "pending-sys");
        assert!(
            back.out
                .iter()
                .any(|oe| oe.kind == "implemented-by" && oe.target == "fixture.mod.Widget")
        );
        testutil::remove(&repo);
    }

    /// The node-file write path keeps its guard (defence in depth) —
    /// `write_project` from the MAIN checkout refuses with the
    /// project-context wording naming branch `main`, and writes neither a node
    /// file nor a commit.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/git); run via cargo test-e2e"]
    fn write_project_refuses_outside_a_project_worktree() {
        let repo = Repo::new("layers-main-guard");
        let apg_root = repo.apg_root();
        let head_before = repo.head_sha();
        let commits_before = testutil::commit_count(&repo.root);

        let err = write_project(&apg_root, &[sample_node()], &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.starts_with("mutation refused — "), "{msg}");
        assert!(msg.contains("branch `main`"), "{msg}");
        assert!(
            msg.contains("default branch is never a mutation place"),
            "{msg}"
        );
        assert_eq!(msg.matches("Fix:").count(), 1, "one Fix line: {msg}");
        assert!(msg.contains("apg project start"), "{msg}");
        assert!(
            !apg_root.join("layers").exists(),
            "a refused write must not create apg/layers"
        );
        assert_eq!(
            repo.head_sha(),
            head_before,
            "a refused write must not move HEAD"
        );
        assert_eq!(
            testutil::commit_count(&repo.root),
            commits_before,
            "a refused write must not create a commit"
        );
        testutil::remove(&repo);
    }

    /// The delete write-through removes the node file AND rewrites the
    /// referencing file (incident edge dropped), leaving a pairing-consistent
    /// set — the §4.1 atomic delete, run as ONE per-invocation critical
    /// section: the node-file write, exactly one commit and the projection.
    /// Runs in a REAL git repo, because the commit path is the whole point: a
    /// removed path must be staged as a deletion (`index.remove_path`), not
    /// `add_path`-ed, which stats the gone file and fails with a libgit2
    /// NotFound (the latent bug the repo-less test could never see).
    ///
    /// The second arm pins the tolerant delete: a delete path that is ALREADY
    /// ABSENT on disk is success, not a rollback — the removal is idempotent
    /// (an earlier partial write, or a path removed between admission and the
    /// write set) — and the neighbour written in the same set is still
    /// rewritten and committed.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn write_through_with_deletes_removes_file_and_rewrites_referencing() {
        // A real project worktree carrying a scanned branch database: every
        // write below is one per-invocation `write_project` critical section.
        let (apg_root, repo, wt) = gated_fixture("delete-commit");
        let wt_sha = |wt: &Path| {
            git2::Repository::open(wt)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string()
        };

        // Author A --contains--> B (both halves) and commit both files once.
        let (a, b) = authored_pair("a", "b");
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        write_project(&apg_root, &[a.clone(), b.clone()], &[]).unwrap();
        let first = wt_sha(&wt);

        // The delete: A's out-edge is stripped and B's file is removed — one
        // mutation, committed once.
        let mut a2 = a.clone();
        a2.out.clear();
        let b_path = node_file_path(&apg_root, Layer::Requirements, "requirement", "b");
        write_project(&apg_root, &[a2], std::slice::from_ref(&b_path)).unwrap();

        assert!(!b_path.exists(), "the deleted node file must be gone");
        let a_read = read_node_file(&apg_root, "requirements", "requirement", "a");
        assert!(
            a_read.out.is_empty(),
            "the referencing file must drop the incident edge"
        );
        assert!(check_edge_pairing(&[a_read]).is_ok());

        // Exactly one commit landed, and its tree delta stages the deletion
        // (Deleted) plus the rewrite (Modified) — no NotFound rollback.
        let wt_repo = git2::Repository::open(&wt).unwrap();
        let head = wt_repo.head().unwrap().peel_to_commit().unwrap();
        let second = head.id().to_string();
        assert_ne!(second, first, "the delete must commit");
        assert_eq!(
            head.parent(0).unwrap().id().to_string(),
            first,
            "the delete must be exactly one commit ahead"
        );
        let parent_tree = head.parent(0).unwrap().tree().unwrap();
        let diff = wt_repo
            .diff_tree_to_tree(Some(&parent_tree), Some(&head.tree().unwrap()), None)
            .unwrap();
        let deleted: Vec<&str> = diff
            .deltas()
            .filter(|d| d.status() == git2::Delta::Deleted)
            .map(|d| d.old_file().path().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            deleted,
            vec!["apg/layers/requirements/requirement/b.json"],
            "the removed node file must be staged as a deletion"
        );

        // --- Tolerant delete: the delete path is ALREADY ABSENT ---
        // A fresh pair C --contains--> D, committed once, then D's file is
        // removed after admission validation but BEFORE the write set runs —
        // the per-invocation analogue of an earlier partial write leaving the
        // path gone. The set that deletes the absent path and rewrites C
        // (dropping the dangling out edge) must succeed — no NotFound, no
        // rollback — and must still land C's rewrite.
        let (c, d) = authored_pair("c", "d");
        write_project(&apg_root, &[c.clone(), d.clone()], &[]).unwrap();
        let d_path = node_file_path(&apg_root, Layer::Requirements, "requirement", "d");
        install_mutation_hook(MutationBoundary::BeforeCommit, {
            let d_path = d_path.clone();
            move || {
                std::fs::remove_file(&d_path)
                    .expect("the tolerant-delete path must exist before the write set runs");
                Ok(())
            }
        });

        let mut c2 = c.clone();
        c2.out.clear();
        let before_tolerant = wt_sha(&wt);
        write_project(&apg_root, &[c2], std::slice::from_ref(&d_path))
            .expect("an already-absent delete path is success, never a rollback");

        assert!(
            !d_path.exists(),
            "the already-absent path must stay absent — no rollback restores it"
        );
        let c_read = read_node_file(&apg_root, "requirements", "requirement", "c");
        assert!(
            c_read.out.is_empty(),
            "the neighbour in the same set must still be rewritten"
        );
        assert!(check_edge_pairing(&[c_read]).is_ok());

        // Exactly one commit ahead of the pre-write HEAD: the neighbour
        // rewrite (Modified) plus the recorded deletion of the path git still
        // tracked (Deleted) — the absent path never aborts the set.
        let head = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            head.parent(0).unwrap().id().to_string(),
            before_tolerant,
            "the tolerant delete must be exactly one commit ahead"
        );
        let diff = wt_repo
            .diff_tree_to_tree(
                Some(&head.parent(0).unwrap().tree().unwrap()),
                Some(&head.tree().unwrap()),
                None,
            )
            .unwrap();
        let path_with = |status: git2::Delta| -> Vec<String> {
            diff.deltas()
                .filter(|d| d.status() == status)
                .map(|d| d.old_file().path().unwrap().to_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            path_with(git2::Delta::Modified),
            vec!["apg/layers/requirements/requirement/c.json"],
            "the referencing neighbour must be rewritten"
        );
        assert_eq!(
            path_with(git2::Delta::Deleted),
            vec!["apg/layers/requirements/requirement/d.json"],
            "the tracked-but-absent path must be staged as a deletion"
        );
        testutil::remove(&repo);
    }

    // --- Scan wiring through the hermetic fixture (phase-3 task-14/17) ---
    // The full post-code scan leg — durable `apg/layers` tree + transient
    // `.trans/plans` mirror — exercised through `testutil::scan_checkout`
    // (a real git repo, a real payload scan, a real db.lbug), mirroring
    // `cmd_scan`'s assembly.

    /// R17 VI: the scan never opens `apg/specs/*.jsonl` or `apg/notes/` — a
    /// fixture whose committed legacy durable files are poisoned (malformed
    /// JSONL AND old-model sentinel records whose types the post-removal
    /// `Record` enum no longer knows) still scans green, ingests nothing from
    /// them, and leaves them byte-identical. Spec data comes from the
    /// `apg/layers` tree + the `.trans/plans` mirror only.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn scan_ignores_poisoned_legacy_spec_and_note_files() {
        let repo = scan_repo("vi-unread");
        repo.write("apg/specs/foo.jsonl", "this is not json\n");
        repo.write(
            "apg/specs/_invariants.jsonl",
            "{\"type\":\"invariant\",\"fqn\":\"ghost/invariant\",\"title\":\"x\",\"body\":\"x\",\"category\":\"product\",\"scope\":\"global\",\"status\":\"active\"}\n",
        );
        repo.write(
            "apg/notes/fixture.mod.jsonl",
            "{\"type\":\"note\",\"fqn\":\"ghost/note-1\",\"body\":\"legacy\",\"kind\":\"background\"}\n",
        );
        repo.write("apg/notes/_root.jsonl", "broken {\n");
        repo.commit_all("poison the legacy durable files");
        // The positive control: a durable layers node the scan DOES ingest.
        write_tree(
            &repo.apg_root(),
            &[node("requirements", "requirement", "timer")],
        );

        testutil::scan_checkout(&repo.root).unwrap();

        let rows = |cypher: &str| -> Vec<serde_json::Value> {
            let request = apg::session::protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({ "cypher": cypher }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            let responses = apg::session::request(&repo.apg_root(), &request).unwrap();
            assert!(
                responses.iter().all(|r| r.status != "error"),
                "session query `{cypher}` must succeed: {responses:?}"
            );
            responses
                .iter()
                .flat_map(|r| r.rows.iter().cloned())
                .collect()
        };
        let has_node = |fqn: &str| {
            let cypher = format!("MATCH (n {{fqn: '{fqn}'}}) RETURN count(*) AS n");
            rows(&cypher)
                .first()
                .and_then(|row| row.get("n"))
                .and_then(|v| v.as_str())
                .is_some_and(|n| n != "0")
        };

        // Scanned code + the layers tree landed...
        assert!(
            // PHASE_09: the scan roots the module identity under its
            // lang_switch id (`go` — testutil::scan_checkout).
            has_node("go.fixture.mod.Store"),
            "scanned code must be in the DB"
        );
        assert!(
            has_node("requirements.requirement.timer"),
            "spec data must come from the apg/layers tree"
        );
        // ...and nothing from the poisoned legacy files (never read, never
        // ingested — any read would have failed on the malformed lines or the
        // unknown old-model types).
        assert!(!has_node("ghost/invariant"));
        assert!(!has_node("ghost/note-1"));
        // Unwritten too: the poisoned files are byte-identical after the scan.
        assert_eq!(
            std::fs::read_to_string(repo.root.join("apg/specs/foo.jsonl")).unwrap(),
            "this is not json\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("apg/notes/_root.jsonl")).unwrap(),
            "broken {\n"
        );
        testutil::remove(&repo);
    }

    /// `implemented-by` code refs vs the scanned graph (R16 code exemption):
    /// a FQN gone from the scanned graph (and not a `.trans` planned node) is
    /// tolerated — the scan completes and the finalizer drops the claim with a
    /// diagnostic naming the source node, edge kind and missing target; a
    /// `.trans` planned FQN ingests as pending, not an error.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn scan_completes_over_implemented_by_drift_and_ingests_transient_planned_pending() {
        let repo = scan_repo("scan-drift");
        let mut comp = node("solution", "component", "payments");
        comp.out
            .push(out_edge("implemented-by", "fixture.mod.Gone"));
        write_tree(&repo.apg_root(), &[comp]);

        // Gone from both the scanned graph and .trans -> the scan still
        // completes; the finalizer drops the claim and reports the drop.
        testutil::scan_checkout(&repo.root).unwrap();
        let log = std::fs::read_to_string(
            repo.apg_root()
                .join(apg::specs::TRANS)
                .join("apg-frontend.log"),
        )
        .expect("the scan writes apg-frontend.log");
        let diag = "dropped authored implemented-by edge from solution.component.payments to missing code target fixture.mod.Gone";
        assert!(log.contains(diag), "{log}");

        let rows = |cypher: &str| -> Vec<serde_json::Value> {
            let request = apg::session::protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({ "cypher": cypher }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            let responses = apg::session::request(&repo.apg_root(), &request).unwrap();
            assert!(
                responses.iter().all(|r| r.status != "error"),
                "session query `{cypher}` must succeed: {responses:?}"
            );
            responses
                .iter()
                .flat_map(|r| r.rows.iter().cloned())
                .collect()
        };
        let has_node = |fqn: &str| {
            let cypher = format!("MATCH (n {{fqn: '{fqn}'}}) RETURN count(*) AS n");
            rows(&cypher)
                .first()
                .and_then(|row| row.get("n"))
                .and_then(|v| v.as_str())
                .is_some_and(|n| n != "0")
        };
        let is_planned = |fqn: &str| {
            let cypher = format!(
                "MATCH (n {{fqn: '{fqn}'}}) WHERE n.status = 'planned' RETURN count(*) AS n"
            );
            rows(&cypher)
                .first()
                .and_then(|row| row.get("n"))
                .and_then(|v| v.as_str())
                .is_some_and(|n| n != "0")
        };
        assert!(has_node("solution.component.payments"));
        assert!(
            rows(
                "MATCH (:Component {fqn: 'solution.component.payments'})-[:SpecImplementedBy]->(x) RETURN x.fqn"
            )
            .is_empty(),
            "the gone implemented-by claim must be dropped from the graph"
        );

        // Declared as a planned node in .trans -> pending, not an error: the
        // scan succeeds and the planned node ingests with status planned.
        let plan_path = repo
            .apg_root()
            .join(apg::specs::TRANS)
            .join("plans")
            .join("foo.jsonl");
        apg::specs::write_jsonl(
            &plan_path,
            &[Record::PlannedNode {
                fqn: "fixture.mod.Gone".to_string(),
                kind: "struct".to_string(),
                name: "Gone".to_string(),
                parent: SCAN_MOD.to_string(),
            }],
        )
        .unwrap();
        testutil::scan_checkout(&repo.root).unwrap();
        assert!(
            is_planned("fixture.mod.Gone"),
            "a .trans planned FQN must ingest as pending"
        );
        assert!(has_node("solution.component.payments"));
        testutil::remove(&repo);
    }

    /// Prose satisfaction is never executed, and the scan does not evaluate a
    /// constraint's body: `eval_constraint` is structure-only (name allowlist,
    /// type-in-layer, uniqueness), so a constraint whose body LOOKS like an
    /// expression (and is contradictory) still ingests. Satisfaction is
    /// assessed by review only (R14).
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn scan_never_evaluates_constraint_prose() {
        let repo = scan_repo("scan-constraint-prose");
        let mut ent = node("domain", "entity", "customer");
        ent.properties
            .insert("kind".to_string(), "entity".to_string());
        let mut c = node("requirements", "constraint", "law");
        c.body = "count(entities) == 0 AND count(entities) > 0".to_string();
        write_tree(&repo.apg_root(), &[ent, c]);

        testutil::scan_checkout(&repo.root).unwrap();
        let has_node = |fqn: &str| {
            let request = apg::session::protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({
                    "cypher": format!("MATCH (n {{fqn: '{fqn}'}}) RETURN count(*) AS n")
                }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            let responses = apg::session::request(&repo.apg_root(), &request).unwrap();
            assert!(
                responses.iter().all(|r| r.status != "error"),
                "session query must succeed: {responses:?}"
            );
            responses
                .iter()
                .flat_map(|r| r.rows.iter())
                .filter_map(|row| row.get("n"))
                .filter_map(|v| v.as_str())
                .any(|n| n != "0")
        };
        assert!(has_node("requirements.constraint.law"));
        assert!(has_node("domain.entity.customer"));
        testutil::remove(&repo);
    }

    /// R18/§5: `.trans` plans (PlanPhase/Task/PlannedNode) and feedback
    /// still ingest through the scan and pair against durable node-file nodes.
    /// The task is a title+status record alone, with its assignment and
    /// operation edge records written beside it (SCHEMA.md's task edges).
    /// The feedback sits in the tier dir of its attached node (SPEC §5) — the
    /// requirements tier mirror, `.trans/requirements/foo.jsonl` — and its
    /// Reviews edge points at the durable requirement and lands in the DB.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn scan_ingests_transient_plans_and_feedback_paired_to_durable_nodes() {
        let repo = scan_repo("scan-plans-feedback");
        // The durable side: one requirement node file.
        write_tree(
            &repo.apg_root(),
            &[node("requirements", "requirement", "timer")],
        );
        // The transient side: the plan store (phase/task/planned-node)
        // plus the feedback mirror — a review of the durable requirement
        // lives in `.trans/requirements/foo.jsonl` with both halves (the
        // Feedback record AND its Reviews edge) in `.trans`.
        let plan_path = repo
            .apg_root()
            .join(apg::specs::TRANS)
            .join("plans")
            .join("foo.jsonl");
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            // The task's own record is title+status alone; its assignment and
            // its `creates` operation edge are the SCHEMA.md task edges
            // written beside it, the operation targeting the planned `Widget`.
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::StructCreate {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "fixture.mod.Widget".to_string(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".to_string(),
                to: "foo/plan.phase-01.task-1".to_string(),
                properties: NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "fixture.mod.Widget".to_string(),
                kind: "struct".to_string(),
                name: "Widget".to_string(),
                parent: SCAN_MOD.to_string(),
            },
        ];
        apg::specs::write_jsonl(&plan_path, &records).unwrap();
        let req_mirror = repo
            .apg_root()
            .join(apg::specs::TRANS)
            .join("requirements")
            .join("foo.jsonl");
        apg::specs::write_jsonl(
            &req_mirror,
            &[
                Record::Feedback {
                    fqn: "foo/feedback-1".to_string(),
                    body: "review".to_string(),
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

        testutil::scan_checkout(&repo.root).unwrap();

        let rows = |cypher: &str| -> Vec<serde_json::Value> {
            let request = apg::session::protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({ "cypher": cypher }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            let responses = apg::session::request(&repo.apg_root(), &request).unwrap();
            assert!(
                responses.iter().all(|r| r.status != "error"),
                "session query `{cypher}` must succeed: {responses:?}"
            );
            responses
                .iter()
                .flat_map(|r| r.rows.iter().cloned())
                .collect()
        };
        let has_node = |fqn: &str| {
            let cypher = format!("MATCH (n {{fqn: '{fqn}'}}) RETURN count(*) AS n");
            rows(&cypher)
                .first()
                .and_then(|row| row.get("n"))
                .and_then(|v| v.as_str())
                .is_some_and(|n| n != "0")
        };
        for f in [
            "foo/plan.phase-01",
            "foo/plan.phase-01.task-1",
            "foo/feedback-1",
            "requirements.requirement.timer",
        ] {
            assert!(has_node(f), "{f} must be in the DB");
        }
        let planned = rows(
            "MATCH (n {fqn: 'fixture.mod.Widget'}) WHERE n.status = 'planned' RETURN count(*) AS n",
        );
        assert!(
            planned
                .first()
                .and_then(|row| row.get("n"))
                .and_then(|v| v.as_str())
                .is_some_and(|n| n != "0"),
            "a .trans planned FQN must ingest as pending: {planned:?}"
        );
        let paired = rows(
            "MATCH (:Feedback {fqn: 'foo/feedback-1'})-[:Reviews]->(r:Requirement {fqn: 'requirements.requirement.timer'}) RETURN count(*) AS n",
        );
        assert_eq!(
            paired
                .first()
                .and_then(|row| row.get("n"))
                .and_then(|v| v.as_str()),
            Some("1"),
            "the Reviews edge must pair feedback to the durable node: {paired:?}"
        );
        testutil::remove(&repo);
    }

    /// Decoupled validation at the MUTATION level — the worktree database is
    /// the ONE code-identity source.
    ///
    /// - With no `db.lbug`, a mutation is refused with its own scan-first error
    ///   and nothing is written: there is no unvalidated-record path.
    /// - With the fixture database present, an `implemented-by` FQN absent from
    ///   both universes is drift (`spec drift`), refused before anything is
    ///   written or committed.
    /// - A planned FQN declared in the plan store — projected as a
    ///   `status: planned` row, the Pending universe — is accepted and recorded
    ///   durably, never called drift.
    /// - A scanned code FQN is accepted, and its projection delta is applied
    ///   write-through to the live database.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn write_project_decoupled_from_db_records_an_unscanned_code_ref_unvalidated() {
        // (a) No db.lbug: the write path refuses with its scan-first error
        // rather than recording the code refs unvalidated. A fresh fixture's
        // db.lbug is removed before the mutation.
        let (wt_apg, repo, wt) = gated_fixture("decoupled-no-db");
        std::fs::remove_file(wt_apg.join(apg::specs::TRANS).join("db.lbug")).unwrap();
        let head_before = testutil::commit_count(&wt);

        let mut no_db = node("solution", "component", "no-db-sys");
        no_db
            .out
            .push(out_edge("implemented-by", "go.fixture.mod.Store"));
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let err = write_project(&wt_apg, &[no_db], &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("db.lbug"),
            "the refusal must name the missing database: {msg}"
        );
        assert!(
            msg.contains("run `apg scan` first"),
            "the refusal must name the remedy: {msg}"
        );
        let no_db_path = node_file_path(&wt_apg, Layer::Solution, "component", "no-db-sys");
        assert!(
            !no_db_path.exists(),
            "a refused no-database write must not land a file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            head_before,
            "a refused no-database write must not commit"
        );
        testutil::remove(&repo);

        // (b)/(c)/(d) The fixture database present: the drift check resolves
        // against its scanned/planned universes.
        let (wt_apg, repo, wt) = gated_fixture("decoupled-db");

        // (b) implemented-by -> a FQN neither scanned nor planned: drift.
        let head_before = testutil::commit_count(&wt);
        let mut drift = node("solution", "component", "drift-sys");
        drift
            .out
            .push(out_edge("implemented-by", "fixture.mod.Gone"));
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let err = write_project(&wt_apg, &[drift], &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("spec drift"), "expected drift refusal: {msg}");
        assert!(msg.contains("fixture.mod.Gone"), "{msg}");
        let drift_path = node_file_path(&wt_apg, Layer::Solution, "component", "drift-sys");
        assert!(!drift_path.exists(), "a refused drift write lands nothing");
        assert_eq!(
            testutil::commit_count(&wt),
            head_before,
            "a refused drift write must not commit"
        );

        // (c) A planned FQN is Pending, not drift: declare it in the plan
        // store and project the `status: planned` row, then the same edge is
        // accepted and recorded durably.
        let plan_path = apg::specs::plan_jsonl_path(&wt_apg, "foo");
        artifacts::write_jsonl_and_reingest(
            &wt_apg,
            &plan_path,
            "foo",
            &[Record::PlannedNode {
                fqn: "fixture.mod.Widget".to_string(),
                kind: "struct".to_string(),
                name: "Widget".to_string(),
                parent: SCAN_MOD.to_string(),
            }],
        )
        .unwrap();
        {
            let request = apg::session::protocol::Request {
                operation: "query".to_string(),
                args: serde_json::json!({
                    "cypher": "MATCH (s:Struct) WHERE s.fqn = 'fixture.mod.Widget' RETURN s.status"
                }),
                caller: serde_json::Value::Null,
                durable: false,
            };
            let responses = apg::session::request(&wt_apg, &request).unwrap();
            assert!(
                responses.iter().all(|r| r.status != "error"),
                "the planned-row read must succeed: {responses:?}"
            );
            let statuses: Vec<&str> = responses
                .iter()
                .flat_map(|r| r.rows.iter())
                .filter_map(|row| row.get("s.status").and_then(|v| v.as_str()))
                .collect();
            assert_eq!(
                statuses,
                vec!["planned"],
                "the plan-store declaration must be projected as a planned row"
            );
        }
        let mut pending = node("solution", "component", "pending-sys");
        pending
            .out
            .push(out_edge("implemented-by", "fixture.mod.Widget"));
        write_project(&wt_apg, &[pending], &[]).unwrap();
        let back = read_node_file(&wt_apg, "solution", "component", "pending-sys");
        assert!(
            back.out
                .iter()
                .any(|oe| oe.kind == "implemented-by" && oe.target == "fixture.mod.Widget"),
            "the pending code ref must be recorded durably"
        );

        // (d) A valid implemented-by to scanned code is accepted, and the
        // projection delta is applied write-through to the live DB.
        let mut known = node("solution", "component", "known-sys");
        known
            .out
            .push(out_edge("implemented-by", "go.fixture.mod.Store"));
        write_project(&wt_apg, &[known], &[]).unwrap();
        let request = apg::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({
                "cypher": "MATCH (c:Component) WHERE c.fqn = 'solution.component.known-sys' RETURN c.fqn"
            }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        let responses = apg::session::request(&wt_apg, &request).unwrap();
        assert!(
            responses.iter().all(|r| r.status != "error")
                && responses
                    .iter()
                    .flat_map(|r| r.rows.iter())
                    .any(|row| row.get("c.fqn").and_then(|v| v.as_str())
                        == Some("solution.component.known-sys")),
            "the projection delta must be applied write-through: {responses:?}"
        );

        testutil::remove(&repo);
    }

    /// The dedicated MULTI-file home of the scan-first refusal. A freshly
    /// started project worktree has no `db.lbug`; a
    /// two-node-file validated model (a component `implemented-by` scanned code
    /// plus the service it `realises`) must refuse through `write_project`'s
    /// `validate_change` → `artifacts::code_universes` read, naming the missing
    /// database and the remedy, and leave neither node file nor commit behind.
    /// This is the explicit deleted-`db.lbug` probe, distinct from the
    /// fresh-worktree warm/cold ordering regression.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git); run via cargo test-e2e"]
    fn validated_multi_file_write_without_a_database_refuses_scan_first() {
        let (wt_apg, repo, wt) = gated_fixture("multi-file-no-db");
        std::fs::remove_file(wt_apg.join(apg::specs::TRANS).join("db.lbug")).unwrap();
        let head_before = testutil::commit_count(&wt);

        let mut sys = node("solution", "component", "no-db-multi-sys");
        sys.out
            .push(out_edge("implemented-by", "go.fixture.mod.Store"));
        sys.out
            .push(out_edge("realises", "domain.service.no-db-multi-svc"));
        let mut svc = node("domain", "service", "no-db-multi-svc");
        svc.in_edges
            .push(in_edge("realises", "solution.component.no-db-multi-sys"));

        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        let err = write_project(&wt_apg, &[sys, svc], &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("db.lbug"),
            "the refusal must name the missing database: {msg}"
        );
        assert!(
            msg.contains("run `apg scan` first"),
            "the refusal must name the remedy: {msg}"
        );
        for path in [
            node_file_path(&wt_apg, Layer::Solution, "component", "no-db-multi-sys"),
            node_file_path(&wt_apg, Layer::Domain, "service", "no-db-multi-svc"),
        ] {
            assert!(
                !path.exists(),
                "a refused no-database write must not land {}",
                path.display()
            );
        }
        assert_eq!(
            testutil::commit_count(&wt),
            head_before,
            "a refused no-database write must not commit"
        );
        testutil::remove(&repo);
    }

    // --- Cross-tier edge acceptance (phase-02 task-3) ---

    /// The cross-tier edge acceptance: over the seeded reviewed model, a fresh
    /// domain writer adds a service node with no `driven-by` out-edge and then
    /// two `driven-by` edges into the reviewed requirements — with no re-stamp
    /// between them. Both land (the requirements node files change only in
    /// their in-edge lists), the requirements content sha does not move, the
    /// verify gate reports neither `review:requirements` nor
    /// `lint:requirements` missing or stale, and `apg spec lint --tier
    /// requirements` exits 0.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/db.lbug/git/process); run via cargo test-e2e"]
    fn cross_tier_edge_write_leaves_predecessor_tier_stamps_current() {
        use apg::artifacts::stamp::gate;

        let (wt_apg, repo, wt) = gated_fixture("cross-tier-edge-stamps");
        // Seed the reviewed model, then stamp its seeded content so
        // `review:requirements` and `lint:requirements` are current over it.
        testutil::seed_valid_model(&wt_apg, "foo");
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        let requirements_sha = || requirements_stamp_sha(&wt_apg, "foo");

        // A fresh domain service with no `driven-by` out-edge.
        let before = requirements_sha();
        write_project(&wt_apg, &[node("domain", "service", "shipping")], &[]).unwrap();
        assert_eq!(
            requirements_sha(),
            before,
            "adding a domain service must not move the requirements content sha"
        );

        // Two driven-by edges into the reviewed requirements, no re-stamp
        // between them. Each edge pairs the service's out half with the
        // requirement's in half in one write.
        let add_driven_by = |requirement: &str| {
            let target = format!("requirements.requirement.{requirement}");
            let mut svc = read_node_file(&wt_apg, "domain", "service", "shipping");
            svc.out.push(out_edge("driven-by", &target));
            let mut req = read_node_file(&wt_apg, "requirements", "requirement", requirement);
            req.in_edges
                .push(in_edge("driven-by", "domain.service.shipping"));
            write_project(&wt_apg, &[svc, req], &[]).unwrap();
        };
        for requirement in ["place-order", "refund"] {
            add_driven_by(requirement);
            assert_eq!(
                requirements_sha(),
                before,
                "a driven-by edge into `{requirement}` must not move the requirements content sha"
            );
        }

        // Both edges landed: the service's out halves and both requirements'
        // in halves.
        let svc = read_node_file(&wt_apg, "domain", "service", "shipping");
        for requirement in ["place-order", "refund"] {
            let target = format!("requirements.requirement.{requirement}");
            assert!(
                svc.out
                    .iter()
                    .any(|e| e.kind == "driven-by" && e.target == target),
                "the service must carry its driven-by out half to `{requirement}`"
            );
            let req = read_node_file(&wt_apg, "requirements", "requirement", requirement);
            assert!(
                req.in_edges
                    .iter()
                    .any(|e| e.kind == "driven-by" && e.source == "domain.service.shipping"),
                "the requirement `{requirement}` must carry the driven-by in half"
            );
        }

        // The gate reads both requirement stamps as current: neither missing
        // nor stale.
        let records = apg::plan_cmd::store::load_store(&wt_apg, "foo").unwrap();
        let refusal = gate::gate_refusal_at(&wt_apg, "foo", &records).unwrap();
        for name in ["review:requirements", "lint:requirements"] {
            assert!(
                !refusal.missing.iter().any(|n| n == name),
                "`{name}` must not be missing after the edge writes: {refusal:?}"
            );
            assert!(
                !refusal.stale.iter().any(|n| n == name),
                "`{name}` must not be stale after the edge writes: {refusal:?}"
            );
        }

        let out = testutil::spawn_apg(&["spec", "lint", "--tier", "requirements"], &wt);
        assert!(
            out.status.success(),
            "`apg spec lint --tier requirements` must exit 0: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        testutil::remove(&repo);
    }
}
