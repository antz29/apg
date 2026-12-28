//! Phase-02 task-7 (e2e): the `apg/config.json` `ignore` list — gitignore
//! patterns matched against repository-relative paths — across the code, the
//! bundled structural and the bundled agent streams, on a plain `apg scan` and
//! on the main rebuild `apg project merge` runs.
//!
//! Every scenario builds its own scratch `/tmp` git repo and drives the
//! CANDIDATE binary with the REAL `gofrontend`, `structfrontend` and
//! `agentfrontend` (all three must be staged — `cargo build` does it): never
//! the apg repo. Every test is `#[ignore]`d and runs through `cargo test-e2e`.

mod common;

use std::path::Path;

use apg::testutil::fixture_db_config;
use common::{ApgCommand, Repo, issue_plan_stamps, wt_commit_paths};

/// The shared Go module line: one module, no dependencies, so no network.
const GO_MOD: &str = "module scratch\n\ngo 1.21\n";

/// `apg/config.json` with an `ignore` list (and no `types`, so every file is
/// the `src` default). The version field is the binary's own — the R10 layout
/// gate refuses a mismatch.
fn ignore_config(ignore: &[&str]) -> String {
    let entries: Vec<String> = ignore.iter().map(|p| format!("\"{p}\"")).collect();
    format!(
        "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"ignore\": [{}],\n  \"version\": \"{}\"\n}}\n",
        entries.join(", "),
        env!("CARGO_PKG_VERSION"),
    )
}

/// The (a)/(b)/(d) fixture: a kept Go package (`main.go`, `keep/`), a kept
/// prefix sibling of the ignored directory (`skipdir2/`), a kept YAML file, a
/// kept Markdown file, a kept agent definition, and the ignored material — the
/// `skipdir/` directory (Go, YAML and Markdown) and the `hidden.md` agent
/// definition. Every ignored extension also appears in a kept file, so the
/// ignore list never changes which frontends are selected.
fn ignore_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        ("go.mod", GO_MOD),
        (
            "main.go",
            "package main\n\n// Kept is the kept sibling declaration.\nfunc Kept() int { return 1 }\n\ntype Keep struct{}\n",
        ),
        ("keep/keep.go", "package keep\n\nfunc Also() {}\n"),
        (
            "skipdir/skip.go",
            "package skipdir\n\ntype Hidden struct{}\n\nfunc HiddenFunc() {}\n",
        ),
        (
            "skipdir2/keep.go",
            "package skipdir2\n\nfunc PrefixSibling() {}\n",
        ),
        ("keep.yaml", "kept: true\n"),
        ("skipdir/skip.yaml", "hidden: true\n"),
        ("README.md", "# Kept\n\nA kept Markdown document.\n"),
        (
            "skipdir/skip.md",
            "# Hidden\n\nA hidden Markdown document.\n",
        ),
        (
            ".opencode/agents/keep-agent.md",
            "# Keep agent\n\nA kept definition.\n",
        ),
        (
            ".opencode/agents/hidden.md",
            "# Hidden agent\n\nA hidden definition.\n",
        ),
    ]
}

/// [`ignore_fixture`] with the ignored paths physically deleted (the ignore
/// list stays identical, so it is inert there — the two trees differ only by
/// the ignored files).
fn deletion_fixture() -> Vec<(&'static str, &'static str)> {
    ignore_fixture()
        .into_iter()
        .filter(|(rel, _)| !rel.starts_with("skipdir/") && *rel != ".opencode/agents/hidden.md")
        .collect()
}

/// Writes `files` and the `apg/config.json` carrying `ignore` into a fresh
/// scratch repo and commits them on `main`.
fn scratch(tag: &str, files: &[(&str, &str)], ignore: &[&str]) -> Repo {
    let repo = Repo::new(tag);
    for (rel, text) in files {
        repo.write(rel, text);
    }
    repo.write("apg/config.json", &ignore_config(ignore));
    repo.commit_all("ignore fixture");
    repo
}

/// Runs `apg scan .` with `args` in `dir`; returns the captured output.
fn scan(dir: &Path, args: &[&str]) -> std::process::Output {
    let mut full = vec!["scan", "."];
    full.extend_from_slice(args);
    ApgCommand::new(&full).cwd(dir).output()
}

/// Asserts `out` succeeded, quoting both streams on failure.
fn assert_ok(out: &std::process::Output, what: &str) {
    assert!(
        out.status.success(),
        "{what}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Seeds the backlog item whose id is the project name as a committed tracked
/// file (the `ignore` fixture has no `apg init`): start's backlog-layout
/// self-heal then untracks/ignores it, so the claim adds no extra commit.
fn seed_start_item(repo: &Repo, id: &str) {
    // The item's `kind: feature` must resolve against a definition committed on
    // main (the merge kind gate), so seed the defaults into this same commit.
    apg::backlog::types::seed_default_types(&repo.root).unwrap();
    let backlog = repo.apg_root().join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\nkind: feature\n---\n{id} body\n"),
    )
    .unwrap();
    repo.commit_all(&format!("seed backlog item {id}"));
}

/// Runs `query` against `dir`'s `apg/.trans/db.lbug` (read-only, fixture-sized)/// and returns every row's cells as strings.
fn query_rows(dir: &Path, query: &str) -> Vec<Vec<String>> {
    let db_path = dir.join("apg/.trans/db.lbug");
    let db = lbug::Database::new(&db_path, fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
    rows
}

/// The first column of every row `query` yields.
fn column(dir: &Path, query: &str) -> Vec<String> {
    query_rows(dir, query)
        .into_iter()
        .map(|row| row.into_iter().next().unwrap_or_default())
        .collect()
}

/// Every code node and edge as one sorted line set — the whole graph, so an
/// equality assertion covers nodes AND edges (`Contains`, `Calls`, `Uses`,
/// `UnresolvedCall`, `UnresolvedUse`).
fn graph_dump(dir: &Path) -> Vec<String> {
    let db_path = dir.join("apg/.trans/db.lbug");
    let db = lbug::Database::new(&db_path, fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let mut lines = Vec::new();
    for (tag, query) in [
        ("Module", "MATCH (n:Module) RETURN n.fqn"),
        (
            "File",
            "MATCH (n:File) RETURN n.fqn, n.start_line, n.end_line, n.code_type",
        ),
        (
            "Struct",
            "MATCH (n:Struct) RETURN n.fqn, n.path, n.start_line, n.end_line, n.code_type",
        ),
        (
            "Function",
            "MATCH (n:Function) RETURN n.fqn, n.path, n.start_line, n.end_line, n.code_type",
        ),
        (
            "Agent",
            "MATCH (n:Agent) RETURN n.fqn, n.path, n.start_line, n.end_line, n.code_type",
        ),
        (
            "UnresolvedTarget",
            "MATCH (n:UnresolvedTarget) RETURN n.fqn, n.category",
        ),
        ("Language", "MATCH (n:Language) RETURN n.fqn"),
        ("Contains", "MATCH (x)-[:Contains]->(y) RETURN x.fqn, y.fqn"),
        ("Calls", "MATCH (x)-[:Calls]->(y) RETURN x.fqn, y.fqn"),
        (
            "Uses",
            "MATCH (x)-[r:Uses]->(y) RETURN x.fqn, y.fqn, r.properties",
        ),
        (
            "UnresolvedCall",
            "MATCH (x)-[r:UnresolvedCall]->(y) RETURN x.fqn, y.fqn, r.target_type",
        ),
        (
            "UnresolvedUse",
            "MATCH (x)-[:UnresolvedUse]->(y) RETURN x.fqn, y.fqn",
        ),
    ] {
        let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
        for row in rows {
            lines.push(format!("{tag}\t{}", row.join("\t")));
        }
    }
    lines.sort();
    lines
}

/// Asserts no value equals `needle`.
fn expect_absent(values: &[String], needle: &str, what: &str) {
    assert!(
        !values.iter().any(|v| v == needle),
        "{what}: `{needle}` must be absent, got {values:#?}"
    );
}

/// Asserts no value equals `needle` in a `(fqn, path)` result set's column
/// `index`.
fn expect_absent_at(rows: &[Vec<String>], index: usize, needle: &str, what: &str) {
    assert!(
        !rows
            .iter()
            .any(|row| row.get(index).is_some_and(|v| v == needle)),
        "{what}: `{needle}` must be absent, got {rows:#?}"
    );
}

/// Asserts no `(fqn, path)` row has a path starting with `prefix`.
fn expect_no_path(rows: &[Vec<String>], prefix: &str, what: &str) {
    assert!(
        !rows
            .iter()
            .any(|row| row.get(1).is_some_and(|p| p.starts_with(prefix))),
        "{what}: no unit may live under `{prefix}`, got {rows:#?}"
    );
}

mod e2e {
    use super::*;

    /// (a) Git-tracked paths matched by an `ignore` directory pattern
    /// (`skipdir/`) and a file pattern (`hidden.md`) contribute ZERO File,
    /// Module, Struct, Function and Agent nodes on the code, structural and
    /// agent streams — module scaffolding included — while every kept sibling
    /// (the prefix sibling `skipdir2/` and the kept agent definition) survives.
    /// A directory pattern matching the WHOLE agent tree (`.opencode/agents/`)
    /// likewise leaves zero Module, File and Agent nodes for it, including no
    /// empty path-less `agent..opencode/agents` module.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo, spawned apg/gofrontend/structfrontend/agentfrontend, db.lbug); run via cargo test-e2e"]
    fn ignored_tracked_paths_contribute_zero_nodes_and_kept_siblings_survive() {
        let repo = scratch("ignore-zero", &ignore_fixture(), &["skipdir/", "hidden.md"]);
        let out = scan(&repo.root, &[]);
        assert_ok(&out, "scan");
        let root = &repo.root;

        let files = column(root, "MATCH (f:File) RETURN f.fqn");
        let modules = column(root, "MATCH (m:Module) RETURN m.fqn");
        let structs = query_rows(root, "MATCH (s:Struct) RETURN s.fqn, s.path ORDER BY s.fqn");
        let functions = query_rows(
            root,
            "MATCH (f:Function) RETURN f.fqn, f.path ORDER BY f.fqn",
        );
        let agents = query_rows(root, "MATCH (a:Agent) RETURN a.fqn, a.path ORDER BY a.fqn");

        // The ignored directory drops every record beneath it on every stream.
        assert!(
            !files.iter().any(|f| f.starts_with("skipdir/")),
            "no File may live under the ignored directory: {files:#?}"
        );
        expect_no_path(&structs, "skipdir/", "code/structural Struct");
        expect_no_path(&functions, "skipdir/", "code/structural Function");
        expect_absent(&modules, "go.scratch/skipdir", "Go module scaffolding");
        assert!(
            !modules
                .iter()
                .any(|m| m.starts_with("yaml.skipdir") || m.starts_with("md.skipdir")),
            "no structural module scaffolding for the ignored directory: {modules:#?}"
        );

        // The ignored agent definition drops its File and its Agent node (its
        // module survives because a kept definition shares it).
        expect_absent(&files, ".opencode/agents/hidden.md", "agent File");
        expect_absent_at(&agents, 0, "agent.hidden", "Agent node");
        assert!(
            !agents.iter().any(|row| row
                .get(1)
                .is_some_and(|p| p == ".opencode/agents/hidden.md")),
            "no Agent may be located at the ignored definition: {agents:#?}"
        );

        // The gone declarations are the ignored ones only: nothing kept was
        // over-excluded (the prefix sibling `skipdir2/` proves the trailing-`/`
        // directory pattern cannot match a longer name).
        for file in [
            "main.go",
            "keep/keep.go",
            "skipdir2/keep.go",
            "keep.yaml",
            "README.md",
            ".opencode/agents/keep-agent.md",
        ] {
            assert!(
                files.iter().any(|f| f == file),
                "kept File `{file}` must survive: {files:#?}"
            );
        }
        for module in [
            "go.scratch",
            "go.scratch/keep",
            "go.scratch/skipdir2",
            "yaml.",
            "md.",
            "agent..opencode/agents",
        ] {
            assert!(
                modules.iter().any(|m| m == module),
                "kept Module `{module}` must survive: {modules:#?}"
            );
        }
        let has_named = |rows: &[Vec<String>], fqn: &str| {
            rows.iter().any(|row| row.first().is_some_and(|v| v == fqn))
        };
        assert!(
            has_named(&functions, "go.scratch.Kept"),
            "kept Go Function must survive: {functions:#?}"
        );
        assert!(
            has_named(&structs, "go.scratch.Keep"),
            "kept Go Struct must survive: {structs:#?}"
        );
        assert!(
            has_named(&agents, "agent.keep-agent"),
            "kept Agent must survive: {agents:#?}"
        );

        // A directory pattern matching the WHOLE agent tree leaves ZERO Module,
        // File and Agent nodes for it — the path-less `agent..opencode/agents`
        // module identity drops too, so no empty module scaffolding survives —
        // while the rest of the tree scans normally.
        let tree_repo = scratch(
            "ignore-agent-tree",
            &ignore_fixture(),
            &[".opencode/agents/"],
        );
        assert_ok(&scan(&tree_repo.root, &[]), "agent-tree scan");
        let tree_root = &tree_repo.root;
        let tree_files = column(tree_root, "MATCH (f:File) RETURN f.fqn");
        let tree_modules = column(tree_root, "MATCH (m:Module) RETURN m.fqn");
        let tree_agents = query_rows(tree_root, "MATCH (a:Agent) RETURN a.fqn, a.path");

        assert!(
            tree_agents.is_empty(),
            "a whole-agent-tree ignore must yield ZERO Agent nodes: {tree_agents:#?}"
        );
        assert!(
            !tree_files
                .iter()
                .any(|f| f.starts_with(".opencode/agents/")),
            "no File may live under the ignored agent tree: {tree_files:#?}"
        );
        assert!(
            !tree_modules.iter().any(|m| m == "agent..opencode/agents"),
            "the ignored agent tree must leave no empty `agent..opencode/agents` module: \
             {tree_modules:#?}"
        );
        assert!(
            !tree_modules
                .iter()
                .any(|m| m.starts_with("agent..opencode/agents/")),
            "no agent module may live under the ignored tree: {tree_modules:#?}"
        );
        // Everything outside the agent tree is untouched.
        assert!(
            tree_files.iter().any(|f| f == "main.go")
                && tree_files.iter().any(|f| f == "keep/keep.go"),
            "kept files outside the agent tree must survive: {tree_files:#?}"
        );
        assert!(
            tree_modules.iter().any(|m| m == "go.scratch"),
            "the kept Go module must survive: {tree_modules:#?}"
        );

        common::remove(&tree_repo);
        common::remove(&repo);
    }

    /// (b) An ignore scan emits exactly the nodes and edges of a scan of the
    /// SAME tree with the matched paths physically deleted
    /// (`config-ignore-scan-equals-deletion-scan`).
    #[test]
    #[ignore = "e2e tier: real I/O (two scratch /tmp repos, spawned apg/gofrontend/structfrontend/agentfrontend, db.lbug); run via cargo test-e2e"]
    fn ignore_scan_equals_a_scan_of_the_deleted_tree() {
        let ignored = scratch(
            "ignore-equals",
            &ignore_fixture(),
            &["skipdir/", "hidden.md"],
        );
        let deleted = scratch(
            "delete-equals",
            &deletion_fixture(),
            &["skipdir/", "hidden.md"],
        );
        assert_ok(&scan(&ignored.root, &[]), "ignore scan");
        assert_ok(&scan(&deleted.root, &[]), "deletion scan");

        let from_ignore = graph_dump(&ignored.root);
        let from_deletion = graph_dump(&deleted.root);
        assert_eq!(
            from_ignore, from_deletion,
            "an ignore scan must emit the same nodes and edges as a scan of the \
             same tree with the matched paths physically deleted"
        );
        // The comparison is only meaningful when the ignored material really
        // was present (and dropped) on the ignore side.
        assert!(
            ignored.root.join("skipdir/skip.go").is_file()
                && ignored.root.join(".opencode/agents/hidden.md").is_file(),
            "the ignored fixture must carry the matched paths on disk"
        );
        assert!(
            from_ignore.iter().all(|l| !l.contains("skipdir/")),
            "the ignore scan keeps no node or edge for the ignored directory: {from_ignore:#?}"
        );

        common::remove(&ignored);
        common::remove(&deleted);
    }

    /// (c) `ignore` removes only its own target: the ignored directory's files
    /// and module scaffolding are gone, while every kept sibling (including the
    /// `ignored2/` prefix sibling) survives. `ignore` no longer composes with
    /// the retired `--exclude-path` or the positional blacklist.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo, spawned apg/gofrontend/structfrontend, db.lbug); run via cargo test-e2e"]
    fn ignore_removes_only_its_own_target() {
        let config = format!(
            "{{\n  \"ignore\": [\"ignored/\"],\n  \"version\": \"{}\"\n}}\n",
            env!("CARGO_PKG_VERSION"),
        );
        let repo = Repo::new("ignore-compose");
        for (rel, text) in [
            ("go.mod", GO_MOD),
            ("main.go", "package main\n\nfunc Kept() int { return 1 }\n"),
            ("keep/keep.go", "package keep\n\nfunc Also() {}\n"),
            (
                "ignored/ignored.go",
                "package ignored\n\nfunc Ignored() {}\n",
            ),
            (
                "ignored2/keep.go",
                "package ignored2\n\nfunc PrefixSibling() {}\n",
            ),
            ("svc/kept.yaml", "kept: true\n"),
            ("README.md", "# Kept\n\nbody\n"),
        ] {
            repo.write(rel, text);
        }
        repo.write("apg/config.json", &config);
        repo.commit_all("ignore fixture");
        let root = &repo.root;

        let out = scan(root, &[]);
        assert_ok(&out, "ignore scan");

        let files = column(root, "MATCH (f:File) RETURN f.fqn");
        let modules = column(root, "MATCH (m:Module) RETURN m.fqn");
        let functions = query_rows(root, "MATCH (f:Function) RETURN f.fqn, f.path");

        // The config `ignore` target is gone.
        assert!(
            !files.iter().any(|f| f.starts_with("ignored/")),
            "the config ignore target must be gone: {files:#?}"
        );
        expect_absent(&modules, "go.scratch/ignored", "ignored Go module");

        // Kept siblings survive.
        for file in [
            "main.go",
            "keep/keep.go",
            "ignored2/keep.go",
            "svc/kept.yaml",
            "README.md",
        ] {
            assert!(
                files.iter().any(|f| f == file),
                "kept File `{file}` must survive: {files:#?}"
            );
        }
        for module in ["go.scratch", "go.scratch/ignored2", "yaml.svc"] {
            assert!(
                modules.iter().any(|m| m == module),
                "kept Module `{module}` must survive: {modules:#?}"
            );
        }
        assert!(
            functions
                .iter()
                .any(|row| row.first().is_some_and(|v| v == "go.scratch.Kept")),
            "kept Go Function must survive: {functions:#?}"
        );

        common::remove(&repo);
    }

    /// (d) The main rebuild after `apg project merge` honours the committed
    /// `ignore` patterns exactly as a plain `apg scan` of the same tree: an
    /// ignored path's content that arrives ONLY through the merged branch
    /// contributes zero nodes on main, and a forced plain scan of main's merged
    /// tree reproduces the rebuilt graph byte for byte.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/worktree/merge/rebuild, spawned apg/gofrontend/structfrontend/agentfrontend, db.lbug); run via cargo test-e2e"]
    fn merge_rebuild_honours_the_committed_ignore_patterns() {
        let repo = scratch(
            "ignore-merge",
            &ignore_fixture(),
            &["skipdir/", "hidden*.md"],
        );
        let root = &repo.root;
        // The item and its `kind: feature` definition must be committed before
        // the scan, so main is clean and fresh for `project start`.
        seed_start_item(&repo, "demo");
        assert_ok(&scan(root, &[]), "main scan");

        let start = ApgCommand::new(&["project", "start", "demo"])
            .cwd(root)
            .output();
        assert_ok(&start, "project start");
        let wt = repo.project_worktree_dir("demo");

        // The branch adds a kept sibling AND new files under the ignored
        // directory and the ignored agent definition — content that reaches
        // main only through the merge.
        std::fs::create_dir_all(wt.join("skipdir")).unwrap();
        std::fs::write(
            wt.join("skipdir/more.go"),
            "package skipdir\n\nfunc Merged() {}\n",
        )
        .unwrap();
        std::fs::write(wt.join("skipdir/more.yaml"), "added_by_merge: true\n").unwrap();
        std::fs::write(
            wt.join(".opencode/agents/hidden2.md"),
            "# Hidden merged agent\n\nA hidden merged definition.\n",
        )
        .unwrap();
        std::fs::create_dir_all(wt.join("added")).unwrap();
        std::fs::write(
            wt.join("added/added.go"),
            "package added\n\nfunc Added() {}\n",
        )
        .unwrap();
        let branch_tip = wt_commit_paths(
            &wt,
            &["skipdir", ".opencode/agents/hidden2.md", "added"],
            "branch edit",
        );

        // The branch graph must be fresh for verify.
        assert_ok(&scan(&wt, &[]), "branch scan");

        // The plan is incidental to this scenario's subject — the merge rebuild
        // honouring the ignore list — but phase 1's first task must `--implements`
        // a solution Component, and merge strength then demands the whole spine:
        // a Requirement rooted in a Stakeholder and driven by a Service, that
        // Service owned by a leaf Group, realised by the Component, which carries
        // exactly one Role and claims real scanned code. The base carries no
        // `apg/layers/**`, so `global_delta_touched` is fail-safe true and each
        // spine write is gated on a predecessor the previous write staled; the
        // shared fixture seam is re-issued immediately ahead of every gated write.
        let wt_apg = wt.join("apg");
        let gated = |args: &[&str]| {
            issue_plan_stamps(&wt_apg, "demo").unwrap();
            // `--durable` waits for the node file's durable step, so the plan
            // task add below reads the spine off disk rather than racing it.
            let mut full: Vec<&str> = args.to_vec();
            full.push("--durable");
            assert_ok(
                &ApgCommand::new(&full).cwd(&wt).output(),
                &format!("{args:?}"),
            );
        };
        gated(&["node", "add", "requirements", "stakeholder", "holder"]);
        gated(&["node", "add", "requirements", "requirement", "req"]);
        gated(&["node", "add", "domain", "group", "leaf"]);
        gated(&["node", "add", "domain", "service", "svc"]);
        gated(&[
            "node",
            "add",
            "solution",
            "role",
            "rl",
            "--property",
            "applies-to=component",
        ]);
        gated(&["node", "add", "solution", "component", "cmp"]);
        gated(&[
            "edge",
            "add",
            "requires",
            "requirements.stakeholder.holder",
            "requirements.requirement.req",
        ]);
        gated(&[
            "edge",
            "add",
            "contains",
            "domain.group.leaf",
            "domain.service.svc",
        ]);
        gated(&[
            "edge",
            "add",
            "driven-by",
            "domain.service.svc",
            "requirements.requirement.req",
        ]);
        gated(&[
            "edge",
            "add",
            "realises",
            "solution.component.cmp",
            "domain.service.svc",
        ]);
        gated(&[
            "edge",
            "add",
            "is-role",
            "solution.component.cmp",
            "solution.role.rl",
        ]);
        gated(&[
            "edge",
            "add",
            "implemented-by",
            "solution.component.cmp",
            "go.scratch.Kept",
        ]);

        // The plan is implicit: one phase is the store's first write (it creates
        // the store). The phase-add boundary demands a current `review:solution`
        // plus `review:global` (the fail-safe-true delta), so the seam is issued
        // immediately ahead of it.
        issue_plan_stamps(&wt_apg, "demo").unwrap();
        let plan = ApgCommand::new(&[
            "plan",
            "phase",
            "add",
            "demo",
            "1",
            "--title",
            "P",
            "--deliverable",
            "D",
        ])
        .cwd(&wt)
        .output();
        assert_ok(&plan, "plan add phase");

        // `review:plan-skeleton` exists only once `phase-1.jsonl` is on disk, so
        // the seam is issued again before the first task add. The task's
        // `modifies` touches the code the Component claims, so the merge-base
        // delta's added `implemented-by` claim is covered by a plan task.
        issue_plan_stamps(&wt_apg, "demo").unwrap();
        let task = ApgCommand::new(&[
            "plan",
            "task",
            "add",
            "demo",
            "1",
            "1",
            "--title",
            "T",
            "--assigned-to",
            "agent.keep-agent",
            "--implements",
            "solution.component.cmp",
            "--function-modify",
            "go.scratch.Kept",
        ])
        .cwd(&wt)
        .output();
        assert_ok(&task, "plan add task");

        // The implementation-phase arm refuses a phase that declares no task and
        // one holding a `planned` member, so the task above is cancelled before
        // the stamp. `planned → started` would cross phase 4's first-start gate,
        // which demands a current `review:plan-holistic`; `planned → cancelled`
        // takes no predecessor and writes `progress.jsonl` alone, which the plan
        // names' composed read excludes.
        let cancel = ApgCommand::new(&[
            "plan",
            "task",
            "status",
            "demo",
            "demo/plan.phase-01.task-1",
            "cancelled",
        ])
        .cwd(&wt)
        .output();
        assert_ok(&cancel, "plan cancel task");

        // Phase 1's `review:implementation-phase-1` stamp is the phase-review
        // evidence the retired `apg plan review` recorded, issued here as the
        // implementation-phase reviewer the gate's derived phase verdict folds.
        let stamp = ApgCommand::new(&["plan", "stamp", "demo", "review:implementation-phase-1"])
            .cwd(&wt)
            .env("APG_CALLER_AGENT", "agent.implementation-phase-reviewer")
            .output();
        assert_ok(&stamp, "implementation-phase stamp");

        // The stamp is one of the four conditions the branch graph's authored
        // identity folds (`PlanPhase.completion` derives over the phase's
        // non-empty task set, every task `done` or `cancelled`, this valid
        // `review:implementation-phase-<n>` stamp and zero open Feedback), and
        // no plan write follows here to re-project that cell, so the branch
        // graph is rescanned once before verify reads it.
        assert_ok(&scan(&wt, &[]), "branch rescan after the stamp");

        // The verify half of `project merge` requires the aggregate stamp set
        // the gate derives from this plan; the shared fixture helper issues
        // every required name in the worktree's own apg root. It runs again here
        // because the task add's `tasks-1.jsonl` bytes are part of what the plan
        // names fold.
        issue_plan_stamps(&wt_apg, "demo").unwrap();

        // Capture the default branch's pre-merge tip and the branch's tree
        // before the merge removes the worktree.
        let pre_merge = repo.head_sha();
        let branch_tree = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .tree_id();

        let merge = ApgCommand::new(&["project", "merge", "demo"])
            .cwd(root)
            .output();
        assert_ok(&merge, "project merge");

        // The merge landed as exactly one squashed commit on main: a new commit
        // (never the branch tip) with a single parent — main's pre-merge tip —
        // carrying the merged (branch) tree plus the one rendered change-set log
        // the merge stages into that same commit.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let landed = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            landed.id().to_string(),
            pre_merge,
            "main must advance one commit beyond its pre-merge tip"
        );
        assert_ne!(
            landed.id().to_string(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            landed.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            landed.parent(0).unwrap().id().to_string(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );
        // The stamps this scenario issues leave the branch worktree's stamp log
        // non-empty, so the merge stages its rendered form at
        // `apg/logs/demo.log` beside the branch tree — the one added path.
        let landing = main_repo
            .diff_tree_to_tree(
                Some(&main_repo.find_tree(branch_tree).unwrap()),
                Some(&landed.tree().unwrap()),
                None,
            )
            .unwrap();
        let deltas: Vec<(git2::Delta, String)> = landing
            .deltas()
            .map(|d| {
                (
                    d.status(),
                    d.new_file().path().unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            deltas,
            vec![(git2::Delta::Added, "apg/logs/demo.log".to_string())],
            "the landed tree must equal the merged (branch) tree plus the staged change-set log"
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree must be removed"
        );
        // The ignored content IS on main's disk (tracked), so the rebuild had
        // to drop it rather than never see it.
        for rel in [
            "skipdir/more.go",
            "skipdir/more.yaml",
            ".opencode/agents/hidden2.md",
        ] {
            assert!(
                root.join(rel).is_file(),
                "the merged ignored path `{rel}` must exist on main"
            );
        }

        let rebuilt = graph_dump(root);
        assert!(
            rebuilt.iter().all(|l| !l.contains("skipdir/")),
            "the merge rebuild drops every node and edge under the ignored directory: {rebuilt:#?}"
        );
        assert!(
            rebuilt
                .iter()
                .all(|l| !l.contains(".opencode/agents/hidden2.md") && !l.contains("agent.hidden2")),
            "the merge rebuild drops the ignored agent definition and its Agent node: {rebuilt:#?}"
        );
        // The kept branch addition landed.
        assert!(
            rebuilt
                .iter()
                .any(|l| l.starts_with("File\tadded/added.go\t")),
            "the kept branch addition must be in main's rebuilt graph: {rebuilt:#?}"
        );
        assert!(
            rebuilt
                .iter()
                .any(|l| l.starts_with("Module\tgo.scratch/added")),
            "the kept branch addition's module must be in main's rebuilt graph: {rebuilt:#?}"
        );

        // A plain scan of the same tree reproduces the rebuilt graph exactly.
        assert_ok(&scan(root, &["--force"]), "plain forced scan");
        assert_eq!(
            rebuilt,
            graph_dump(root),
            "the merge rebuild must equal a plain `apg scan` of the same tree"
        );

        common::remove(&repo);
    }
}
