//! Relocated e2e tests for the `spec_merge` module: git's custom merge driver
//! `apg spec merge-driver %O %A %B` for the durable `apg/layers/**` node files
//! (SPEC §4.1).
//!
//! Real I/O only — every scenario builds a scratch `/tmp` git repository,
//! writes the three node-file inputs git would hand the driver, and runs the
//! built `apg` binary as a separate process: a disjoint union lands through the
//! canonical node-file writer, a same-field conflict and a validator-rejected
//! result both leave the path untouched (the non-zero exit git turns into a
//! conflicted path), and an add/add merge handles git's empty `%O`. The last two
//! scenarios start from a real conflicted merge: `apg spec conflicts` reports
//! each unmerged `apg/layers/**` path's base/ours/theirs stages, and `apg query`
//! refuses with that same report while the tree is unmerged. Every test
//! is `#[ignore]`d and runs through `cargo test-e2e`.

mod common;

use std::path::Path;
use std::process::Output;

use apg::layers::{NodeFile, write_node};
use apg::testutil::{ApgCommand, Repo, git2_repo, in_edge, node, out_edge};

/// Writes `node` as JSON to `path`. The driver parses all three inputs; only
/// `%A` has to sit at its real `apg/layers` path.
fn write_json(path: &Path, node: &NodeFile) {
    std::fs::write(path, serde_json::to_string(node).unwrap()).unwrap();
}

/// Runs `apg spec merge-driver <base> <ours> <theirs>` from the scratch repo.
fn run_driver(repo: &Repo, base: &Path, ours: &Path, theirs: &Path) -> Output {
    let base = base.to_str().expect("utf-8 base path");
    let ours = ours.to_str().expect("utf-8 ours path");
    let theirs = theirs.to_str().expect("utf-8 theirs path");
    let argv = ["spec", "merge-driver", base, ours, theirs];
    ApgCommand::new(&argv).cwd(&repo.root).output()
}

/// The child's stderr as a string, for message assertions.
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The child's stdout as a string, for report assertions.
fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A scratch repo left in a genuine unmerged state over one `apg/layers/**`
/// node file: `main` and a `theirs` branch each edit the same node file's body,
/// and a real `Repository::merge` leaves the base/ours/theirs stage entries in
/// the index and git's conflict markers in the working file. Returns the repo
/// and the repo-relative conflicted path.
fn conflicted_layer_repo(tag: &str) -> (Repo, String) {
    let repo = Repo::new(tag);
    let path = "apg/layers/requirements/requirement/demo.json";
    let write = |body: &str| {
        let mut n = node("requirements", "requirement", "demo");
        n.body = body.to_string();
        write_node(&repo.apg_root(), &n).unwrap();
    };
    write("base prose");
    repo.commit_all("base");

    let git = git2_repo(&repo);
    let base = git.head().unwrap().peel_to_commit().unwrap();
    git.branch("theirs", &base, false).unwrap();

    write("ours prose");
    repo.commit_all("ours");

    git.set_head("refs/heads/theirs").unwrap();
    git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .unwrap();
    write("theirs prose");
    repo.commit_all("theirs");

    git.set_head("refs/heads/main").unwrap();
    git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .unwrap();
    let theirs = git.find_reference("refs/heads/theirs").unwrap();
    let theirs = git.reference_to_annotated_commit(&theirs).unwrap();
    git.merge(&[&theirs], None, None).unwrap();

    assert!(
        git.index().unwrap().has_conflicts(),
        "the fixture must leave an unmerged index"
    );
    let worktree = std::fs::read_to_string(repo.root.join(path)).unwrap();
    assert!(
        worktree.contains("<<<<<<<"),
        "the fixture must leave git's conflict markers in the working file: {worktree}"
    );
    (repo, path.to_string())
}

/// e2e tier -- real I/O: every test here writes node files under a scratch
/// `/tmp` git repo and spawns the built `apg` binary. Each is `#[ignore]`d, so
/// a plain `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e`.
mod e2e {
    use super::*;

    /// Two-sided disjoint body/property/edge additions union into one node,
    /// and the driver writes `%A` back through the canonical node-file writer
    /// (pretty JSON, `BTreeMap`-ordered properties, sorted edges). The scratch
    /// repo carries no `db.lbug` and no project context: the driver merges from
    /// the three paths alone, outside the session lock.
    #[test]
    #[ignore = "e2e tier: real I/O (node files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn disjoint_additions_union_and_write_canonically() {
        let repo = Repo::new("merge-union");
        let apg_root = repo.apg_root();
        assert!(
            !apg_root.join(".trans").join("db.lbug").exists(),
            "the merge driver must run outside the session lock, with no graph to open"
        );

        let mut base = node("domain", "service", "order-handler");
        base.body = "base prose".to_string();
        base.out
            .push(out_edge("driven-by", "requirements.requirement.base"));

        let mut ours = base.clone();
        ours.body = "ours prose".to_string();
        ours.properties.insert("ours".to_string(), "1".to_string());
        ours.out
            .push(out_edge("driven-by", "requirements.requirement.ours"));

        let mut theirs = base.clone();
        theirs
            .properties
            .insert("theirs".to_string(), "2".to_string());
        theirs
            .out
            .push(out_edge("driven-by", "requirements.requirement.theirs"));
        theirs
            .in_edges
            .push(in_edge("is-role", "solution.role.base"));

        let ours_path = write_node(&apg_root, &ours).unwrap();
        let base_path = repo.root.join("base.json");
        let theirs_path = repo.root.join("theirs.json");
        write_json(&base_path, &base);
        write_json(&theirs_path, &theirs);

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "disjoint changes must merge: {}",
            stderr(&out)
        );

        // The union, independent of the driver: the one-sided body change, both
        // property additions, both edge additions (base kept).
        let mut expected = ours.clone();
        expected
            .properties
            .insert("theirs".to_string(), "2".to_string());
        expected
            .out
            .push(out_edge("driven-by", "requirements.requirement.theirs"));
        expected
            .in_edges
            .push(in_edge("is-role", "solution.role.base"));

        let text = std::fs::read_to_string(&ours_path).unwrap();
        let written: NodeFile = serde_json::from_str(&text).unwrap();
        assert_eq!(written, expected);
        assert_eq!(
            text,
            serde_json::to_string_pretty(&expected).unwrap(),
            "the driver must write through the canonical node-file serializer"
        );
    }

    /// A body changed on both sides to different values is refused with a
    /// non-zero exit (what makes git leave the path conflicted), and `%A` is
    /// left byte-identical — no side is silently chosen.
    #[test]
    #[ignore = "e2e tier: real I/O (node files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn a_same_field_body_conflict_fails_and_leaves_the_path_untouched() {
        let repo = Repo::new("merge-conflict");
        let apg_root = repo.apg_root();

        let mut base = node("requirements", "requirement", "place-order");
        base.body = "base prose".to_string();
        let mut ours = base.clone();
        ours.body = "ours prose".to_string();
        let mut theirs = base.clone();
        theirs.body = "theirs prose".to_string();

        let ours_path = write_node(&apg_root, &ours).unwrap();
        let base_path = repo.root.join("base.json");
        let theirs_path = repo.root.join("theirs.json");
        write_json(&base_path, &base);
        write_json(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "a same-field body conflict must exit non-zero"
        );
        let err = stderr(&out);
        assert!(
            err.contains("body") && err.contains("conflict"),
            "the refusal must name the conflicting field and the conflict: {err}"
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land a chosen side into %A"
        );
    }

    /// A merged result the shared durable-spec validators reject (an edge shape
    /// the §4 matrix does not allow) exits non-zero and lands nothing: no
    /// invalid node file is written over `%A`.
    #[test]
    #[ignore = "e2e tier: real I/O (node files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn a_validator_rejected_merge_fails_and_lands_nothing() {
        let repo = Repo::new("merge-invalid");
        let apg_root = repo.apg_root();

        let mut base = node("domain", "service", "svc");
        base.body = "base prose".to_string();
        let mut ours = base.clone();
        // `driven-by` runs Service -> Requirement; a Service target is invalid.
        ours.out.push(out_edge("driven-by", "domain.service.other"));
        let mut theirs = base.clone();
        theirs.body = "theirs prose".to_string();
        theirs
            .properties
            .insert("theirs".to_string(), "2".to_string());

        let ours_path = write_node(&apg_root, &ours).unwrap();
        let base_path = repo.root.join("base.json");
        let theirs_path = repo.root.join("theirs.json");
        write_json(&base_path, &base);
        write_json(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "a validator-rejected merged result must exit non-zero"
        );
        assert!(
            stderr(&out).contains("invalid `driven-by` edge"),
            "the refusal must name the rejected edge: {}",
            stderr(&out)
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land the invalid merged node file"
        );
    }

    /// Git hands an add/add merge an empty `%O`; the driver synthesizes the
    /// same-identity empty base and unions each side's additions.
    #[test]
    #[ignore = "e2e tier: real I/O (node files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn an_empty_add_add_base_still_merges_both_sides() {
        let repo = Repo::new("merge-add-add");
        let apg_root = repo.apg_root();

        let mut ours = node("domain", "service", "svc");
        ours.body = "ours prose".to_string();
        ours.properties.insert("ours".to_string(), "1".to_string());

        let mut theirs = node("domain", "service", "svc");
        theirs
            .properties
            .insert("theirs".to_string(), "2".to_string());
        theirs
            .out
            .push(out_edge("driven-by", "requirements.requirement.other"));

        let ours_path = write_node(&apg_root, &ours).unwrap();
        // Git's empty `%O` for an add/add merge.
        let base_path = repo.root.join("empty-base.json");
        std::fs::write(&base_path, "").unwrap();
        let theirs_path = repo.root.join("theirs.json");
        write_json(&theirs_path, &theirs);

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "an empty add/add base must still merge: {}",
            stderr(&out)
        );

        let mut expected = ours.clone();
        expected
            .properties
            .insert("theirs".to_string(), "2".to_string());
        expected
            .out
            .push(out_edge("driven-by", "requirements.requirement.other"));

        let text = std::fs::read_to_string(&ours_path).unwrap();
        let written: NodeFile = serde_json::from_str(&text).unwrap();
        assert_eq!(written, expected);
        assert_eq!(text, serde_json::to_string_pretty(&expected).unwrap());
    }

    /// `apg spec conflicts` exits 0 on an unmerged tree and reports each
    /// unmerged `apg/layers/**` path with its base/ours/theirs stages — the
    /// deterministic report `apg::spec_conflict` renders.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn spec_conflicts_reports_each_unmerged_layers_path_and_its_three_sides() {
        let (repo, path) = conflicted_layer_repo("conflict-report");
        let out = ApgCommand::new(&["spec", "conflicts"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "an unmerged tree is a successful report, not an error: {}",
            stderr(&out)
        );
        let report = stdout(&out);
        assert!(
            report.contains("1 unmerged durable node file(s)"),
            "the report must count the one conflicted node file: {report}"
        );
        assert!(
            report.contains(&path),
            "the report must name the unmerged path `{path}`: {report}"
        );
        for (side, body) in [
            ("base", "base prose"),
            ("ours", "ours prose"),
            ("theirs", "theirs prose"),
        ] {
            assert!(
                report.contains(&format!("{side}: requirements.requirement.demo"))
                    && report.contains(body),
                "the report must name the {side} stage of `{path}`: {report}"
            );
        }
    }

    /// A graph-read command refuses while the tree is unmerged: `apg query`
    /// fails non-zero with the same base/ours/theirs report (the database-open
    /// guard fires before a stale graph is served). Once the conflict is staged
    /// away the guard no longer fires and the read falls through to the
    /// fixture's absent database.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn query_refuses_with_the_unmerged_report_while_the_tree_is_unmerged() {
        let (repo, path) = conflicted_layer_repo("query-refusal");
        let query = "MATCH (n:File) RETURN n.fqn LIMIT 1";
        let out = ApgCommand::new(&["query", query])
            .env("APG_PROJECT", "")
            .cwd(&repo.root)
            .output();
        assert!(
            !out.status.success(),
            "a graph read must refuse an unmerged durable node-file tree"
        );
        let err = stderr(&out);
        assert!(
            err.contains("refused") && err.contains("unmerged"),
            "the read must refuse with the unmerged report: {err}"
        );
        assert!(
            err.contains(&path),
            "the refusal must name the unmerged path `{path}`: {err}"
        );
        for side in ["base", "ours", "theirs"] {
            assert!(
                err.contains(&format!("{side}: requirements.requirement.demo")),
                "the refusal must carry the same {side} stage report: {err}"
            );
        }

        let git = git2_repo(&repo);
        let mut index = git.index().unwrap();
        index.add_path(Path::new(&path)).unwrap();
        index.write().unwrap();
        let out = ApgCommand::new(&["query", query])
            .env("APG_PROJECT", "")
            .cwd(&repo.root)
            .output();
        let err = stderr(&out);
        assert!(
            !out.status.success(),
            "the fixture has no database to serve the read from"
        );
        assert!(
            !err.contains("durable node-file tree is unmerged"),
            "a resolved index must not trip the unmerged guard: {err}"
        );
        assert!(
            err.contains("db.lbug"),
            "the read falls through to the missing database: {err}"
        );
    }
}
