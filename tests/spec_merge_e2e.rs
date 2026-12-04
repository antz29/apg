//! Relocated e2e tests for the `spec_merge` module: git's custom merge driver
//! `apg spec merge-driver %O %A %B` for the durable `apg/layers/**` node files
//! (SPEC §4.1).
//!
//! Real I/O only — every scenario builds a scratch `/tmp` git repository,
//! writes the three node-file inputs git would hand the driver, and runs the
//! built `apg` binary as a separate process: a disjoint union lands through the
//! canonical node-file writer, a same-field conflict and a validator-rejected
//! result both leave the path untouched (the non-zero exit git turns into a
//! conflicted path), and an add/add merge handles git's empty `%O`. Every test
//! is `#[ignore]`d and runs through `cargo test-e2e`.

mod common;

use std::path::Path;
use std::process::Output;

use apg::layers::{NodeFile, write_node};
use apg::testutil::{ApgCommand, Repo, in_edge, node, out_edge};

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
}
