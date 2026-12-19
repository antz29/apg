//! Relocated e2e tests for the `spec_merge` module: git's custom merge driver
//! `apg spec merge-driver %O %A %B %P` for the durable `apg/layers/**` node
//! files (SPEC §4.1).
//!
//! Real I/O only — every scenario builds a scratch `/tmp` git repository,
//! writes the three node-file inputs git would hand the driver, and runs the
//! built `apg` binary as a separate process: a disjoint union lands through the
//! canonical node-file writer, a same-field conflict and a validator-rejected
//! result both leave the path untouched (the non-zero exit git turns into a
//! conflicted path), and an add/add merge handles git's empty `%O`. Later
//! scenarios start from a real conflicted merge: `apg spec conflicts` reports
//! each unmerged `apg/layers/**` path's base/ours/theirs stages, `apg query`
//! refuses with that same report while the tree is unmerged, `apg spec resolve`
//! lands a chosen side/field/edge while other files stay unmerged (the
//! resolution-scoped lint skips conflict-marker files), and `apg node`/`apg
//! edge` still refuse on the default branch. Every test is `#[ignore]`d and
//! runs through `cargo test-e2e`.

mod common;

use std::path::Path;
use std::process::Output;

use apg::backlog::{BacklogItem, BacklogState, BlockedReason, DoingStatus};
use apg::layers::{LAYERS_DIR, NodeFile, write_node};
use apg::specs;
use apg::testutil::{
    ApgCommand, Repo, apg_bin, git2_repo, in_edge, node, out_edge, remove, scan_checkout,
    valid_model,
};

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

/// Runs the real `git` CLI in `repo` (the merge driver binds through git's
/// config, which libgit2 does not execute).
fn run_git(repo: &Repo, args: &[&str]) -> Output {
    std::process::Command::new("git")
        .current_dir(&repo.root)
        .args(args)
        .output()
        .expect("spawn git")
}

/// Configures the repo-local `apg-durable-node` merge driver to run the built
/// candidate binary the way `apg init` registers it, with git's `%P` — the real
/// working-tree path a real merge alone provides.
fn configure_merge_driver(repo: &Repo) {
    let mut config = git2_repo(repo).config().unwrap();
    config
        .set_str("merge.apg-durable-node.name", "apg node file merge")
        .unwrap();
    config
        .set_str(
            "merge.apg-durable-node.driver",
            &format!("{} spec merge-driver %O %A %B %P", apg_bin().display()),
        )
        .unwrap();
}

/// The child's stderr as a string, for message assertions.
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The child's stdout as a string, for report assertions.
fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A backlog item with the fixed fixture id `demo`, no bucket or reason.
fn backlog_item(state: BacklogState, rank: i64, body: &str) -> BacklogItem {
    BacklogItem {
        id: "demo".to_string(),
        state,
        rank,
        body: body.to_string(),
        reason: None,
        depends_on: Vec::new(),
        kind: None,
        ..Default::default()
    }
}

/// Writes a backlog item's canonical markdown to `path` (creating its dir).
fn write_item(path: &Path, item: &BacklogItem) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, item.render()).unwrap();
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

/// Seeds `nodes` under `apg/layers/**` through the pure single-file writer —
/// the fixture builder for a complete model the resolution-scoped lint gates a
/// resolution against (no database or `write_project` validation involved).
fn seed_nodes(apg_root: &Path, nodes: &[NodeFile]) {
    for node in nodes {
        write_node(apg_root, node).unwrap();
    }
}

/// A `global` constraint whose body and `owner` metadata differ on each side, so
/// every conflicted file rewrites the same line and git reports a conflict. A
/// constraint carries no cardinality obligation, so a tree which still skips
/// one conflicted constraint stays lint-clean for the resolution gate.
fn conflicted_constraint(name: &str) -> (NodeFile, NodeFile, NodeFile) {
    let mut base = node("global", "constraint", name);
    base.body = "base prose".to_string();
    let mut ours = base.clone();
    ours.body = "ours prose".to_string();
    ours.properties
        .insert("owner".to_string(), "ours".to_string());
    let mut theirs = base.clone();
    theirs.body = "theirs prose".to_string();
    theirs
        .properties
        .insert("owner".to_string(), "theirs".to_string());
    (base, ours, theirs)
}

/// A scratch repo left in a genuine unmerged state over one or more
/// `apg/layers/**` node files: `seed` plus each triple's base file is the base
/// commit, then `main` and a `theirs` branch each rewrite every triple's file,
/// so a real `Repository::merge` leaves the base/ours/theirs stages in the index
/// and git's conflict markers in every working file. Returns the repo and each
/// conflicted repo-relative path (in triple order).
fn conflicted_nodes_repo(
    tag: &str,
    seed: &[NodeFile],
    triples: &[(NodeFile, NodeFile, NodeFile)],
) -> (Repo, Vec<String>) {
    let repo = Repo::new(tag);
    let apg_root = repo.apg_root();
    let paths: Vec<String> = triples
        .iter()
        .map(|(base, _, _)| {
            format!(
                "{}/{LAYERS_DIR}/{}/{}/{}.json",
                specs::LAYOUT,
                base.layer,
                base.node_type,
                base.name
            )
        })
        .collect();
    seed_nodes(&apg_root, seed);
    for (base, _, _) in triples {
        write_node(&apg_root, base).unwrap();
    }
    repo.commit_all("base");

    let git = git2_repo(&repo);
    let base = git.head().unwrap().peel_to_commit().unwrap();
    git.branch("theirs", &base, false).unwrap();

    for (_, ours, _) in triples {
        write_node(&apg_root, ours).unwrap();
    }
    repo.commit_all("ours");

    git.set_head("refs/heads/theirs").unwrap();
    git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .unwrap();
    for (_, _, theirs) in triples {
        write_node(&apg_root, theirs).unwrap();
    }
    repo.commit_all("theirs");

    git.set_head("refs/heads/main").unwrap();
    git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .unwrap();
    let theirs = git.find_reference("refs/heads/theirs").unwrap();
    let theirs = git.reference_to_annotated_commit(&theirs).unwrap();
    git.merge(&[&theirs], None, None).unwrap();

    let index = git.index().unwrap();
    assert_eq!(
        index.conflicts().unwrap().count(),
        triples.len(),
        "the fixture must leave every node file unmerged"
    );
    for path in &paths {
        let worktree = std::fs::read_to_string(repo.root.join(path)).unwrap();
        assert!(
            worktree.contains("<<<<<<<"),
            "the fixture must leave git's conflict markers in `{path}`: {worktree}"
        );
    }
    (repo, paths)
}

/// Seeds the backlog item whose id is the project name as a COMMITTED tracked
/// file (a `Repo::new` local fixture with no `apg init`): start's backlog-layout
/// self-heal then untracks/ignores it, so the claim adds no commit beyond the
/// existing heal.
fn seed_start_item_tracked(repo: &Repo, id: &str) {
    let backlog = repo.apg_root().join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\n---\n{id} body\n"),
    )
    .unwrap();
    repo.commit_all(&format!("seed backlog item {id}"));
}

/// Seeds the backlog item whose id is the project name into an already-inited
/// local layout (gitignored + untracked), so `apg project start <id>` claims it
/// with no extra commit.
fn seed_start_item_ignored(repo: &Repo, id: &str) {
    let backlog = repo.apg_root().join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\n---\n{id} body\n"),
    )
    .unwrap();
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

    /// A real `git merge` hands the driver temporary `%O`/`%A`/`%B` files and
    /// the real working-tree path only as `%P`; routing on the temp `%A` left
    /// `.merge_file_*` nameless. A disjoint two-sided node edit must resolve
    /// structurally and land on the working-tree path git reads back.
    #[test]
    #[ignore = "e2e tier: real git merge + spawned merge driver; run via cargo test-e2e"]
    fn a_real_layers_merge_resolves_through_the_shipped_driver() {
        let repo = Repo::new("layers-real-merge");
        repo.write(".gitattributes", "apg/layers/** merge=apg-durable-node\n");
        let apg_root = repo.apg_root();

        let mut base = node("domain", "service", "order-handler");
        base.body = "base prose".to_string();
        let mut ours = base.clone();
        ours.body = "ours prose".to_string();
        let mut theirs = base.clone();
        theirs
            .properties
            .insert("theirs".to_string(), "2".to_string());
        theirs
            .out
            .push(out_edge("driven-by", "requirements.requirement.theirs"));

        write_node(&apg_root, &base).unwrap();
        repo.commit_all("base");

        let git = git2_repo(&repo);
        let base_commit = git.head().unwrap().peel_to_commit().unwrap();
        git.branch("theirs", &base_commit, false).unwrap();

        write_node(&apg_root, &ours).unwrap();
        repo.commit_all("ours");

        git.set_head("refs/heads/theirs").unwrap();
        git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        write_node(&apg_root, &theirs).unwrap();
        repo.commit_all("theirs");

        git.set_head("refs/heads/main").unwrap();
        git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        configure_merge_driver(&repo);

        let out = run_git(&repo, &["merge", "--no-edit", "theirs"]);
        assert!(
            out.status.success(),
            "a disjoint layers merge must resolve through the driver: {}{}",
            stdout(&out),
            stderr(&out)
        );

        // The merged node landed on the real working-tree path (not a temp
        // file), in canonical form: ours' body plus theirs' property and edge.
        let path = repo
            .root
            .join("apg/layers/domain/service/order-handler.json");
        let text = std::fs::read_to_string(&path).unwrap();
        let written: NodeFile = serde_json::from_str(&text).unwrap();
        let mut expected = ours.clone();
        expected
            .properties
            .insert("theirs".to_string(), "2".to_string());
        expected
            .out
            .push(out_edge("driven-by", "requirements.requirement.theirs"));
        assert_eq!(written, expected);
        assert_eq!(
            text,
            serde_json::to_string_pretty(&expected).unwrap(),
            "the driver must land the canonical node file"
        );
        assert!(
            !text.contains("<<<<<<<"),
            "the structural merge leaves no conflict markers: {text}"
        );

        remove(&repo);
    }

    /// Two sides of a conflicted `apg/backlog/<id>.md` that change **disjoint**
    /// metadata fields and **disjoint** body regions merge structurally into one
    /// canonical item: the metadata merges per field and the body per line, not
    /// as a text union.
    #[test]
    #[ignore = "e2e tier: real I/O (backlog item files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn backlog_disjoint_fields_and_body_regions_merge_structurally() {
        let repo = Repo::new("backlog-merge-union");
        let ours_path = repo.apg_root().join("backlog/demo.md");

        let base = backlog_item(BacklogState::Next, 10, "alpha\nbravo\ncharlie\ndelta\necho");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        ours.body = "alpha\nBRAVO\ncharlie\ndelta\necho".to_string();
        let mut theirs = base.clone();
        theirs.rank = 20;
        theirs.body = "alpha\nbravo\ncharlie\ndelta\nECHO".to_string();

        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "disjoint metadata fields and body regions must merge: {}",
            stderr(&out)
        );

        let mut expected = ours.clone();
        expected.rank = 20;
        expected.body = "alpha\nBRAVO\ncharlie\ndelta\nECHO".to_string();
        let text = std::fs::read_to_string(&ours_path).unwrap();
        let written = BacklogItem::parse(&ours_path, &text).unwrap();
        assert_eq!(written, expected);
        assert_eq!(
            text,
            expected.render(),
            "the driver must write the canonical rendered item"
        );
    }

    /// A metadata field both sides changed to different values is refused with a
    /// non-zero exit and leaves `%A` byte-identical — no side is silently chosen.
    #[test]
    #[ignore = "e2e tier: real I/O (backlog item files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn backlog_same_metadata_field_conflict_leaves_the_path_untouched() {
        let repo = Repo::new("backlog-merge-field-conflict");
        let ours_path = repo.apg_root().join("backlog/demo.md");

        let base = backlog_item(BacklogState::Next, 10, "alpha\nbravo");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        let mut theirs = base.clone();
        theirs.state = BacklogState::Done;

        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "a same-field metadata conflict must exit non-zero"
        );
        let err = stderr(&out);
        assert!(
            err.contains("state") && err.contains("conflict"),
            "the refusal must name the conflicting field and the conflict: {err}"
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land a chosen side into %A"
        );
    }

    /// The two sides changing the same body line is an overlapping region, not a
    /// disjoint one: the merge exits non-zero and `%A` stays byte-identical.
    #[test]
    #[ignore = "e2e tier: real I/O (backlog item files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn backlog_overlapping_body_region_conflicts_and_leaves_the_path_untouched() {
        let repo = Repo::new("backlog-merge-body-conflict");
        let ours_path = repo.apg_root().join("backlog/demo.md");

        let base = backlog_item(BacklogState::Next, 10, "alpha\nbravo\ncharlie\ndelta");
        let mut ours = base.clone();
        ours.body = "alpha\nBRAVO\ncharlie\ndelta".to_string();
        let mut theirs = base.clone();
        theirs.body = "alpha\nCHANGED\ncharlie\ndelta".to_string();

        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "an overlapping body region must exit non-zero"
        );
        let err = stderr(&out);
        assert!(
            err.contains("body") && err.contains("conflict"),
            "the refusal must name the conflicting body field: {err}"
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land a chosen side into %A"
        );
    }

    /// `depends-on` merges as one metadata field: a one-sided dependency edit
    /// lands the changed side's list and leaves every other field the unchanged
    /// side held, two sides changing the list differently conflict (naming
    /// `depends-on` and leaving `%A` byte-identical), and an identical change on
    /// both sides agrees.
    #[test]
    #[ignore = "e2e tier: real I/O (backlog item files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn backlog_depends_on_one_side_wins_and_both_sides_conflict() {
        // One-sided: only theirs edits the list, so its new list lands and the
        // unchanged side's state, rank, bucket and body survive.
        let repo = Repo::new("backlog-merge-depends-one-sided");
        let ours_path = repo.apg_root().join("backlog/demo.md");

        let mut base = backlog_item(BacklogState::Next, 10, "alpha\nbravo");
        base.bucket = Some(BacklogState::Now);
        base.depends_on = vec!["a".to_string()];
        let ours = base.clone();
        let mut theirs = base.clone();
        theirs.depends_on = vec!["a".to_string(), "b".to_string()];

        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "a one-sided dependency edit must merge: {}",
            stderr(&out)
        );
        let text = std::fs::read_to_string(&ours_path).unwrap();
        let merged = BacklogItem::parse(&ours_path, &text).unwrap();
        assert_eq!(
            merged.depends_on,
            ["a", "b"],
            "the changed side's dependency list must land"
        );
        assert_eq!(
            (
                merged.state,
                merged.rank,
                merged.bucket,
                merged.body.as_str()
            ),
            (ours.state, ours.rank, ours.bucket, ours.body.as_str()),
            "a one-sided dependency edit must leave the unchanged side's other fields alone"
        );
        assert_eq!(
            text,
            theirs.render(),
            "the driver must write the canonical item"
        );

        // Both sides replace the list differently: a conflict, and `%A` stays
        // byte-identical (no side is silently chosen).
        let repo = Repo::new("backlog-merge-depends-conflict");
        let ours_path = repo.apg_root().join("backlog/demo.md");

        let mut base = backlog_item(BacklogState::Next, 10, "alpha\nbravo");
        base.depends_on = vec!["a".to_string(), "b".to_string()];
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string()];
        let mut theirs = base.clone();
        theirs.depends_on = vec!["b".to_string()];

        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "two different dependency edits must exit non-zero"
        );
        let err = format!("{}{}", stderr(&out), stdout(&out));
        assert!(
            err.contains("depends-on") && err.contains("conflict"),
            "the refusal must name the conflicting field and the conflict: {err}"
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land a chosen side into %A"
        );

        // Identical changes on both sides agree: the merge lands and exits zero.
        let repo = Repo::new("backlog-merge-depends-agreement");
        let ours_path = repo.apg_root().join("backlog/demo.md");

        let mut base = backlog_item(BacklogState::Next, 10, "alpha\nbravo");
        base.depends_on = vec!["a".to_string()];
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string(), "b".to_string()];
        let theirs = ours.clone();

        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);

        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "identical dependency edits must agree: {}",
            stderr(&out)
        );
        let text = std::fs::read_to_string(&ours_path).unwrap();
        let merged = BacklogItem::parse(&ours_path, &text).unwrap();
        assert_eq!(merged.depends_on, ["a", "b"]);
        assert_eq!(text, ours.render(), "the agreed list must land unchanged");
    }

    /// `substate` and the `blocked` record merge per field through the shipped
    /// merge driver on a `doing` item: a one-sided edit on either lands into
    /// the canonical rendered item, two sides differing differently on either
    /// conflict (naming the field and leaving `%A` byte-identical), and
    /// identical edits on both sides agree.
    #[test]
    #[ignore = "e2e tier: real I/O (backlog item files in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn backlog_doing_substate_and_blocked_record_fields_merge_per_field() {
        // One-sided `substate`: only theirs marks the item blocked; the
        // unchanged side's other fields survive and the canonical item lands.
        let repo = Repo::new("backlog-merge-substate-one-sided");
        let ours_path = repo.apg_root().join("backlog/demo.md");
        let base = backlog_item(BacklogState::Doing, 10, "alpha\nbravo");
        let ours = base.clone();
        let mut theirs = base.clone();
        theirs.substate = Some(DoingStatus::Blocked);
        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "a one-sided substate edit must merge: {}",
            stderr(&out)
        );
        let mut expected = ours.clone();
        expected.substate = Some(DoingStatus::Blocked);
        let text = std::fs::read_to_string(&ours_path).unwrap();
        let written = BacklogItem::parse(&ours_path, &text).unwrap();
        assert_eq!(written, expected);
        assert_eq!(
            text,
            expected.render(),
            "the driver must write the canonical rendered item"
        );

        // One-sided blocked record: only theirs records an explicit reason on
        // an already-blocked item.
        let repo = Repo::new("backlog-merge-blocked-one-sided");
        let ours_path = repo.apg_root().join("backlog/demo.md");
        let mut base = backlog_item(BacklogState::Doing, 10, "alpha\nbravo");
        base.substate = Some(DoingStatus::Blocked);
        let ours = base.clone();
        let mut theirs = base.clone();
        theirs.blocked_reason = Some(BlockedReason::Explicit("waiting on review".into()));
        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "a one-sided blocked-record edit must merge: {}",
            stderr(&out)
        );
        let mut expected = ours.clone();
        expected.blocked_reason = Some(BlockedReason::Explicit("waiting on review".into()));
        let text = std::fs::read_to_string(&ours_path).unwrap();
        let written = BacklogItem::parse(&ours_path, &text).unwrap();
        assert_eq!(written, expected);
        assert_eq!(
            text,
            expected.render(),
            "the driver must write the canonical rendered item"
        );

        // Both sides change `substate` differently: conflict naming `substate`,
        // `%A` byte-identical.
        let repo = Repo::new("backlog-merge-substate-conflict");
        let ours_path = repo.apg_root().join("backlog/demo.md");
        let base = backlog_item(BacklogState::Doing, 10, "alpha\nbravo");
        let mut ours = base.clone();
        ours.substate = Some(DoingStatus::Active);
        let mut theirs = base.clone();
        theirs.substate = Some(DoingStatus::Blocked);
        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();
        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "two different substate edits must exit non-zero"
        );
        let err = stderr(&out);
        assert!(
            err.contains("substate") && err.contains("conflict"),
            "the refusal must name the conflicting field and the conflict: {err}"
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land a chosen side into %A"
        );

        // Both sides change the blocked record differently: conflict naming
        // `blocked`, `%A` byte-identical.
        let repo = Repo::new("backlog-merge-blocked-conflict");
        let ours_path = repo.apg_root().join("backlog/demo.md");
        let mut base = backlog_item(BacklogState::Doing, 10, "alpha\nbravo");
        base.substate = Some(DoingStatus::Blocked);
        base.blocked_reason = Some(BlockedReason::Dependency);
        let mut ours = base.clone();
        ours.blocked_reason = Some(BlockedReason::Explicit("a".into()));
        let mut theirs = base.clone();
        theirs.blocked_reason = Some(BlockedReason::Explicit("b".into()));
        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let before = std::fs::read(&ours_path).unwrap();
        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            !out.status.success(),
            "two different blocked-record edits must exit non-zero"
        );
        let err = stderr(&out);
        assert!(
            err.contains("blocked") && err.contains("conflict"),
            "the refusal must name the conflicting field and the conflict: {err}"
        );
        assert_eq!(
            std::fs::read(&ours_path).unwrap(),
            before,
            "a refused merge must not land a chosen side into %A"
        );

        // Identical edits to both on both sides agree and land.
        let repo = Repo::new("backlog-merge-substate-blocked-agreement");
        let ours_path = repo.apg_root().join("backlog/demo.md");
        let base = backlog_item(BacklogState::Doing, 10, "alpha\nbravo");
        let mut ours = base.clone();
        ours.substate = Some(DoingStatus::Blocked);
        ours.blocked_reason = Some(BlockedReason::Explicit("same".into()));
        let theirs = ours.clone();
        write_item(&ours_path, &ours);
        let base_path = repo.root.join("base.md");
        let theirs_path = repo.root.join("theirs.md");
        write_item(&base_path, &base);
        write_item(&theirs_path, &theirs);
        let out = run_driver(&repo, &base_path, &ours_path, &theirs_path);
        assert!(
            out.status.success(),
            "identical substate and blocked edits must agree: {}",
            stderr(&out)
        );
        let text = std::fs::read_to_string(&ours_path).unwrap();
        let written = BacklogItem::parse(&ours_path, &text).unwrap();
        assert_eq!(written, ours);
        assert_eq!(
            text,
            ours.render(),
            "the agreed item must land unchanged in canonical form"
        );
    }

    /// `apg init` binds `apg/backlog/**` to the same durable merge driver,
    /// additively beside the existing `apg/layers/**` line and unrelated
    /// `.gitattributes` lines. A second `apg init` is refused (it is fresh-only)
    /// naming `apg upgrade` and writes nothing; a later `apg project start`
    /// still shares the additively registered bindings without duplicating them.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp git repo + spawned apg); run via cargo test-e2e"]
    fn backlog_merge_driver_binding_is_additive_and_idempotent() {
        const LAYERS_BINDING: &str = "apg/layers/** merge=apg-durable-node";
        const BACKLOG_BINDING: &str = "apg/backlog/** merge=apg-durable-node";
        const ATTRIBUTE_A: &str = "*.md text eol=lf";
        const ATTRIBUTE_B: &str = "*.png binary";

        let attrs =
            |repo: &Repo| std::fs::read_to_string(repo.root.join(".gitattributes")).unwrap();

        let repo = Repo::new("backlog-merge-driver-attrs");
        // `apg init` is fresh-only: drop the fixture's committed config so the
        // first init takes the fresh path it owns.
        std::fs::remove_file(repo.apg_root().join("config.json")).unwrap();
        std::fs::write(
            repo.root.join(".gitattributes"),
            format!("{ATTRIBUTE_A}\n{ATTRIBUTE_B}\n"),
        )
        .unwrap();
        repo.commit_all("pre-existing .gitattributes");

        let home =
            std::env::temp_dir().join(format!("apg-backlog-attrs-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let init = || {
            ApgCommand::new(&["init", "."])
                .cwd(&repo.root)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        let out = init();
        assert!(
            out.status.success(),
            "apg init failed: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let first = attrs(&repo);
        for binding in [LAYERS_BINDING, BACKLOG_BINDING] {
            assert_eq!(
                first.lines().filter(|l| l.trim() == binding).count(),
                1,
                "apg init must append exactly one `{binding}` line: {first}"
            );
        }
        for line in [ATTRIBUTE_A, ATTRIBUTE_B] {
            assert!(
                first.lines().any(|l| l.trim() == line),
                "the unrelated line `{line}` must survive: {first}"
            );
        }

        // A second `apg init` is refused before any write — init is fresh-only
        // and names the version-advancing `apg upgrade` (the config is already
        // present). The binding count and every other line stay untouched.
        let config_before = std::fs::read(repo.apg_root().join("config.json")).unwrap();
        let out = init();
        assert!(
            !out.status.success(),
            "a second apg init must refuse the existing layout: {}",
            stdout(&out)
        );
        let second_err = stderr(&out);
        assert!(
            second_err.contains("apg upgrade"),
            "the refusal must name `apg upgrade`: {second_err}"
        );
        assert_eq!(
            attrs(&repo),
            first,
            "a refused apg init must not duplicate a binding or touch another line"
        );
        for binding in [LAYERS_BINDING, BACKLOG_BINDING] {
            assert_eq!(
                attrs(&repo).lines().filter(|l| l.trim() == binding).count(),
                1,
                "a refused apg init must leave exactly one `{binding}` line"
            );
        }
        assert_eq!(
            std::fs::read(repo.apg_root().join("config.json")).unwrap(),
            config_before,
            "a refused apg init must not rewrite the config"
        );

        repo.commit_all("register the merge drivers");
        scan_checkout(&repo.root).unwrap();
        seed_start_item_ignored(&repo, "demo");
        let out = ApgCommand::new(&["project", "start", "demo"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "apg project start failed: {}{}",
            stdout(&out),
            stderr(&out)
        );
        assert_eq!(
            attrs(&repo),
            first,
            "apg project start must not duplicate either binding"
        );

        remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `apg spec conflicts` lists an unmerged `apg/backlog/<id>.md` with its
    /// three stages, while `apg query` still serves the graph: a backlog-only
    /// conflict never trips the durable-node read guard.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn spec_conflicts_lists_an_unmerged_backlog_item_and_query_still_serves() {
        let repo = Repo::new("backlog-conflict-report");
        let rel = "apg/backlog/demo.md";

        let base = backlog_item(BacklogState::Next, 10, "alpha\nbravo\ncharlie");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        let mut theirs = base.clone();
        theirs.rank = 20;

        repo.write(rel, &base.render());
        repo.commit_all("base");
        // A current scan on the base commit, so the graph is servable while the
        // tree is later left unmerged (hermetic in-process — no frontend spawns).
        scan_checkout(&repo.root).unwrap();

        let git = git2_repo(&repo);
        let base_commit = git.head().unwrap().peel_to_commit().unwrap();
        git.branch("theirs", &base_commit, false).unwrap();

        repo.write(rel, &ours.render());
        repo.commit_all("ours");

        git.set_head("refs/heads/theirs").unwrap();
        git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        repo.write(rel, &theirs.render());
        repo.commit_all("theirs");

        git.set_head("refs/heads/main").unwrap();
        git.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        let theirs_ref = git.find_reference("refs/heads/theirs").unwrap();
        let theirs_ac = git.reference_to_annotated_commit(&theirs_ref).unwrap();
        git.merge(&[&theirs_ac], None, None).unwrap();
        assert!(
            git.index().unwrap().has_conflicts(),
            "the fixture must leave the backlog item unmerged"
        );

        let out = ApgCommand::new(&["spec", "conflicts"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "an unmerged tree is a successful report: {}",
            stderr(&out)
        );
        let report = stdout(&out);
        assert!(
            report.contains("1 unmerged backlog item file(s)"),
            "the report must count the backlog item: {report}"
        );
        assert!(
            !report.contains("unmerged durable node file(s)"),
            "a backlog-only conflict must not be reported as a node-file conflict: {report}"
        );
        assert!(
            report.contains("apg/backlog/demo.md"),
            "the report must name the unmerged path: {report}"
        );
        for stage in [
            "base: state next; rank 10",
            "ours: state now; rank 10",
            "theirs: state next; rank 20",
        ] {
            assert!(
                report.contains(stage),
                "the report must carry the `{stage}` stage: {report}"
            );
        }

        // A backlog-only conflict does not refuse a graph read: the fixture's
        // scanned (empty) database is served.
        let out = ApgCommand::new(&["query", "MATCH (n:File) RETURN n.fqn LIMIT 1"])
            .env("APG_PROJECT", "")
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "a backlog-only conflict must not refuse a graph read: {}",
            stderr(&out)
        );
        assert!(
            !stderr(&out).contains("unmerged"),
            "the read must not report the unmerged tree: {}",
            stderr(&out)
        );
        assert!(
            stdout(&out).contains("n.fqn"),
            "the graph read must serve the fixture database: {}",
            stdout(&out)
        );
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

    /// Resolving one node file succeeds on the default branch while another
    /// `apg/layers/**` file is still unmerged: the resolution-scoped lint skips
    /// the other conflict-marker file rather than failing on it. The chosen side
    /// lands through the canonical writer and is staged (its conflict stages
    /// cleared), the other file is still reported by `apg spec conflicts`, and
    /// once it is resolved too the tree passes `apg spec lint`.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn resolve_one_unmerged_file_lands_while_another_stays_conflicted() {
        let alpha = conflicted_constraint("alpha");
        let beta = conflicted_constraint("beta");
        let (repo, paths) =
            conflicted_nodes_repo("resolve-side", &[], &[alpha.clone(), beta.clone()]);
        let (alpha_path, beta_path) = (&paths[0], &paths[1]);

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "global.constraint.alpha",
            "--side",
            "theirs",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "resolving one file must succeed while another stays unmerged: {}{}",
            stdout(&out),
            stderr(&out)
        );

        let text = std::fs::read_to_string(repo.root.join(alpha_path)).unwrap();
        let written: NodeFile = serde_json::from_str(&text).unwrap();
        assert_eq!(written, alpha.2, "the chosen side must land");
        assert_eq!(
            text,
            serde_json::to_string_pretty(&alpha.2).unwrap(),
            "the resolution must land through the canonical node-file writer"
        );

        let index = git2_repo(&repo).index().unwrap();
        assert!(
            index.get_path(Path::new(alpha_path), 0).is_some(),
            "the resolved file must be staged"
        );
        for stage in 1..=3 {
            assert!(
                index.get_path(Path::new(alpha_path), stage).is_none(),
                "the resolved file must clear its conflict stages"
            );
        }

        let out = ApgCommand::new(&["spec", "conflicts"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "the report must succeed: {}",
            stderr(&out)
        );
        let report = stdout(&out);
        assert!(
            report.contains("1 unmerged durable node file(s)"),
            "the report must count only the still-unmerged file: {report}"
        );
        assert!(
            !report.contains(alpha_path),
            "the resolved file must no longer be reported: {report}"
        );
        assert!(
            report.contains(beta_path),
            "the other file must still be reported: {report}"
        );
        assert!(
            std::fs::read_to_string(repo.root.join(beta_path))
                .unwrap()
                .contains("<<<<<<<"),
            "the other file must stay conflicted on disk"
        );

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "global.constraint.beta",
            "--side",
            "ours",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "the remaining file must resolve once the other is done: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let text = std::fs::read_to_string(repo.root.join(beta_path)).unwrap();
        assert_eq!(serde_json::from_str::<NodeFile>(&text).unwrap(), beta.1);

        let out = ApgCommand::new(&["spec", "lint"]).cwd(&repo.root).output();
        assert!(
            out.status.success(),
            "the resolved tree must pass the spec lint: {}{}",
            stdout(&out),
            stderr(&out)
        );
    }

    /// Field resolutions land exactly as chosen: each `--field body=<side>` and
    /// `--field properties.<key>=<side>` replaces that one dimension of the
    /// chosen side, the resolved tree passes the spec lint, and the untouched
    /// other unmerged file never blocks the gate.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn resolve_field_choices_land_and_leave_the_tree_lint_clean() {
        let alpha = conflicted_constraint("alpha");
        let beta = conflicted_constraint("beta");
        let (repo, paths) =
            conflicted_nodes_repo("resolve-field", &[], &[alpha.clone(), beta.clone()]);
        let (alpha_path, beta_path) = (&paths[0], &paths[1]);

        // `--side theirs`, then one property replaced from `ours`.
        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "global.constraint.alpha",
            "--side",
            "theirs",
            "--field",
            "properties.owner=ours",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "a field resolution must land: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let mut expected = alpha.2.clone();
        expected
            .properties
            .insert("owner".to_string(), "ours".to_string());
        let text = std::fs::read_to_string(repo.root.join(alpha_path)).unwrap();
        assert_eq!(serde_json::from_str::<NodeFile>(&text).unwrap(), expected);

        // `--side ours`, then the body replaced from `theirs`.
        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "global.constraint.beta",
            "--side",
            "ours",
            "--field",
            "body=theirs",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "a body field resolution must land: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let mut expected = beta.1.clone();
        expected.body = "theirs prose".to_string();
        let text = std::fs::read_to_string(repo.root.join(beta_path)).unwrap();
        assert_eq!(serde_json::from_str::<NodeFile>(&text).unwrap(), expected);

        let out = ApgCommand::new(&["spec", "lint"]).cwd(&repo.root).output();
        assert!(
            out.status.success(),
            "the resolved tree must pass the spec lint: {}{}",
            stdout(&out),
            stderr(&out)
        );
    }

    /// An edge resolution lands exactly as chosen while a second `apg/layers/**`
    /// file stays unmerged: the service file resolves from `ours` with the
    /// `driven-by` edge taken from `theirs`, the resolution-scoped lint gates it
    /// against the complete model (the still-conflicted constraint is skipped),
    /// and resolving that constraint too leaves the tree passing the spec lint.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn resolve_edge_choice_lands_and_leaves_the_tree_lint_clean() {
        let model = valid_model();
        let mut service_base = model
            .iter()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .clone();
        service_base.body = "base prose".to_string();
        let mut service_ours = service_base.clone();
        service_ours.body = "ours prose".to_string();
        service_ours
            .out
            .retain(|e| !(e.kind == "driven-by" && e.target == "requirements.requirement.refund"));
        let mut service_theirs = service_base.clone();
        service_theirs.body = "theirs prose".to_string();
        // The rest of the complete model seeds the resolution gate; the service
        // file itself is the base of the first conflict.
        let seeded: Vec<NodeFile> = model
            .into_iter()
            .filter(|n| {
                !(n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            })
            .collect();

        let guard = conflicted_constraint("guard");
        let (repo, paths) = conflicted_nodes_repo(
            "resolve-edge",
            &seeded,
            &[
                (service_base, service_ours.clone(), service_theirs),
                guard.clone(),
            ],
        );
        let (service_path, guard_path) = (&paths[0], &paths[1]);

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "domain.service.place-order",
            "--side",
            "ours",
            "--edge",
            "out:driven-by:requirements.requirement.refund=theirs",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "an edge resolution must land: {}{}",
            stdout(&out),
            stderr(&out)
        );

        let mut expected = service_ours.clone();
        expected
            .out
            .push(out_edge("driven-by", "requirements.requirement.refund"));
        let text = std::fs::read_to_string(repo.root.join(service_path)).unwrap();
        let written: NodeFile = serde_json::from_str(&text).unwrap();
        assert_eq!(written, expected);
        assert!(
            written
                .out
                .iter()
                .any(|e| e.kind == "driven-by" && e.target == "requirements.requirement.refund"),
            "the chosen edge from `theirs` must be applied"
        );

        let out = ApgCommand::new(&["spec", "conflicts"])
            .cwd(&repo.root)
            .output();
        let report = stdout(&out);
        assert!(
            !report.contains(service_path) && report.contains(guard_path),
            "only the still-conflicted constraint must be reported: {report}"
        );

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "global.constraint.guard",
            "--side",
            "theirs",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "the remaining file must resolve: {}{}",
            stdout(&out),
            stderr(&out)
        );

        let out = ApgCommand::new(&["spec", "lint"]).cwd(&repo.root).output();
        assert!(
            out.status.success(),
            "the resolved tree must pass the spec lint: {}{}",
            stdout(&out),
            stderr(&out)
        );
    }

    /// A parseable node that is the **source** of an edge into a file that is
    /// still unmerged resolves: the endpoint file's identity is its path, so it
    /// can never be dangling, and its conflict markers must not block the
    /// source's resolution. Two conflicted nodes with mutual edges would
    /// otherwise deadlock, each refusing over the other.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn resolve_source_with_an_edge_into_a_still_conflicted_target_lands() {
        let model = valid_model();
        let mut service_base = model
            .iter()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .clone();
        service_base.body = "base prose".to_string();
        service_base
            .out
            .push(out_edge("calls", "domain.service.billing"));
        let mut service_ours = service_base.clone();
        service_ours.body = "ours prose".to_string();
        let mut service_theirs = service_base.clone();
        service_theirs.body = "theirs prose".to_string();

        // The still-unmerged target file the source's `calls` out-edge names.
        let mut billing_base = node("domain", "service", "billing");
        billing_base.body = "base prose".to_string();
        let mut billing_ours = billing_base.clone();
        billing_ours.body = "ours prose".to_string();
        let mut billing_theirs = billing_base.clone();
        billing_theirs.body = "theirs prose".to_string();

        let seeded: Vec<NodeFile> = model
            .into_iter()
            .filter(|n| {
                !(n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            })
            .collect();

        let (repo, paths) = conflicted_nodes_repo(
            "resolve-source-into-unmerged-target",
            &seeded,
            &[
                (service_base, service_ours, service_theirs),
                (billing_base, billing_ours, billing_theirs),
            ],
        );
        let (service_path, billing_path) = (&paths[0], &paths[1]);

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "domain.service.place-order",
            "--side",
            "ours",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            out.status.success(),
            "a source with an edge into a still-unmerged target must resolve: {}{}",
            stdout(&out),
            stderr(&out)
        );

        let text = std::fs::read_to_string(repo.root.join(service_path)).unwrap();
        assert!(
            serde_json::from_str::<NodeFile>(&text)
                .unwrap()
                .out
                .iter()
                .any(|e| e.kind == "calls" && e.target == "domain.service.billing"),
            "the chosen side's edge into the unmerged target must land"
        );
        assert!(
            std::fs::read_to_string(repo.root.join(billing_path))
                .unwrap()
                .contains("<<<<<<<"),
            "the target file must stay conflicted"
        );
    }

    /// An `in:`-edge resolution whose counterpart out-half disagrees is refused
    /// before staging: the service's resolved `realises` in-half does not match
    /// the component's parseable out-half (same endpoints, different edge
    /// properties), so the resolve gate refuses, restores the conflicted file
    /// and leaves its conflict stages in the index. This is the window the next
    /// scan's `check_edge_pairing` would otherwise catch.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn resolve_in_edge_with_a_mismatched_counterpart_refuses_and_restores_the_conflict() {
        let model = valid_model();
        let mut service_base = model
            .iter()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .clone();
        service_base.body = "base prose".to_string();
        let mut service_ours = service_base.clone();
        service_ours.body = "ours prose".to_string();
        let mut service_theirs = service_base.clone();
        service_theirs.body = "theirs prose".to_string();

        // The rest of the complete model seeds the resolution gate, but the
        // component's `realises` out-half carries a property the service's
        // in-half does not: the endpoints agree, the edge properties do not.
        let seeded: Vec<NodeFile> = model
            .into_iter()
            .filter(|n| {
                !(n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            })
            .map(|mut n| {
                if n.layer == "solution" && n.node_type == "component" && n.name == "order-handler"
                {
                    for edge in &mut n.out {
                        if edge.kind == "realises" {
                            edge.properties
                                .insert("flavor".to_string(), "different".to_string());
                        }
                    }
                }
                n
            })
            .collect();

        let guard = conflicted_constraint("guard");
        let (repo, paths) = conflicted_nodes_repo(
            "resolve-in-edge-pairing",
            &seeded,
            &[(service_base, service_ours, service_theirs), guard],
        );
        let service_path = &paths[0];
        let before = std::fs::read_to_string(repo.root.join(service_path)).unwrap();
        assert!(
            before.contains("<<<<<<<"),
            "the fixture must leave the service file conflicted"
        );

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "domain.service.place-order",
            "--side",
            "ours",
            "--edge",
            "in:realises:solution.component.order-handler=theirs",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "a mismatched in-half must be refused: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let err = stderr(&out);
        assert!(
            err.contains("realises")
                && err.contains("solution.component.order-handler")
                && err.contains("unpaired"),
            "the refusal must name the unpaired in-half and its counterpart: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join(service_path)).unwrap(),
            before,
            "a refused resolution must restore the conflicted file"
        );

        let index = git2_repo(&repo).index().unwrap();
        for stage in 1..=3 {
            assert!(
                index.get_path(Path::new(service_path), stage).is_some(),
                "a refused resolution must leave the conflict stage {stage} in the index"
            );
        }
    }

    /// A resolution that leaves a **real** model violation refuses and restores
    /// the conflicted file: `ours` drops every `driven-by` edge, so the service
    /// it resolves to is driven by no Requirement (the §3.4 cardinality) and the
    /// resolution-scoped lint rejects the tree. The working file comes back
    /// byte-for-byte with its conflict markers, the index keeps stages 1..3, and
    /// nothing is staged.
    #[test]
    #[ignore = "e2e tier: real I/O (git merge in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn resolve_leaving_a_real_violation_refuses_and_restores_the_conflict() {
        let model = valid_model();
        let mut service_base = model
            .iter()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .clone();
        service_base.body = "base prose".to_string();
        let mut service_ours = service_base.clone();
        service_ours.body = "ours prose".to_string();
        service_ours.out.retain(|e| e.kind != "driven-by");
        let mut service_theirs = service_base.clone();
        service_theirs.body = "theirs prose".to_string();

        let seeded: Vec<NodeFile> = model
            .into_iter()
            .filter(|n| {
                !(n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            })
            .collect();

        let (repo, paths) = conflicted_nodes_repo(
            "resolve-real-violation",
            &seeded,
            &[(service_base, service_ours, service_theirs)],
        );
        let service_path = &paths[0];
        let before = std::fs::read_to_string(repo.root.join(service_path)).unwrap();
        assert!(
            before.contains("<<<<<<<"),
            "the fixture must leave the service file conflicted"
        );

        let out = ApgCommand::new(&[
            "spec",
            "resolve",
            "domain.service.place-order",
            "--side",
            "ours",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "a resolution leaving a real violation must refuse: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let err = stderr(&out);
        assert!(
            err.contains("driven-by") && err.contains("was not landed"),
            "the refusal must name the violated cardinality and that nothing landed: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join(service_path)).unwrap(),
            before,
            "a refused resolution must restore the conflicted file byte-for-byte"
        );

        let index = git2_repo(&repo).index().unwrap();
        for stage in 1..=3 {
            assert!(
                index.get_path(Path::new(service_path), stage).is_some(),
                "a refused resolution must leave the conflict stage {stage} in the index"
            );
        }
        assert!(
            index.get_path(Path::new(service_path), 0).is_none(),
            "a refused resolution must stage nothing"
        );
    }

    /// The resolution-scoped lint still rejects a **genuinely corrupt** node file
    /// with no conflict-marker line — the marker skip is a scoping carve-out, not
    /// a blanket "ignore anything unparseable". The same corrupt bytes wrapped in
    /// markers are an unresolved file, skipped without error.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch apg/layers tree under /tmp); run via cargo test-e2e"]
    fn resolution_scoped_lint_errors_on_a_corrupt_non_marker_file() {
        let repo = Repo::new("resolution-scoped-corrupt");
        let rel = format!("{}/{LAYERS_DIR}/domain/service/corrupt.json", specs::LAYOUT);
        repo.write(&rel, "{ not a node file");

        let err = apg::spec_lint::lint_resolution_scoped(&repo.apg_root())
            .expect_err("a corrupt non-marker file must be an error");
        let message = err.to_string();
        assert!(
            message.contains("corrupt.json") && message.contains("bad node file"),
            "the error must name the corrupt file: {message}"
        );

        repo.write(
            &rel,
            "<<<<<<< ours\n{ not a node file\n=======\n{ still not\n>>>>>>> theirs\n",
        );
        let errors = apg::spec_lint::lint_resolution_scoped(&repo.apg_root())
            .expect("a conflict-marker file is an unresolved file, not a corrupt one");
        assert!(
            errors.is_empty(),
            "a conflict-marker file must be skipped without error: {errors:?}"
        );
    }

    /// `apg node` and `apg edge` still refuse on the default branch — the
    /// conflict-scoped `apg spec resolve` carve-out does not open the ordinary
    /// durable mutation surface there.
    #[test]
    #[ignore = "e2e tier: real I/O (git index in a /tmp git repo + process spawn); run via cargo test-e2e"]
    fn node_and_edge_mutations_still_refuse_on_the_default_branch() {
        let repo = Repo::new("resolve-default-branch-refusal");
        let refusal = "default branch is never a mutation place";

        let out = ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "sample",
            "--body",
            "prose",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "`apg node add` must refuse on the default branch"
        );
        assert!(
            stderr(&out).contains(refusal),
            "the node refusal must name the default branch: {}",
            stderr(&out)
        );

        let out = ApgCommand::new(&[
            "edge",
            "add",
            "driven-by",
            "domain.service.svc",
            "requirements.requirement.req",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "`apg edge add` must refuse on the default branch"
        );
        assert!(
            stderr(&out).contains(refusal),
            "the edge refusal must name the default branch: {}",
            stderr(&out)
        );
    }

    /// `apg init` and `apg project start` both register the durable-spec merge
    /// driver: the `.gitattributes` binding `apg/layers/** merge=apg-durable-node`
    /// plus the repo-local `merge.apg-durable-node.driver` command. Registration
    /// is additive — unrelated `.gitattributes` lines and unrelated git-config
    /// values are left exactly as they were.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp git repo + spawned apg); run via cargo test-e2e"]
    fn merge_driver_registration_writes_both_git_pieces() {
        const BINDING: &str = "apg/layers/** merge=apg-durable-node";
        const COMMAND: &str = "apg spec merge-driver %O %A %B %P";
        const UNRELATED_ATTRIBUTE: &str = "*.md text eol=lf";

        let attrs =
            |repo: &Repo| std::fs::read_to_string(repo.root.join(".gitattributes")).unwrap();
        let driver = |repo: &Repo| {
            git2_repo(repo)
                .config()
                .unwrap()
                .get_string("merge.apg-durable-node.driver")
                .unwrap()
        };

        // `apg init` on a repo whose `.gitattributes` already carries an
        // unrelated line and whose config carries an unrelated merge driver.
        let repo = Repo::new("merge-driver-init");
        // `apg init` is fresh-only: drop the fixture's committed config so the
        // fresh path is taken.
        std::fs::remove_file(repo.apg_root().join("config.json")).unwrap();
        std::fs::write(
            repo.root.join(".gitattributes"),
            format!("{UNRELATED_ATTRIBUTE}\n"),
        )
        .unwrap();
        repo.commit_all("pre-existing .gitattributes");
        git2_repo(&repo)
            .config()
            .unwrap()
            .set_str("merge.other-driver.driver", "keep-me")
            .unwrap();

        // An isolated HOME with the plugin dependency dir pre-created keeps
        // `apg init`'s suite install off the network (no `bun install`).
        let home = std::env::temp_dir().join(format!("apg-merge-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let out = ApgCommand::new(&["init", "."])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            out.status.success(),
            "apg init failed: {}{}",
            stdout(&out),
            stderr(&out)
        );

        let text = attrs(&repo);
        assert!(
            text.lines().any(|l| l.trim() == BINDING),
            "apg init must bind apg/layers/** to the merge driver: {text}"
        );
        assert!(
            text.lines().any(|l| l.trim() == UNRELATED_ATTRIBUTE),
            "the unrelated .gitattributes line must be left intact: {text}"
        );
        assert_eq!(driver(&repo), COMMAND);
        let config = git2_repo(&repo).config().unwrap();
        assert_eq!(
            config.get_string("merge.other-driver.driver").unwrap(),
            "keep-me",
            "an unrelated merge driver's command must be left intact"
        );
        assert_eq!(
            config.get_string("user.name").unwrap(),
            "apg test",
            "an unrelated git-config value must be left intact"
        );
        drop(config);
        remove(&repo);
        let _ = std::fs::remove_dir_all(&home);

        // `apg project start` writes the same two pieces when both are absent,
        // on a main checkout carrying a current scan (a hermetic in-process one
        // — no frontend spawns).
        let repo = Repo::new("merge-driver-start");
        assert!(
            !repo.root.join(".gitattributes").exists(),
            "the fixture must start with no .gitattributes"
        );
        scan_checkout(&repo.root).unwrap();
        seed_start_item_tracked(&repo, "demo");
        let out = ApgCommand::new(&["project", "start", "demo"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "apg project start failed: {}{}",
            stdout(&out),
            stderr(&out)
        );

        let text = attrs(&repo);
        assert!(
            text.lines().any(|l| l.trim() == BINDING),
            "apg project start must bind apg/layers/** to the merge driver: {text}"
        );
        assert_eq!(driver(&repo), COMMAND);
        remove(&repo);
    }

    /// Registration is additive on the fresh target: a second `apg init` is
    /// refused (it is fresh-only) naming `apg upgrade` and writes nothing,
    /// while a subsequent `apg project start` appends no duplicate
    /// `.gitattributes` binding, leaves every other line intact, and never
    /// overwrites an existing `merge.apg-durable-node.driver` — the user's own
    /// command survives.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp git repo + spawned apg); run via cargo test-e2e"]
    fn merge_driver_registration_is_idempotent_and_additive() {
        const BINDING: &str = "apg/layers/** merge=apg-durable-node";
        const CUSTOM_COMMAND: &str = "custom-merge-command %O %A %B";
        const ATTRIBUTE_A: &str = "*.md text eol=lf";
        const ATTRIBUTE_B: &str = "*.png binary";

        let attrs =
            |repo: &Repo| std::fs::read_to_string(repo.root.join(".gitattributes")).unwrap();
        let driver = |repo: &Repo| {
            git2_repo(repo)
                .config()
                .unwrap()
                .get_string("merge.apg-durable-node.driver")
                .unwrap()
        };

        // A repo whose `.gitattributes` carries two unrelated lines and whose
        // config already carries a *user-chosen* driver command.
        let repo = Repo::new("merge-driver-idempotent");
        // `apg init` is fresh-only: drop the fixture's committed config so the
        // first init takes the fresh path it owns.
        std::fs::remove_file(repo.apg_root().join("config.json")).unwrap();
        std::fs::write(
            repo.root.join(".gitattributes"),
            format!("{ATTRIBUTE_A}\n{ATTRIBUTE_B}\n"),
        )
        .unwrap();
        repo.commit_all("pre-existing .gitattributes");
        {
            let mut config = git2_repo(&repo).config().unwrap();
            config
                .set_str("merge.apg-durable-node.driver", CUSTOM_COMMAND)
                .unwrap();
            config
                .set_str("merge.other-driver.driver", "keep-me")
                .unwrap();
        }

        // An isolated HOME with the plugin dependency dir pre-created keeps
        // each `apg init`'s suite install off the network (no `bun install`).
        let home = std::env::temp_dir().join(format!("apg-merge-idem-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let init = || {
            ApgCommand::new(&["init", "."])
                .cwd(&repo.root)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // First registration: the binding is appended exactly once, the two
        // unrelated lines survive, and the pre-existing driver command is not
        // overwritten.
        let out = init();
        assert!(
            out.status.success(),
            "first apg init failed: {}{}",
            stdout(&out),
            stderr(&out)
        );
        let after_first = attrs(&repo);
        assert_eq!(
            after_first.lines().filter(|l| l.trim() == BINDING).count(),
            1,
            "apg init must append exactly one binding line: {after_first}"
        );
        for line in [ATTRIBUTE_A, ATTRIBUTE_B] {
            assert!(
                after_first.lines().any(|l| l.trim() == line),
                "the unrelated .gitattributes line `{line}` must be left intact: {after_first}"
            );
        }
        assert_eq!(
            driver(&repo),
            CUSTOM_COMMAND,
            "an existing merge.<driver>.driver command must never be overwritten"
        );

        // A second `apg init` is refused before any write — init is fresh-only
        // and names the version-advancing `apg upgrade`. Nothing is duplicated,
        // reordered or overwritten.
        let config_before = std::fs::read(repo.apg_root().join("config.json")).unwrap();
        let out = init();
        assert!(
            !out.status.success(),
            "a second apg init must refuse the existing layout: {}",
            stdout(&out)
        );
        let second_err = stderr(&out);
        assert!(
            second_err.contains("apg upgrade"),
            "the refusal must name `apg upgrade`: {second_err}"
        );
        assert_eq!(
            attrs(&repo),
            after_first,
            "a refused apg init must not append a duplicate binding or touch another line"
        );
        assert_eq!(
            driver(&repo),
            CUSTOM_COMMAND,
            "a refused apg init must not overwrite the driver command"
        );
        assert_eq!(
            std::fs::read(repo.apg_root().join("config.json")).unwrap(),
            config_before,
            "a refused apg init must not rewrite the config"
        );

        // `apg project start` shares the same additive registration path: on a
        // clean main checkout whose binding is already present it is a no-op —
        // no duplicate line, no config rewrite.
        repo.commit_all("register the merge driver");
        scan_checkout(&repo.root).unwrap();
        seed_start_item_ignored(&repo, "demo");
        let out = ApgCommand::new(&["project", "start", "demo"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "apg project start failed: {}{}",
            stdout(&out),
            stderr(&out)
        );
        assert_eq!(
            attrs(&repo),
            after_first,
            "apg project start must not append a duplicate binding"
        );
        assert_eq!(driver(&repo), CUSTOM_COMMAND);

        remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `apg project start` commits the `.gitattributes` self-heal: when the
    /// `apg/layers/** merge=apg-durable-node` binding is missing, start writes
    /// it, registers the repo-local driver command, and **commits** the
    /// `.gitattributes` change — so the binding is in HEAD (not left as an
    /// uncommitted modification) and the main checkout stays clean.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp git repo + spawned apg); run via cargo test-e2e"]
    fn project_start_commits_merge_driver_gitattributes_self_heal() {
        const BINDING: &str = "apg/layers/** merge=apg-durable-node";
        const COMMAND: &str = "apg spec merge-driver %O %A %B %P";
        const UNRELATED_ATTRIBUTE: &str = "*.md text eol=lf";

        // A main checkout whose committed `.gitattributes` lacks the binding.
        let repo = Repo::new("merge-driver-self-heal");
        std::fs::write(
            repo.root.join(".gitattributes"),
            format!("{UNRELATED_ATTRIBUTE}\n"),
        )
        .unwrap();
        repo.commit_all("pre-existing .gitattributes");
        assert!(
            !std::fs::read_to_string(repo.root.join(".gitattributes"))
                .unwrap()
                .lines()
                .any(|l| l.trim() == BINDING),
            "the fixture must start without the merge-driver binding"
        );

        // Main must carry a current scan for start to seed the branch (a
        // hermetic in-process scan — no frontend spawns).
        scan_checkout(&repo.root).unwrap();
        seed_start_item_tracked(&repo, "demo");
        let before = repo.head_sha();

        let out = ApgCommand::new(&["project", "start", "demo"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "apg project start failed: {}{}",
            stdout(&out),
            stderr(&out)
        );

        // The self-heal is committed: HEAD advanced and its `.gitattributes`
        // blob carries the binding beside the unrelated line.
        let after = repo.head_sha();
        assert_ne!(before, after, "the self-heal commit must advance HEAD");
        let checkout = git2_repo(&repo);
        let head_tree = checkout.head().unwrap().peel_to_tree().unwrap();
        let entry = head_tree
            .get_path(Path::new(".gitattributes"))
            .expect("HEAD must contain .gitattributes");
        let blob = checkout.find_blob(entry.id()).unwrap();
        let head_attrs = std::str::from_utf8(blob.content()).unwrap();
        assert!(
            head_attrs.lines().any(|l| l.trim() == BINDING),
            "the binding must be committed to HEAD: {head_attrs}"
        );
        assert!(
            head_attrs.lines().any(|l| l.trim() == UNRELATED_ATTRIBUTE),
            "the unrelated line must survive the self-heal: {head_attrs}"
        );

        // The repo-local driver command is registered.
        assert_eq!(
            checkout
                .config()
                .unwrap()
                .get_string("merge.apg-durable-node.driver")
                .unwrap(),
            COMMAND
        );

        // The self-heal was committed, not left uncommitted: the tree is clean.
        assert!(
            repo.is_clean(),
            "apg project start must leave the main checkout clean"
        );

        remove(&repo);
    }
}
