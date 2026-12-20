mod common;

use apg::backlog::{
    self, BacklogIndex, BacklogItem, BacklogLock, BacklogReason, BacklogState, BlockedReason,
    DoingStatus, LintFinding, index_path, lint_from_disk, load_dir, move_item, open_fresh, ordered,
    unfinished_depends_on,
};
use apg::layers::{self, InEdge, NodeFile, OutEdge};
use apg::project_cmd::project_start_at;
use apg::registry;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, ApgCommand, Repo};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

// ---------------------------------------------------------------------------
// Shared e2e helpers (file scope, outside the tier, as the layout requires):
// each does real filesystem I/O, so only the `e2e` tier calls it.
// ---------------------------------------------------------------------------

/// A scratch fixture repo with the default `apg/types/` definitions seeded:
/// `apg backlog add` requires a `--kind` that resolves against them.
fn cli_repo(tag: &str) -> Repo {
    let repo = Repo::new(tag);
    backlog::types::seed_default_types(&repo.root).unwrap();
    repo
}

/// A scratch fixture repo whose `apg/backlog/` directory exists and is empty.
fn scratch_backlog(tag: &str) -> (Repo, PathBuf) {
    let repo = cli_repo(tag);
    let dir = repo.apg_root().join("backlog");
    std::fs::create_dir_all(&dir).unwrap();
    (repo, dir)
}

/// Writes one `apg/backlog/<id>.md` item file.
fn write_item(dir: &Path, id: &str, content: &str) {
    std::fs::write(dir.join(format!("{id}.md")), content).unwrap();
}

/// A minimal backlog item for the ordering fixtures; `write_backlog_item`
/// renders it to its canonical file.
fn fixture_item(id: &str, state: BacklogState, rank: i64) -> BacklogItem {
    BacklogItem {
        id: id.to_string(),
        state,
        rank,
        body: format!("{id} body"),
        reason: None,
        depends_on: Vec::new(),
        kind: None,
        ..Default::default()
    }
}

/// Renders `item` and writes exactly its own `apg/backlog/<id>.md` file.
fn write_backlog_item(dir: &Path, item: &BacklogItem) {
    write_item(dir, &item.id, &item.render());
}

/// Writes `id` as a `doing` item directly: `apg project start`'s claim is the
/// only CLI path into `doing`, so a hand-edited (or pulled) queue is what the
/// `doing` fixtures model.
fn write_doing_item(dir: &Path, id: &str, rank: i64) {
    write_item(
        dir,
        id,
        &format!("---\nstate: doing\nrank: {rank}\n---\n{id} body\n"),
    );
}

/// Every `*.md` file directly in `dir`, keyed by file name, for byte-identical
/// before/after comparison.
fn snapshot(dir: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            files.insert(name, std::fs::read_to_string(&path).unwrap());
        }
    }
    files
}

/// The board the `*.md` item files define, in queue position: exactly what a
/// fresh index must serve. The files stay the source of truth.
fn item_file_board(dir: &Path) -> Vec<BacklogItem> {
    ordered(&load_dir(dir).unwrap())
        .into_iter()
        .cloned()
        .collect()
}

/// Writes a small six-item board spanning all five queue states with distinct
/// ranks, returning the item-file board it defines.
fn seed_board(dir: &Path) -> Vec<BacklogItem> {
    for item in [
        fixture_item("later-a", BacklogState::Later, 10),
        fixture_item("later-b", BacklogState::Later, 20),
        fixture_item("next-a", BacklogState::Next, 10),
        fixture_item("now-a", BacklogState::Now, 10),
        fixture_item("doing-a", BacklogState::Doing, 10),
        fixture_item("done-a", BacklogState::Done, 10),
    ] {
        write_backlog_item(dir, &item);
    }
    item_file_board(dir)
}

/// Writes `ids` as real backlog item files under `dir`, all in `next`.
fn write_items(dir: &Path, ids: &[&str]) {
    for (i, id) in ids.iter().enumerate() {
        write_backlog_item(
            dir,
            &fixture_item(id, BacklogState::Next, ((i + 1) as i64) * 10),
        );
    }
}

/// A backlog item carrying an optional completion reason and a defined
/// `feature` kind, for the lint fixtures. `write_backlog_item` renders it to
/// its real file.
fn lint_item(
    id: &str,
    state: BacklogState,
    rank: i64,
    reason: Option<BacklogReason>,
) -> BacklogItem {
    BacklogItem {
        id: id.to_string(),
        state,
        rank,
        body: format!("{id} body"),
        reason,
        depends_on: Vec::new(),
        kind: Some("feature".into()),
        ..Default::default()
    }
}

/// Seeds the main checkout's live project registry with `names`, each at its
/// own distinct worktree path so every row is accepted — the real redb store
/// `lint_from_disk` reads.
fn seed_live_projects(repo: &Repo, names: &[&str]) {
    let registry = registry::Registry::open(&registry::registry_path(&repo.root)).unwrap();
    for name in names {
        registry
            .put(&registry::RegistryEntry::new(
                *name,
                repo.root.join(format!(".worktrees/{name}")),
            ))
            .unwrap();
    }
}

/// An isolated `$HOME` for a spawned `apg init`, pre-seeded with a plugin stub
/// so the suite install never shells out to `bun install`. Removed by the
/// caller.
fn init_home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("apg-init-home-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    home
}

/// Runs `apg init .` in the fixture's main checkout with the isolated `$HOME`,
/// failing loudly on a non-zero exit.
fn run_init(repo: &Repo, home: &Path) {
    run_apg_in_home(repo, home, "init");
}

/// Runs `apg upgrade .` in the fixture's main checkout with the isolated
/// `$HOME`, failing loudly on a non-zero exit.
fn run_upgrade(repo: &Repo, home: &Path) {
    run_apg_in_home(repo, home, "upgrade");
}

/// Runs `apg <verb> .` in the fixture's main checkout with the isolated
/// `$HOME`, failing loudly on a non-zero exit.
fn run_apg_in_home(repo: &Repo, home: &Path, verb: &str) {
    let out = ApgCommand::new(&[verb, "."])
        .cwd(&repo.root)
        .env("HOME", home.to_str().unwrap())
        .output();
    assert!(
        out.status.success(),
        "apg {verb}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The committed `apg/config.json` as JSON.
fn config_json(repo: &Repo) -> serde_json::Value {
    let text = std::fs::read_to_string(repo.root.join("apg/config.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Strips the fixture `Repo::new` scaffold's `apg/config.json` and commits the
/// removal, leaving a config-less partial `apg/` — the fresh target the
/// fresh-only `apg init` sets up (it heals the partial layout rather than
/// refusing an existing config).
fn strip_fixture_config(repo: &Repo) {
    std::fs::remove_file(repo.root.join("apg/config.json")).unwrap();
    repo.commit_all("strip the fixture layout config for a fresh init");
}

/// Rewrites `apg/config.json`'s `durable` flag in place, preserving every other
/// field. `apg project start`'s self-heal applies the mode; this only stages the
/// user's committed choice (start commits the healed layout itself).
fn set_durable(repo: &Repo, durable: bool) {
    let path = repo.root.join("apg/config.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["durable"] = serde_json::Value::Bool(durable);
    let mut out = serde_json::to_string_pretty(&value).unwrap();
    out.push('\n');
    std::fs::write(&path, out).unwrap();
}

/// Whether `.gitignore` carries the whole-directory `apg/backlog/` entry.
fn gitignore_ignores_backlog(repo: &Repo) -> bool {
    let text = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap_or_default();
    text.lines()
        .any(|line| line.trim().trim_end_matches('/') == "apg/backlog")
}

/// Every `apg/backlog/` path recorded in the git index — the `git ls-files`
/// view: staged or committed, exactly the whole-directory tracking the scaffold
/// switches in one step. Sorted so a whole-set comparison is stable.
fn tracked_backlog(repo: &Repo) -> Vec<String> {
    let git = testutil::git2_repo(repo);
    let index = git.index().unwrap();
    let mut tracked: Vec<String> = index
        .iter()
        .map(|entry| String::from_utf8_lossy(&entry.path).into_owned())
        .filter(|path| path == "apg/backlog" || path.starts_with("apg/backlog/"))
        .collect();
    tracked.sort();
    tracked
}

/// The index paths the item `ids` render to, sorted.
fn expected_backlog_paths(ids: &[&str]) -> Vec<String> {
    let mut paths: Vec<String> = ids
        .iter()
        .map(|id| format!("apg/backlog/{id}.md"))
        .collect();
    paths.sort();
    paths
}

/// Runs a read-only Cypher through the candidate `apg query --json` in `repo`
/// and returns the sorted `f.fqn` column — the graph a real `apg scan` built.
fn query_file_fqns(repo: &Repo, cypher: &str) -> Vec<String> {
    let out = ApgCommand::new(&["query", "--json", cypher])
        .cwd(&repo.root)
        .output();
    assert!(
        out.status.success(),
        "query `{cypher}`: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).expect("json rows");
    let mut fqns: Vec<String> = rows
        .iter()
        .map(|r| r["f.fqn"].as_str().unwrap_or_default().to_string())
        .collect();
    fqns.sort();
    fqns
}

/// Runs `apg backlog <args>` in `repo`'s main checkout and returns the captured
/// output — the real candidate binary, so the CLI dispatch and index derivation
/// are exercised end to end.
fn run_backlog(repo: &Repo, args: &[&str]) -> std::process::Output {
    let mut full: Vec<&str> = vec!["backlog"];
    full.extend_from_slice(args);
    ApgCommand::new(&full).cwd(&repo.root).output()
}

/// Runs `apg backlog <args>` and asserts a zero exit, naming the captured
/// streams on failure; returns stdout.
fn backlog_ok(repo: &Repo, args: &[&str]) -> String {
    let out = run_backlog(repo, args);
    assert!(
        out.status.success(),
        "apg backlog {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The on-disk `apg/backlog/<id>.md` path.
fn backlog_item_path(repo: &Repo, id: &str) -> PathBuf {
    repo.apg_root().join("backlog").join(format!("{id}.md"))
}

/// Reads and parses the on-disk item file for `id` — the source of truth the
/// CLI rewrites.
fn reread_item(repo: &Repo, id: &str) -> BacklogItem {
    let path = backlog_item_path(repo, id);
    let content = std::fs::read_to_string(&path).unwrap();
    BacklogItem::parse(&path, &content).unwrap()
}

// ---------------------------------------------------------------------------
// phase-11 acceptance helpers: the candidate-binary lifecycle fixtures, the
// real-git merge fixture, and the minimal whole-model spec/plan a durable
// `apg project merge` accepts. File scope, outside the tier.
// ---------------------------------------------------------------------------

/// Runs the candidate binary in `repo`'s main checkout and returns its output.
fn run_apg(repo: &Repo, args: &[&str]) -> Output {
    ApgCommand::new(args).cwd(&repo.root).output()
}

/// Runs `apg <args>` and asserts a zero exit, naming both streams on failure.
fn apg_ok(repo: &Repo, args: &[&str]) -> Output {
    let out = run_apg(repo, args);
    assert!(
        out.status.success(),
        "apg {args:?}: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A durable-mode scratch repo with a real Go source tree (so a real `apg scan`
/// and the merge rebuild both materialise the `go` language root), one tracked
/// `apg/backlog/<item>.md` in `state`, and both merge-driver bindings already
/// committed — so `apg project start`'s layout self-heal adds no extra commit.
fn durable_scanned_repo(tag: &str, item: &str, state: &str) -> Repo {
    let repo = Repo::new(tag);
    repo.write("go.mod", "module scratch\n\ngo 1.21\n");
    repo.write(
        "a/a.go",
        "package a\n\ntype A struct {\n\tX int\n}\n\nfunc Leaf() int { return 1 }\n",
    );
    repo.write(
        "apg/config.json",
        &format!(
            "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\",\n  \"durable\": true,\n  \"ignore\": [\"apg/backlog/**\"]\n}}\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    repo.write(
        ".gitattributes",
        "apg/layers/** merge=apg-durable-node\napg/backlog/** merge=apg-durable-node\n",
    );
    // A `--kind feature` item resolves against the committed default definitions.
    backlog::types::seed_default_types(&repo.root).unwrap();
    let dir = repo.apg_root().join("backlog");
    std::fs::create_dir_all(&dir).unwrap();
    write_item(
        &dir,
        item,
        &format!("---\nstate: {state}\nrank: 10\nkind: feature\n---\n{item} body\n"),
    );
    repo.commit_all("durable backlog fixture");
    // A real scan: the claim commit is backlog-only (phase 8 excludes it from
    // the freshness key), so start seeds from this fresh main graph.
    apg_ok(&repo, &["scan", "."]);
    repo
}

/// The backlog item `id` as committed at `commit` — read from the commit's
/// tree, never the working tree.
fn item_at(git: &git2::Repository, commit: &git2::Commit<'_>, id: &str) -> BacklogItem {
    let path = format!("apg/backlog/{id}.md");
    let entry = commit
        .tree()
        .unwrap()
        .get_path(Path::new(&path))
        .unwrap_or_else(|e| panic!("{path} absent from commit {}: {e}", commit.id()));
    let blob = git.find_blob(entry.id()).unwrap();
    BacklogItem::parse(
        Path::new(&path),
        std::str::from_utf8(blob.content()).unwrap(),
    )
    .unwrap()
}

/// Every commit reachable from `tip` but not from `base` — the delta one
/// operation added to the default branch.
fn commits_between(git: &git2::Repository, tip: git2::Oid, base: git2::Oid) -> Vec<git2::Oid> {
    let mut walk = git.revwalk().unwrap();
    walk.push(tip).unwrap();
    walk.hide(base).unwrap();
    walk.map(|id| id.unwrap()).collect()
}

/// A bare node file for the merge fixture (identity + prose + metadata).
fn node_file(
    layer: &str,
    node_type: &str,
    name: &str,
    body: &str,
    props: &[(&str, &str)],
) -> NodeFile {
    NodeFile {
        layer: layer.to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: body.to_string(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        out: Vec::new(),
        in_edges: Vec::new(),
    }
}

fn edge_out(kind: &str, target: &str) -> OutEdge {
    OutEdge {
        kind: kind.to_string(),
        target: target.to_string(),
        properties: BTreeMap::new(),
    }
}

fn edge_in(kind: &str, source: &str) -> InEdge {
    InEdge {
        kind: kind.to_string(),
        source: source.to_string(),
        properties: BTreeMap::new(),
    }
}

/// The minimum whole-model spec `apg project merge`'s verify/merge-strength
/// gate accepts, with the one Component claiming the scanned `implemented_by`
/// code FQN. Written through the durable node-file funnel (one branch commit).
/// `project` is the fixture's registry name, threaded by the caller: the
/// phase-2 write gate refuses this write without a current predecessor, so
/// [`testutil::issue_plan_stamps`] runs immediately ahead of it.
fn write_merge_spec(apg_root: &Path, project: &str, implemented_by: &str) {
    let mut requirement = node_file(
        "requirements",
        "requirement",
        "timer",
        "A workitem can be started",
        &[("id", "R1")],
    );
    requirement
        .in_edges
        .push(edge_in("requires", "requirements.user.agent"));
    requirement
        .in_edges
        .push(edge_in("driven-by", "domain.service.tick-svc"));
    let mut user = node_file(
        "requirements",
        "user",
        "agent",
        "The codebase agent that starts workitems.",
        &[],
    );
    user.out
        .push(edge_out("requires", "requirements.requirement.timer"));
    let mut svc = node_file("domain", "service", "tick-svc", "One tick", &[]);
    svc.out
        .push(edge_out("driven-by", "requirements.requirement.timer"));
    svc.in_edges
        .push(edge_in("contains", "domain.group.billing"));
    svc.in_edges
        .push(edge_in("realises", "solution.component.tick-cmp"));
    let mut grp = node_file("domain", "group", "billing", "the billing group", &[]);
    grp.out
        .push(edge_out("contains", "domain.service.tick-svc"));
    let mut cmp = node_file("solution", "component", "tick-cmp", "tick component", &[]);
    cmp.out
        .push(edge_out("realises", "domain.service.tick-svc"));
    cmp.out.push(edge_out("is-role", "solution.role.tick-role"));
    cmp.out.push(edge_out("implemented-by", implemented_by));
    let mut role = node_file(
        "solution",
        "role",
        "tick-role",
        "the tick role",
        &[("applies-to", "component")],
    );
    role.in_edges
        .push(edge_in("is-role", "solution.component.tick-cmp"));
    testutil::issue_plan_stamps(apg_root, project).unwrap();
    layers::write_project(apg_root, &[requirement, user, svc, grp, cmp, role], &[]).unwrap();
}

/// Seeds the one-phase, one-task plan touching the live `go.scratch/a.A` code
/// node — the transient plan `apg project merge` verifies and lands. The records
/// are saved first so the declared phase is readable, the phase's
/// `review:implementation-phase-1` review stamp is issued over them
/// (`testutil::issue_implementation_phase_stamps`), and the store is saved once
/// more so that save derives the completion latch over all four conditions — the
/// phase's non-empty task set, every task `done` or `cancelled`, the valid
/// `review:implementation-phase-1` stamp and zero open Feedback — never a
/// recorded review. `.trans` never commits, so the branch carries only the
/// spec commit.
fn merge_plan(apg_root: &Path, project: &str) {
    let phase = format!("{project}/plan.phase-01");
    let task = format!("{project}/plan.phase-01.task-1");
    let records = vec![
        Record::PlanPhase {
            fqn: phase.clone(),
            number: 1,
            title: "P1".into(),
            deliverable: "the landed spec".into(),
            status: "pending".into(),
            completion: None,
        },
        Record::Task {
            fqn: task.clone(),
            title: "touch go.scratch/a.A".into(),
            status: "pending".into(),
        },
        Record::StructModify {
            from: task.clone(),
            to: "go.scratch/a.A".into(),
        },
        Record::Contains {
            from: phase,
            to: task,
            properties: layers::NodeProperties::default(),
        },
    ];
    apg::plan_cmd::store::save_store(apg_root, project, &records).unwrap();
    testutil::issue_implementation_phase_stamps(apg_root, project).unwrap();
    apg::plan_cmd::store::save_store(apg_root, project, &records).unwrap();
}

/// Configures the repo-local `apg-durable-node` merge driver to run the built
/// candidate binary — git's real three-way merge then invokes the shipped
/// `apg spec merge-driver` for a conflicted item file.
fn configure_backlog_merge_driver(repo: &Repo) {
    let git = testutil::git2_repo(repo);
    let mut config = git.config().unwrap();
    config
        .set_str("merge.apg-durable-node.name", "apg backlog item merge")
        .unwrap();
    config
        .set_str(
            "merge.apg-durable-node.driver",
            &format!(
                "{} spec merge-driver %O %A %B %P",
                testutil::apg_bin().display()
            ),
        )
        .unwrap();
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

/// The sorted output lines of a successful `git` invocation in `repo`.
fn git_lines(repo: &Repo, args: &[&str]) -> Vec<String> {
    let out = run_git(repo, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

/// A repo whose `main` and `theirs` branches each change the item in
/// `item_dir` (repo-relative `apg/backlog` or `apg/backlog/archive`) from
/// `base` (to `ours`/`theirs` respectively), left on `main` ready for a real
/// `git merge theirs` through the shipped driver.
fn two_sided_item_repo(
    tag: &str,
    item_dir: &str,
    base: &BacklogItem,
    ours: &BacklogItem,
    theirs: &BacklogItem,
) -> Repo {
    let repo = Repo::new(tag);
    repo.write(".gitattributes", "apg/backlog/** merge=apg-durable-node\n");
    let dir = repo.root.join(item_dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_backlog_item(&dir, base);
    repo.commit_all("base");

    let git = testutil::git2_repo(&repo);
    let base_commit = git.head().unwrap().peel_to_commit().unwrap();
    git.branch("theirs", &base_commit, false).unwrap();

    write_backlog_item(&dir, ours);
    repo.commit_all("ours");

    git.set_head("refs/heads/theirs").unwrap();
    let mut checkout = git2::build::CheckoutBuilder::new();
    checkout.force();
    git.checkout_head(Some(&mut checkout)).unwrap();
    write_backlog_item(&dir, theirs);
    repo.commit_all("theirs");

    git.set_head("refs/heads/main").unwrap();
    let mut checkout = git2::build::CheckoutBuilder::new();
    checkout.force();
    git.checkout_head(Some(&mut checkout)).unwrap();
    configure_backlog_merge_driver(&repo);
    repo
}

/// A multi-line fixture item with the default metadata (`next`, rank 10).
fn merge_item(body: &str) -> BacklogItem {
    BacklogItem {
        id: "demo".to_string(),
        state: BacklogState::Next,
        rank: 10,
        body: body.to_string(),
        reason: None,
        depends_on: Vec::new(),
        kind: None,
        ..Default::default()
    }
}

/// e2e tier -- real I/O: every test here builds a scratch `apg/backlog/` tree
/// under the temp dir and walks it with `apg::backlog::load_dir`. Each is
/// `#[ignore]`d, so a plain `cargo test` never runs one; the only entry point
/// is `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree); run via cargo test-e2e"]
    fn every_item_in_the_directory_loads() {
        let (repo, dir) = scratch_backlog("load");
        write_item(
            &dir,
            "a-later",
            "---\nstate: later\nrank: 30\n---\nfirst body\n",
        );
        write_item(
            &dir,
            "b-now",
            "---\nstate: now\nrank: 20\n---\nsecond body\n",
        );
        write_item(
            &dir,
            "c-done",
            "---\nstate: done\nrank: 10\nreason: merged\nproject: demo\n---\nthird body\n",
        );

        let items = load_dir(&dir).unwrap();
        assert_eq!(items.len(), 3, "every item file loads");

        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["a-later", "b-now", "c-done"], "items sort by id");

        assert_eq!(items[0].state, BacklogState::Later);
        assert_eq!(items[0].rank, 30);
        assert_eq!(items[0].body, "first body");
        assert_eq!(items[0].reason, None);

        assert_eq!(items[1].state, BacklogState::Now);
        assert_eq!(items[1].rank, 20);
        assert_eq!(items[1].body, "second body");

        // The reason loads when present; the legacy `project:` line is ignored.
        assert_eq!(items[2].state, BacklogState::Done);
        assert_eq!(items[2].rank, 10);
        assert_eq!(items[2].body, "third body");
        assert_eq!(items[2].reason, Some(BacklogReason::Merged));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree); run via cargo test-e2e"]
    fn id_is_the_file_name_not_the_body() {
        let (repo, dir) = scratch_backlog("id");
        // The body carries an id-looking token; identity still comes from the name.
        write_item(
            &dir,
            "real-id",
            "---\nstate: next\nrank: 1\n---\nid: not-the-file-name\n",
        );

        let items = load_dir(&dir).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "real-id", "id is the file stem");
        assert_eq!(items[0].body, "id: not-the-file-name");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch tree); run via cargo test-e2e"]
    fn missing_directory_is_an_empty_queue() {
        let repo = Repo::new("missing");
        // `Repo::new` never creates `apg/backlog`; the directory is absent.
        let dir = repo.apg_root().join("backlog");
        assert!(!dir.exists());

        let items = load_dir(&dir).unwrap();
        assert!(
            items.is_empty(),
            "a missing backlog directory is an empty queue"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree); run via cargo test-e2e"]
    fn malformed_item_is_refused_not_dropped() {
        let (repo, dir) = scratch_backlog("bad");
        write_item(&dir, "good", "---\nstate: next\nrank: 1\n---\nbody\n");
        // No opening `---` fence: `BacklogItem::parse` refuses it.
        write_item(&dir, "broken", "state: next\nrank: 1\nno fence here\n");

        let err = load_dir(&dir).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("broken"),
            "the error names the malformed item: {msg}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree); run via cargo test-e2e"]
    fn move_rewrites_only_the_moved_items_file() {
        let (repo, dir) = scratch_backlog("move");
        for item in [
            fixture_item("a-later", BacklogState::Later, 10),
            fixture_item("b-now", BacklogState::Now, 100),
            fixture_item("c-now", BacklogState::Now, 200),
            fixture_item("d-later", BacklogState::Later, 20),
        ] {
            write_backlog_item(&dir, &item);
        }

        let before = snapshot(&dir);
        let items = load_dir(&dir).unwrap();

        // The destination bucket's neighbours: slot `a-later` between the two
        // existing `now` items, whose ranks bound the sparse rank.
        let now_ranks: Vec<i64> = ordered(&items)
            .iter()
            .filter(|item| item.state == BacklogState::Now)
            .map(|item| item.rank)
            .collect();
        assert_eq!(now_ranks.len(), 2);
        let source = items.iter().find(|item| item.id == "a-later").unwrap();
        let moved = move_item(
            source,
            BacklogState::Now,
            Some(now_ranks[0]),
            Some(now_ranks[1]),
        );
        assert_eq!(
            moved.rank, 150,
            "the sparse rank slots between the neighbours"
        );

        // Write exactly the moved item's file -- nothing else.
        write_backlog_item(&dir, &moved);

        let after = snapshot(&dir);
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>(),
            "the move creates and removes no item file"
        );
        let changed: Vec<&str> = after
            .iter()
            .filter(|(name, content)| before.get(*name) != Some(*content))
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(
            changed,
            ["a-later.md"],
            "only the moved item's file changed"
        );
        for (name, content) in &before {
            if name != "a-later.md" {
                assert_eq!(after.get(name), Some(content), "{name} is byte-identical");
            }
        }

        // Re-loading sees the item in its new bucket at the expected position.
        let items = load_dir(&dir).unwrap();
        let reloaded = items.iter().find(|item| item.id == "a-later").unwrap();
        assert_eq!(reloaded.state, BacklogState::Now);
        assert_eq!(reloaded.rank, moved.rank);
        assert_eq!(reloaded.body, moved.body, "the body carries over");
        let now_ids: Vec<&str> = ordered(&items)
            .iter()
            .filter(|item| item.state == BacklogState::Now)
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(now_ids, ["b-now", "a-later", "c-now"]);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree); run via cargo test-e2e"]
    fn now_bucket_holds_multiple_items_in_order() {
        let (repo, dir) = scratch_backlog("now");
        for item in [
            fixture_item("a-later", BacklogState::Later, 10),
            fixture_item("b-now", BacklogState::Now, 300),
            fixture_item("c-now", BacklogState::Now, 100),
            fixture_item("d-now", BacklogState::Now, 200),
        ] {
            write_backlog_item(&dir, &item);
        }

        let items = load_dir(&dir).unwrap();
        assert_eq!(items.len(), 4, "every item file loads");

        let now_ids: Vec<&str> = ordered(&items)
            .iter()
            .filter(|item| item.state == BacklogState::Now)
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(
            now_ids,
            ["c-now", "d-now", "b-now"],
            "several items coexist in `now`, ordered by rank -- not one slot"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb (scratch apg/backlog tree); run via cargo test-e2e"]
    fn rebuild_serves_the_item_file_board() {
        let (repo, dir) = scratch_backlog("index-rebuild");
        let expected = seed_board(&dir);

        let path = index_path(&repo.root);
        let index = BacklogIndex::open(&path).unwrap();
        index.rebuild(&dir).unwrap();

        assert_eq!(
            index.list().unwrap(),
            expected,
            "the rebuilt index lists exactly the item-file board in queue order"
        );

        let board = index.board().unwrap();
        let states: Vec<BacklogState> = board.iter().map(|(state, _)| *state).collect();
        assert_eq!(
            states,
            [
                BacklogState::Later,
                BacklogState::Next,
                BacklogState::Now,
                BacklogState::Doing,
                BacklogState::Done,
            ],
            "every queue state is present on the board"
        );
        let flattened: Vec<BacklogItem> = board.into_iter().flat_map(|(_, items)| items).collect();
        assert_eq!(
            flattened, expected,
            "the board buckets flatten to the same ordered item list"
        );

        drop(index);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb (scratch apg/backlog tree); run via cargo test-e2e"]
    fn a_direct_item_edit_is_served_by_the_next_read() {
        let (repo, dir) = scratch_backlog("index-stale");
        seed_board(&dir);
        let path = index_path(&repo.root);

        // Materialise a current index, then drop it so its file lock is released.
        let index_mtime = {
            let index = open_fresh(&path, &dir).unwrap();
            assert_eq!(index.list().unwrap().len(), 6, "all six items are indexed");
            std::fs::metadata(&path).unwrap().modified().unwrap()
        };

        // Edit one item's file directly: different state and body, in the same
        // filesystem tick as the index. `set_modified` pins the item's mtime to
        // exactly the index's, so an mtime comparison sees "not newer" and
        // serves the stale row; only the content key can see the edit.
        let edited = BacklogItem {
            id: "now-a".into(),
            state: BacklogState::Doing,
            rank: 5,
            body: "edited on disk".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        write_backlog_item(&dir, &edited);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("now-a.md"))
            .unwrap();
        file.set_modified(index_mtime).unwrap();
        drop(file);

        // No manual rebuild: `open_fresh` notices the changed content key and
        // rebuilds.
        let index = open_fresh(&path, &dir).unwrap();
        let listed = index.list().unwrap();
        assert_eq!(
            listed,
            item_file_board(&dir),
            "the stale index was rebuilt from the item files, not served"
        );
        let reloaded = listed.iter().find(|item| item.id == "now-a").unwrap();
        assert_eq!(reloaded.state, BacklogState::Doing);
        assert_eq!(reloaded.body, "edited on disk");

        drop(index);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb (scratch apg/backlog tree); run via cargo test-e2e"]
    fn deleting_and_rebuilding_reproduces_the_board() {
        let (repo, dir) = scratch_backlog("index-delete");
        let expected = seed_board(&dir);
        let path = index_path(&repo.root);

        let before = {
            let index = open_fresh(&path, &dir).unwrap();
            index.list().unwrap()
        };
        assert_eq!(before, expected);

        assert!(path.exists(), "the derived index was created");
        std::fs::remove_file(&path).unwrap();
        assert!(!path.exists(), "the derived index is disposable");

        let index = open_fresh(&path, &dir).unwrap();
        assert_eq!(
            index.list().unwrap(),
            before,
            "rebuilding from the item files reproduces the same board"
        );
        drop(index);

        // An out-of-band deletion of a non-newest item advances no modification
        // time, but it changes the content key, so the very next read
        // re-derives the index and drops the row with no `rebuild` verb.
        std::fs::remove_file(dir.join("later-a.md")).unwrap();
        let index = open_fresh(&path, &dir).unwrap();
        let after_delete = index.list().unwrap();
        assert_eq!(
            after_delete,
            item_file_board(&dir),
            "the very next read is the item-file board after the deletion"
        );
        assert_eq!(after_delete.len(), before.len() - 1);
        assert!(
            after_delete.iter().all(|item| item.id != "later-a"),
            "the deleted non-newest item's row is gone: {after_delete:?}"
        );

        drop(index);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb (scratch apg/backlog tree); run via cargo test-e2e"]
    fn a_corrupted_index_is_discarded_and_rebuilt_from_the_files() {
        let (repo, dir) = scratch_backlog("index-corrupt");
        let expected = seed_board(&dir);
        let path = index_path(&repo.root);

        let before = {
            let index = open_fresh(&path, &dir).unwrap();
            index.list().unwrap()
        };
        assert_eq!(before, expected);
        assert!(path.exists());

        // Damage the derived index: it is not a redb database at all.
        std::fs::write(&path, b"this is not a backlog index").unwrap();

        // The next read discards the damaged store and rebuilds it from the item
        // files rather than refusing, so the correct board is served.
        let index = open_fresh(&path, &dir).unwrap();
        assert_eq!(
            index.list().unwrap(),
            before,
            "a damaged index is discarded and rebuilt; the files remain the authority"
        );
        assert_eq!(
            index.list().unwrap(),
            expected,
            "the served board is the item-file board, never the corrupt index"
        );

        drop(index);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init; run via cargo test-e2e"]
    fn init_scaffolds_the_committed_backlog_config_idempotently() {
        let repo = Repo::new("init-backlog");
        let home = init_home("init-backlog");
        strip_fixture_config(&repo);
        run_init(&repo, &home);

        // The committed config carries the additive `durable: false` (local)
        // and no scan-exclusion rule; the local mode gitignores the whole
        // backlog directory, and backlog markdown's absence from the graph is
        // the tool-owned top-level `apg/` layout.
        let cfg = config_json(&repo);
        assert_eq!(
            cfg["durable"].as_bool(),
            Some(false),
            "init writes durable: false (local mode)"
        );
        // The scaffold introduces only the `durable` key: a fresh init adds no
        // `ignore` array, and never an `apg/backlog/**` entry if one is present.
        assert!(
            cfg.get("ignore").is_none(),
            "init adds no `ignore` key to a fresh config: {cfg}"
        );
        if let Some(ignore) = cfg.get("ignore").and_then(|v| v.as_array()) {
            assert!(
                !ignore.iter().any(|v| v.as_str() == Some("apg/backlog/**")),
                "no backlog scan-exclusion glob is scaffolded: {ignore:?}"
            );
        }
        assert!(
            gitignore_ignores_backlog(&repo),
            "local mode keeps the apg/backlog/ .gitignore entry"
        );

        // A second init refuses before any write: the layout is already set up,
        // and `apg upgrade` is the version-advancing command. Every scaffold
        // file stays byte-identical.
        let cfg_bytes = std::fs::read(repo.root.join("apg/config.json")).unwrap();
        let gi_bytes = std::fs::read(repo.root.join(".gitignore")).unwrap();
        let attrs_bytes = std::fs::read(repo.root.join(".gitattributes")).unwrap();
        let out = ApgCommand::new(&["init", "."])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .output();
        assert!(
            !out.status.success(),
            "a second `apg init` over an existing config must refuse; stdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("apg upgrade"),
            "the refusal names `apg upgrade` as the layout-advancing command: {stderr}"
        );
        assert!(
            stderr.contains("already exists"),
            "the refusal names the existing config: {stderr}"
        );
        assert_eq!(
            std::fs::read(repo.root.join("apg/config.json")).unwrap(),
            cfg_bytes,
            "a refused re-init leaves apg/config.json byte-identical"
        );
        assert_eq!(
            std::fs::read(repo.root.join(".gitignore")).unwrap(),
            gi_bytes,
            "a refused re-init leaves .gitignore byte-identical"
        );
        assert_eq!(
            std::fs::read(repo.root.join(".gitattributes")).unwrap(),
            attrs_bytes,
            "a refused re-init leaves .gitattributes byte-identical"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `apg init` and `apg upgrade` seed the four default `apg/types/`
    /// definitions — `feature`/`defect`/`chore` with `merge: true` and `spike`
    /// with `merge: false` — and never rewrite a definition that already
    /// exists: a fresh init preserves a definition committed before it
    /// byte-for-byte, and an upgrade on an older layout re-seeds a removed
    /// definition into its single healed commit while an edited one survives
    /// byte-for-byte.
    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init/upgrade; run via cargo test-e2e"]
    fn init_and_upgrade_seed_the_default_types_and_preserve_existing() {
        // A pre-existing definition of a default stem, carrying the opposite
        // `merge` flag to the seeded default: an overwrite cannot go unnoticed.
        const PRE_EXISTING_SPIKE: &str = "---\nmerge: true\n---\nour own spike definition\n";
        const EDITED_FEATURE: &str = "---\nmerge: true\n---\nour own feature definition\n";

        // A fresh init seeds the defaults beside a definition committed before
        // it, which it leaves byte-for-byte intact.
        let repo = Repo::new("kind-seed-init");
        let home = init_home("kind-seed-init");
        strip_fixture_config(&repo);
        repo.write("apg/types/spike.md", PRE_EXISTING_SPIKE);
        repo.commit_all("a pre-existing spike definition");
        run_init(&repo, &home);

        for stem in ["feature", "defect", "chore"] {
            assert!(
                backlog::types::load_type(&repo.root, stem).unwrap().merge,
                "a fresh init seeds `{stem}` with merge: true"
            );
        }
        assert_eq!(
            std::fs::read_to_string(repo.apg_root().join("types/spike.md")).unwrap(),
            PRE_EXISTING_SPIKE,
            "init preserves a pre-existing definition byte-for-byte"
        );
        assert!(
            backlog::types::load_type(&repo.root, "spike")
                .unwrap()
                .merge,
            "the preserved spike definition keeps its own merge: true"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);

        // An older committed layout whose `spike` definition is gone and whose
        // `feature` definition is hand-edited: the upgrade re-seeds the missing
        // one into its single healed commit and never rewrites the edited one.
        let repo = Repo::new("kind-seed-upgrade");
        let home = init_home("kind-seed-upgrade");
        strip_fixture_config(&repo);
        run_init(&repo, &home);
        // A fresh init writes all four defaults, `spike` alone not merging.
        for (stem, merge) in [
            ("feature", true),
            ("defect", true),
            ("chore", true),
            ("spike", false),
        ] {
            assert_eq!(
                backlog::types::load_type(&repo.root, stem).unwrap().merge,
                merge,
                "a fresh init seeds `{stem}` with merge: {merge}"
            );
        }
        repo.write("apg/types/feature.md", EDITED_FEATURE);
        std::fs::remove_file(repo.apg_root().join("types/spike.md")).unwrap();
        // A strictly older, parseable layout version below the binary's: one
        // patch down, or one minor down when already at patch 0.
        let older = {
            let mut parts = env!("CARGO_PKG_VERSION")
                .split('.')
                .map(|p| p.parse::<u64>().unwrap());
            let major = parts.next().unwrap();
            let minor = parts.next().unwrap();
            let patch = parts.next().unwrap_or(0);
            if patch > 0 {
                format!("{major}.{minor}.{}", patch - 1)
            } else if minor > 0 {
                format!("{major}.{}.0", minor - 1)
            } else {
                format!("{}.0.0", major - 1)
            }
        };
        apg::version_gate::ensure_config_version(&repo.apg_root(), &older).unwrap();
        repo.commit_all(&format!("scaffold apg/ at older v{older}"));
        let git = testutil::git2_repo(&repo);
        let pre = git.head().unwrap().peel_to_commit().unwrap();
        assert!(
            pre.tree()
                .unwrap()
                .get_path(Path::new("apg/types/spike.md"))
                .is_err(),
            "the pre-upgrade tree carries no spike definition"
        );

        run_upgrade(&repo, &home);

        // Exactly one commit landed, and it carries the re-seeded definition.
        let head = git.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(head.id(), pre.id(), "the upgrade commits the healed layout");
        assert_eq!(
            head.parent(0).unwrap().id(),
            pre.id(),
            "HEAD is exactly one ahead of the pre-upgrade tip"
        );
        assert!(
            head.tree()
                .unwrap()
                .get_path(Path::new("apg/types/spike.md"))
                .is_ok(),
            "the healed commit carries the re-seeded spike definition"
        );
        assert!(
            !backlog::types::load_type(&repo.root, "spike")
                .unwrap()
                .merge,
            "the re-seeded spike definition does not merge"
        );
        assert_eq!(
            std::fs::read_to_string(repo.apg_root().join("types/feature.md")).unwrap(),
            EDITED_FEATURE,
            "the upgrade preserves an existing definition byte-for-byte"
        );
        assert!(
            apg::git::checkout_clean(&repo.root),
            "the working tree is clean after the single healed commit"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init; run via cargo test-e2e"]
    fn local_and_durable_switches_keep_every_item_wholly_tracked() {
        let (repo, dir) = scratch_backlog("backlog-switch");
        let home = init_home("backlog-switch");
        strip_fixture_config(&repo);
        run_init(&repo, &home); // the local-mode scaffold

        // The started projects' item ids equal the project names (`to-durable`,
        // `to-local`), so they seed the queue too.
        let ids = ["first", "second", "third", "to-durable", "to-local"];
        write_items(&dir, &ids);
        // Local mode: the whole directory is gitignored, so no item is tracked.
        assert!(gitignore_ignores_backlog(&repo));
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode tracks no backlog item"
        );

        // local -> durable: flip the committed flag, then let `apg project
        // start`'s self-heal apply it (a second `apg init` would refuse).
        set_durable(&repo, true);
        repo.commit_all("request durable backlog mode");
        testutil::scan_checkout(&repo.root).unwrap();
        project_start_at(&repo.apg_root(), "to-durable").unwrap();
        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(true));
        assert!(
            !gitignore_ignores_backlog(&repo),
            "durable mode drops the apg/backlog/ .gitignore entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&ids),
            "durable mode tracks every item, none half-tracked"
        );
        for id in ids {
            assert!(
                dir.join(format!("{id}.md")).is_file(),
                "{id} stays on disk in durable mode"
            );
        }

        // Release the first claimed project: the single-active guard would
        // otherwise refuse the mode-switch start while `to-durable` is still
        // `doing.active`.
        apg_ok(&repo, &["project", "delete", "to-durable"]);

        // durable -> local: flip back, the whole directory drops out together
        // through `apg project start`'s self-heal.
        set_durable(&repo, false);
        repo.commit_all("request local backlog mode");
        testutil::scan_checkout(&repo.root).unwrap();
        project_start_at(&repo.apg_root(), "to-local").unwrap();
        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(false));
        assert!(
            gitignore_ignores_backlog(&repo),
            "local mode re-adds the apg/backlog/ .gitignore entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode drops every item, none half-tracked"
        );
        for id in ids {
            assert!(
                dir.join(format!("{id}.md")).is_file(),
                "{id} stays on disk in local mode (untracking never deletes)"
            );
        }

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    #[ignore = "e2e tier: real git worktree + in-process scan; run via cargo test-e2e"]
    fn project_start_heals_and_commits_the_backlog_layout() {
        let repo = Repo::new("start-backlog-heal");
        strip_fixture_config(&repo);
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload("fixture.mod", "/abs/store.go", &["Store"]),
        );
        repo.commit_all("seed code");

        // `apg init` in local mode: the committed config says durable: false and
        // `.gitignore` ignores `apg/backlog/`; the item files are untracked.
        let home = init_home("start-backlog-heal");
        run_init(&repo, &home);
        repo.commit_all("apg init");
        let dir = repo.apg_root().join("backlog");
        std::fs::create_dir_all(&dir).unwrap();
        // The started project's id (`demo`) is its item id, so seed it too.
        let ids = ["alpha", "beta", "demo"];
        write_items(&dir, &ids);
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode leaves the items untracked"
        );

        // The user switches to durable: edit the config and commit it so the
        // main checkout is clean (start branches off a clean default). The
        // `.gitignore` entry and the tracking lag until start heals them.
        set_durable(&repo, true);
        repo.commit_all("switch to durable backlog mode");
        assert!(
            gitignore_ignores_backlog(&repo),
            "the switch is not applied until start heals the layout"
        );
        assert_eq!(tracked_backlog(&repo), Vec::<String>::new());

        // start seeds from main's scan, so main needs a fresh scan.
        testutil::scan_checkout(&repo.root).unwrap();
        let before = testutil::commit_count(&repo.root);
        let wt = project_start_at(&repo.apg_root(), "demo").unwrap();
        assert!(wt.is_dir(), "project start created the worktree");

        // It healed AND committed the layout, then claimed the positional item:
        // two commits — the gitignore + whole-directory tracking heal, then the
        // claim moving `demo` to `doing`.
        assert_eq!(
            testutil::commit_count(&repo.root),
            before + 2,
            "project start commits the backlog layout heal, then the item claim"
        );
        assert!(
            !gitignore_ignores_backlog(&repo),
            "durable mode dropped the apg/backlog/ entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&ids),
            "every item is tracked after the heal, none half-tracked"
        );

        // The heal is committed, not merely staged: the items are in HEAD.
        let git = testutil::git2_repo(&repo);
        let head_tree = git.head().unwrap().peel_to_tree().unwrap();
        for id in ids {
            let path = format!("apg/backlog/{id}.md");
            assert!(
                head_tree.get_path(Path::new(&path)).is_ok(),
                "the heal commit carries {path}"
            );
        }
        assert!(
            repo.is_clean(),
            "the heal leaves the main checkout clean (config, .gitignore and tracking committed)"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init/scan/query; run via cargo test-e2e"]
    fn durable_mode_keeps_backlog_markdown_out_of_the_scan() {
        let (repo, dir) = scratch_backlog("durable-ignore-scan");
        let home = init_home("durable-ignore-scan");
        strip_fixture_config(&repo);
        run_init(&repo, &home); // the local-mode scaffold

        // Durable mode is applied by `apg project start`'s self-heal (a second
        // `apg init` would refuse): it tracks the items and adds no
        // scan-exclusion rule.
        let ids = ["first", "second", "third", "durable"];
        write_items(&dir, &ids);
        // A control markdown file the scan DOES claim (outside the tool-owned
        // `apg/` layout): its presence proves the scan ran, so the backlog
        // absence is the top-level `apg/` layout prune, not a no-op scan.
        repo.write("docs/control.md", "# control\n");
        set_durable(&repo, true);
        repo.commit_all("switch to durable backlog mode");
        testutil::scan_checkout(&repo.root).unwrap();
        project_start_at(&repo.apg_root(), "durable").unwrap();

        // Durable mode: every item is tracked (its absence cannot be the
        // gitignore) and the whole-directory gitignore line is gone.
        assert_eq!(
            config_json(&repo)["durable"].as_bool(),
            Some(true),
            "the committed config is durable"
        );
        assert!(
            !gitignore_ignores_backlog(&repo),
            "durable mode drops the apg/backlog/ gitignore entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&ids),
            "durable mode tracks every item markdown file"
        );

        // A real flagless whole-base scan: every installed frontend runs,
        // claiming what it can.
        let scan = ApgCommand::new(&["scan", "."]).cwd(&repo.root).output();
        assert!(
            scan.status.success(),
            "apg scan: {}{}",
            String::from_utf8_lossy(&scan.stdout),
            String::from_utf8_lossy(&scan.stderr)
        );

        // No File node for any apg/backlog/** path: the tool-owned top-level
        // `apg/` layout pruned the tracked item markdown from the scan.
        assert_eq!(
            query_file_fqns(
                &repo,
                "MATCH (f:File) WHERE f.fqn STARTS WITH 'apg/backlog' RETURN f.fqn",
            ),
            Vec::<String>::new(),
            "apg/backlog/** is excluded from the graph by the tool-owned apg/ layout"
        );
        // The control markdown IS a File node: the scan ran and graphed its
        // files.
        assert_eq!(
            query_file_fqns(
                &repo,
                "MATCH (f:File) WHERE f.fqn = 'docs/control.md' RETURN f.fqn",
            ),
            vec!["docs/control.md".to_string()],
            "the scan graphs the control markdown outside apg/backlog/"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb registry (scratch apg/backlog tree); run via cargo test-e2e"]
    fn lint_reports_a_duplicate_rank_within_one_state() {
        let (repo, dir) = scratch_backlog("lint-duplicate-rank");
        // Two `next` items share rank 10; the `now` item shares that rank in a
        // different state, which is normal and never a finding.
        write_backlog_item(&dir, &lint_item("dup-a", BacklogState::Next, 10, None));
        write_backlog_item(&dir, &lint_item("dup-b", BacklogState::Next, 10, None));
        write_backlog_item(&dir, &lint_item("other", BacklogState::Now, 10, None));

        let findings = lint_from_disk(&dir, &repo.root).unwrap();
        assert_eq!(
            findings,
            vec![
                LintFinding::DuplicateRank {
                    item_id: "dup-a".into(),
                    state: BacklogState::Next,
                    rank: 10,
                },
                LintFinding::DuplicateRank {
                    item_id: "dup-b".into(),
                    state: BacklogState::Next,
                    rank: 10,
                },
            ],
            "each item in the same-state rank collision is reported, and the equal rank in another state is not"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb registry (scratch apg/backlog tree); run via cargo test-e2e"]
    fn lint_reports_doing_without_a_live_project() {
        let (repo, dir) = scratch_backlog("lint-doing-project");
        seed_live_projects(&repo, &["alpha"]);

        // A `doing` item whose id is the live project is consistent; one whose
        // id is not registered is a finding. Both carry an explicit active
        // sub-state (so no legacy finding fires); two active items still
        // report MultipleActiveDoing.
        let mut alpha = lint_item("alpha", BacklogState::Doing, 10, None);
        alpha.substate = Some(DoingStatus::Active);
        write_backlog_item(&dir, &alpha);
        let mut ghost = lint_item("ghost", BacklogState::Doing, 20, None);
        ghost.substate = Some(DoingStatus::Active);
        write_backlog_item(&dir, &ghost);

        let findings = lint_from_disk(&dir, &repo.root).unwrap();
        assert_eq!(
            findings,
            vec![
                LintFinding::DoingWithoutLiveProject {
                    item_id: "ghost".into(),
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "alpha".into(),
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "ghost".into(),
                },
            ],
            "a doing item's id must name the live project; an absent one is reported, and two active doing items are both reported"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb registry + spawned apg backlog lint; run via cargo test-e2e"]
    fn lint_reports_doing_substate_findings() {
        let (repo, dir) = scratch_backlog("lint-doing-substate");
        seed_live_projects(
            &repo,
            &["active-a", "active-b", "bare-blocked", "reason-blocked"],
        );

        write_item(
            &dir,
            "active-a",
            "---\nstate: doing\nrank: 10\nkind: feature\nsubstate: active\n---\nactive-a body\n",
        );
        write_item(
            &dir,
            "active-b",
            "---\nstate: doing\nrank: 20\nkind: feature\nsubstate: active\n---\nactive-b body\n",
        );
        write_item(
            &dir,
            "bare-blocked",
            "---\nstate: doing\nrank: 30\nkind: feature\nsubstate: blocked\n---\nbare-blocked body\n",
        );
        write_item(
            &dir,
            "reason-blocked",
            "---\nstate: doing\nrank: 40\nkind: feature\nsubstate: blocked\nblocked: reason reprioritised\n---\nreason-blocked body\n",
        );
        write_item(
            &dir,
            "now-a",
            "---\nstate: now\nrank: 10\nkind: feature\n---\nnow-a body\n",
        );
        write_item(
            &dir,
            "now-b",
            "---\nstate: now\nrank: 10\nkind: feature\n---\nnow-b body\n",
        );

        let out = run_backlog(&repo, &["lint"]);
        assert!(
            !out.status.success(),
            "doing sub-state findings exit non-zero"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`active-a` is doing.active while another item is doing.active"),
            "the first active item is reported: {err}"
        );
        assert!(
            err.contains("`active-b` is doing.active while another item is doing.active"),
            "the second active item is reported: {err}"
        );
        assert!(
            err.contains(
                "`bare-blocked` is doing.blocked with neither a recorded reason nor a dependency-blocked marker"
            ),
            "the unrecorded blocked item is reported: {err}"
        );
        assert!(
            !err.contains("reason-blocked"),
            "the recorded blocked item is not named: {err}"
        );
        assert!(
            err.contains("duplicate rank 10 in `now` (item `now-a`)"),
            "the duplicate rank is still reported: {err}"
        );
        assert!(
            err.contains("duplicate rank 10 in `now` (item `now-b`)"),
            "each item in the shared rank is still reported: {err}"
        );
        assert!(err.contains("found 5 inconsistency(ies)"), "{err}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb registry + spawned apg backlog lint; run via cargo test-e2e"]
    fn lint_reports_a_legacy_two_doing_queue() {
        let (repo, dir) = scratch_backlog("lint-legacy-two-doing");
        let ids = ["legacy-a", "legacy-b"];
        seed_live_projects(&repo, &ids);

        write_item(
            &dir,
            "legacy-a",
            "---\nstate: doing\nrank: 10\nkind: feature\n---\nlegacy-a body\n",
        );
        write_item(
            &dir,
            "legacy-b",
            "---\nstate: doing\nrank: 20\nkind: feature\n---\nlegacy-b body\n",
        );
        let bytes = |id: &str| std::fs::read(dir.join(format!("{id}.md"))).unwrap();
        let before: Vec<Vec<u8>> = ids.iter().map(|id| bytes(id)).collect();

        let out = run_backlog(&repo, &["lint"]);
        assert!(
            !out.status.success(),
            "a legacy two-doing queue exits non-zero"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        for id in ids {
            assert!(
                err.contains(&format!(
                    "`{id}` is doing with no recorded sub-state in a legacy two-doing queue"
                )),
                "the legacy sub-state-less doing item `{id}` is reported: {err}"
            );
        }
        let after: Vec<Vec<u8>> = ids.iter().map(|id| bytes(id)).collect();
        assert_eq!(
            before, after,
            "lint leaves both item files byte-identical: no sub-state is coerced or written"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb registry (scratch apg/backlog tree); run via cargo test-e2e"]
    fn lint_reports_done_without_a_reason() {
        let (repo, dir) = scratch_backlog("lint-done-reason");
        write_backlog_item(
            &dir,
            &lint_item(
                "done-merged",
                BacklogState::Done,
                10,
                Some(BacklogReason::Merged),
            ),
        );
        write_backlog_item(&dir, &lint_item("done-bare", BacklogState::Done, 20, None));

        let findings = lint_from_disk(&dir, &repo.root).unwrap();
        assert_eq!(
            findings,
            vec![LintFinding::DoneWithoutReason {
                item_id: "done-bare".into(),
            }],
            "a done item records its completion reason or is reported"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb registry (scratch apg/backlog tree); run via cargo test-e2e"]
    fn lint_reports_a_reason_on_a_non_done_item() {
        let (repo, dir) = scratch_backlog("lint-non-done-reason");
        write_backlog_item(
            &dir,
            &lint_item(
                "reopened",
                BacklogState::Next,
                10,
                Some(BacklogReason::Merged),
            ),
        );
        write_backlog_item(
            &dir,
            &lint_item(
                "finished",
                BacklogState::Done,
                20,
                Some(BacklogReason::Merged),
            ),
        );

        let findings = lint_from_disk(&dir, &repo.root).unwrap();
        assert_eq!(
            findings,
            vec![LintFinding::NotDoneWithReason {
                item_id: "reopened".into(),
            }],
            "a non-done item carrying a reason line is reported, and a done item with a reason is not"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb registry (scratch apg/backlog tree); run via cargo test-e2e"]
    fn lint_reports_nothing_for_a_consistent_queue() {
        let (repo, dir) = scratch_backlog("lint-consistent");
        seed_live_projects(&repo, &["alpha"]);

        // Equal ranks live in different states; the doing item's id is the live
        // project; the done item records its reason — every check passes.
        write_backlog_item(&dir, &lint_item("later-a", BacklogState::Later, 10, None));
        write_backlog_item(&dir, &lint_item("next-a", BacklogState::Next, 10, None));
        write_backlog_item(&dir, &lint_item("now-a", BacklogState::Now, 10, None));
        write_backlog_item(&dir, &lint_item("alpha", BacklogState::Doing, 10, None));
        write_backlog_item(
            &dir,
            &lint_item(
                "done-a",
                BacklogState::Done,
                10,
                Some(BacklogReason::Dropped),
            ),
        );

        let findings = lint_from_disk(&dir, &repo.root).unwrap();
        assert!(
            findings.is_empty(),
            "a consistent queue yields no findings: {findings:?}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb registry + spawned apg; run via cargo test-e2e"]
    fn lint_reports_an_item_whose_kind_has_no_definition() {
        // The fixture's `apg/types/` holds only the defaults, so `feature`
        // resolves: a legacy item with no `kind:` line and an item naming a stem
        // with no definition are each an unknown-kind finding.
        let (repo, dir) = scratch_backlog("lint-unknown-kind");
        write_item(
            &dir,
            "legacy",
            "---\nstate: next\nrank: 10\n---\nlegacy body\n",
        );
        write_item(
            &dir,
            "no-def",
            "---\nstate: next\nrank: 20\nkind: ghost\n---\nno-def body\n",
        );

        let out = run_backlog(&repo, &["lint"]);
        assert!(!out.status.success(), "unknown-kind findings exit non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`legacy` has no backlog kind"),
            "the legacy item's absent kind is reported: {err}"
        );
        assert!(
            err.contains("`no-def` names the undefined backlog kind `ghost`"),
            "the undefined stem is reported: {err}"
        );
        assert!(err.contains("found 2 inconsistency(ies)"), "{err}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg backlog list/board/lint; run via cargo test-e2e"]
    fn a_legacy_item_with_no_kind_parses_and_lints() {
        // The migration's safety net: an item written before the `kind:` field
        // existed — no `kind:` front-matter line, a prose `Type:` header in its
        // body — still parses, is served by `list`/`board` with an empty kind
        // cell, and has its absent kind reported by `lint`.
        let (repo, dir) = scratch_backlog("legacy-kind");
        write_item(
            &dir,
            "legacy",
            "---\nstate: next\nrank: 10\n---\nType: feature\n\nlegacy body\n",
        );
        assert!(
            !std::fs::read_to_string(backlog_item_path(&repo, "legacy"))
                .unwrap()
                .contains("kind:"),
            "the fixture is a legacy item with no `kind:` line"
        );

        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list.lines().next(),
            Some("id\tkind\tstate\tblocked\treason\tbody\tdepends-on"),
            "list headers the seven columns: {list}"
        );
        let row = list
            .lines()
            .find(|line| line.starts_with("legacy\t"))
            .unwrap_or_else(|| panic!("list serves the legacy item: {list}"));
        let fields: Vec<&str> = row.split('\t').collect();
        assert_eq!(fields.len(), 7, "list row has seven fields: {row}");
        assert_eq!(fields[0], "legacy", "the id cell leads the row: {row}");
        assert_eq!(
            fields[1], "",
            "a kind-less item renders an empty kind cell: {row}"
        );
        assert_eq!(fields[2], "next", "the state follows the kind cell: {row}");
        assert!(
            fields[5].contains("legacy body"),
            "the escaped body is the body field: {row}"
        );
        assert_eq!(
            fields[6], "",
            "an item with no dependencies renders an empty depends-on cell: {row}"
        );

        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board
                .lines()
                .any(|line| line == "  legacy\t[]\tType: feature\\n\\nlegacy body"),
            "board serves the legacy item with empty brackets and its escaped body: {board}"
        );

        let out = run_backlog(&repo, &["lint"]);
        assert!(!out.status.success(), "an absent kind exits non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`legacy` has no backlog kind"),
            "lint reports the legacy item's absent kind: {err}"
        );
        assert!(err.contains("found 1 inconsistency(ies)"), "{err}");

        testutil::remove(&repo);
    }

    // ---- `apg backlog` CLI verbs -------------------------------------------

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn add_writes_the_item_file_and_list_board_serve_it() {
        let repo = cli_repo("cli-add");
        // `doing` is claim-only: `add` refuses it and writes nothing.
        let out = run_backlog(
            &repo,
            &[
                "add",
                "claimed-only",
                "--kind",
                "feature",
                "--body",
                "x",
                "--state",
                "doing",
            ],
        );
        assert!(!out.status.success(), "add --state doing refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg project start claimed-only"),
            "the refusal names the claim: {err}"
        );
        assert!(
            !backlog_item_path(&repo, "claimed-only").exists(),
            "a refused add writes no item file"
        );

        // `done` requires a recorded reason, which an added item cannot carry:
        // `add --state done` refuses and writes nothing.
        let out = run_backlog(
            &repo,
            &[
                "add",
                "done-only",
                "--kind",
                "feature",
                "--body",
                "x",
                "--state",
                "done",
            ],
        );
        assert!(!out.status.success(), "add --state done refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg backlog complete done-only") && err.contains("--merged|--dropped"),
            "the refusal names the reason-recording path: {err}"
        );
        assert!(
            !backlog_item_path(&repo, "done-only").exists(),
            "a refused add writes no item file"
        );

        backlog_ok(
            &repo,
            &[
                "add",
                "first",
                "--kind",
                "feature",
                "--body",
                "First item",
                "--state",
                "next",
            ],
        );

        let item = reread_item(&repo, "first");
        assert_eq!(item.state, BacklogState::Next);
        assert_eq!(item.body, "First item");
        assert_eq!(item.rank, 1024, "an empty bucket seeds the sparse rank");

        // The canonical metadata fence is on disk, keyed by the file name.
        let raw = std::fs::read_to_string(backlog_item_path(&repo, "first")).unwrap();
        assert!(
            raw.starts_with("---\nstate: next\nrank: 1024\nkind: feature\n---\n"),
            "{raw}"
        );

        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("first\tfeature\tnext\t\t\tFirst item\t"),
            "list shows the seven-column row (id, kind, state, blocked, reason, body, depends-on — no rank): {list}"
        );
        assert!(list.contains("First item"), "list shows the body: {list}");

        let board = backlog_ok(&repo, &["board"]);
        for state in ["later", "next", "now", "doing", "done"] {
            assert!(
                board.lines().any(|line| line == state),
                "board shows every state, missing {state}: {board}"
            );
        }
        assert!(board.contains("first"), "board shows the item: {board}");

        // The derived index was materialised beside the item files.
        assert!(index_path(&repo.root).exists());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + spawned apg backlog list/board; run via cargo test-e2e"]
    fn list_and_board_reads_omit_the_rank_column() {
        let (repo, dir) = scratch_backlog("cli-rank-free");
        let item = BacklogItem {
            id: "pulled".into(),
            state: BacklogState::Now,
            rank: 1024,
            body: "pulled body".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        write_backlog_item(&dir, &item);

        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list.lines().next(),
            Some("id\tkind\tstate\tblocked\treason\tbody\tdepends-on"),
            "list headers the seven rank-free columns: {list}"
        );
        let row = list
            .lines()
            .find(|line| line.starts_with("pulled\t"))
            .unwrap_or_else(|| panic!("list serves the item: {list}"));
        assert_eq!(row, "pulled\t\tnow\t\t\tpulled body\t", "list row: {row}");
        let fields: Vec<&str> = row.split('\t').collect();
        assert_eq!(fields.len(), 7, "list row has seven fields: {row}");
        assert_eq!(
            fields[1], "",
            "a legacy item with no kind renders an empty kind cell: {row}"
        );
        assert_eq!(
            fields[2], "now",
            "the state cell follows the kind cell: {row}"
        );
        assert_eq!(
            (fields[3], fields[4]),
            ("", ""),
            "an unblocked item leaves the blocked and reason cells empty, never a rank: {row}"
        );
        assert_eq!(
            fields[6], "",
            "an item with no dependencies renders an empty depends-on cell: {row}"
        );
        assert!(
            !row.contains("1024"),
            "the sparse rank is not a list column: {row}"
        );

        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board
                .lines()
                .any(|line| line == "  pulled\t[]\tpulled body"),
            "board row is indented id, a bracketed kind tag (empty on a legacy item) and body, no rank field: {board}"
        );
        assert!(
            !board.contains("1024"),
            "the sparse rank is not a board field: {board}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn list_and_board_render_each_items_kind() {
        // `scratch_backlog` seeds the default `feature`/`defect`/`chore`/`spike`
        // definitions, so each kind below resolves.
        let (repo, _dir) = scratch_backlog("cli-kind-render");
        backlog_ok(
            &repo,
            &[
                "add",
                "first",
                "--kind",
                "feature",
                "--body",
                "first body",
                "--state",
                "next",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add",
                "second",
                "--kind",
                "defect",
                "--body",
                "second body",
                "--state",
                "next",
            ],
        );

        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list.lines().next(),
            Some("id\tkind\tstate\tblocked\treason\tbody\tdepends-on"),
            "list headers exactly the seven tab-separated columns: {list}"
        );
        // One row per item, its own kind in the second field — proven for both
        // items, so a render that dropped or fixed the kind cell fails twice.
        for (id, kind, body) in [
            ("first", "feature", "first body"),
            ("second", "defect", "second body"),
        ] {
            let row = list
                .lines()
                .find(|line| line.starts_with(&format!("{id}\t")))
                .unwrap_or_else(|| panic!("list serves {id}: {list}"));
            let fields: Vec<&str> = row.split('\t').collect();
            assert_eq!(fields.len(), 7, "list row has seven fields: {row}");
            assert_eq!(fields[0], id, "the id cell leads the row: {row}");
            assert_eq!(
                fields[1], kind,
                "the second field is the item's own kind: {row}"
            );
            assert_eq!(fields[2], "next", "the state follows the kind: {row}");
            assert_eq!(fields[5], body, "the body is the body field: {row}");
            assert_eq!(
                fields[6], "",
                "an item with no dependencies renders an empty depends-on cell: {row}"
            );
        }

        // The board tags each item's own kind inside its bucket, again per item.
        let board = backlog_ok(&repo, &["board"]);
        for (id, kind, body) in [
            ("first", "feature", "first body"),
            ("second", "defect", "second body"),
        ] {
            let tagged = format!("  {id}\t[{kind}]\t{body}");
            assert!(
                board.lines().any(|line| line == tagged),
                "the board tags {id} with its kind `{kind}` in its bucket: {board}"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn move_rebuckets_and_rewrites_only_the_moved_file() {
        let (repo, dir) = scratch_backlog("cli-move");
        write_backlog_item(&dir, &fixture_item("a", BacklogState::Later, 10));
        write_backlog_item(&dir, &fixture_item("b", BacklogState::Now, 100));
        write_backlog_item(&dir, &fixture_item("c", BacklogState::Now, 300));
        // A reason-bearing item: moving it to `done` is allowed.
        write_backlog_item(
            &dir,
            &lint_item("e", BacklogState::Next, 10, Some(BacklogReason::Merged)),
        );
        // Materialise a current index before the move.
        let _ = backlog_ok(&repo, &["list"]);

        let before = snapshot(&dir);
        backlog_ok(&repo, &["move", "a", "now", "--before", "c"]);

        let moved = reread_item(&repo, "a");
        assert_eq!(moved.state, BacklogState::Now);
        assert_eq!(moved.rank, 200, "the sparse rank slots between b and c");

        // Only a.md changed; every other item file is byte-identical.
        let after = snapshot(&dir);
        assert_ne!(after.get("a.md"), before.get("a.md"));
        for (name, content) in &before {
            if name != "a.md" {
                assert_eq!(after.get(name), Some(content), "{name} is byte-identical");
            }
        }

        let list = backlog_ok(&repo, &["list"]);
        let b = list.find("b\t\tnow").expect("b in now");
        let a = list.find("a\t\tnow").expect("a moved to now");
        let c = list.find("c\t\tnow").expect("c in now");
        assert!(b < a && a < c, "a slotted between b and c: {list}");

        // `doing` is claim-only: moving into it refuses and leaves the item put.
        let out = run_backlog(&repo, &["move", "a", "doing"]);
        assert!(!out.status.success(), "move a doing refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg project start a"),
            "the refusal names the claim: {err}"
        );
        assert_eq!(reread_item(&repo, "a").state, BacklogState::Now);

        // `done` requires a recorded reason: a reason-less item refuses the move
        // and stays put.
        let out = run_backlog(&repo, &["move", "a", "done"]);
        assert!(
            !out.status.success(),
            "move a done refuses without a recorded reason"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg backlog complete a") && err.contains("--merged|--dropped"),
            "the refusal names the reason-recording path: {err}"
        );
        assert_eq!(reread_item(&repo, "a").state, BacklogState::Now);

        // An item that already records a reason still moves to `done`.
        backlog_ok(&repo, &["move", "e", "done"]);
        let moved = reread_item(&repo, "e");
        assert_eq!(moved.state, BacklogState::Done);
        assert_eq!(moved.reason, Some(BacklogReason::Merged));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg backlog add/move; run via cargo test-e2e"]
    fn add_and_move_confirmations_state_position_not_rank() {
        let (repo, _dir) = scratch_backlog("cli-add-move-confirmation");

        // `add` into an empty bucket: position 1 of 1, no rank.
        let first = backlog_ok(
            &repo,
            &[
                "add", "first", "--kind", "feature", "--body", "First", "--state", "next",
            ],
        );
        assert!(
            first.contains("Added backlog item `first` to next at position 1 of 1"),
            "an empty-bucket add reports position 1 of 1: {first}"
        );
        let first_rank = reread_item(&repo, "first").rank;
        assert!(!first.contains("rank"), "the add says no `rank`: {first}");
        assert!(
            !first.contains(&first_rank.to_string()),
            "the add prints no rank value ({first_rank}): {first}"
        );

        // A second append: position 2 of 2.
        let second = backlog_ok(
            &repo,
            &[
                "add", "second", "--kind", "feature", "--body", "Second", "--state", "next",
            ],
        );
        assert!(
            second.contains("Added backlog item `second` to next at position 2 of 2"),
            "a second append reports position 2 of 2: {second}"
        );
        let second_rank = reread_item(&repo, "second").rank;
        assert!(!second.contains("rank"), "the add says no `rank`: {second}");
        assert!(
            !second.contains(&second_rank.to_string()),
            "the add prints no rank value ({second_rank}): {second}"
        );

        // An explicit `--rank` inserted between the two slots the item in the
        // middle: the *resulting position* (2 of 3), not its rank and not the
        // bucket end blindly.
        let between_rank = first_rank + (second_rank - first_rank) / 2;
        let between_rank_arg = between_rank.to_string();
        let between = backlog_ok(
            &repo,
            &[
                "add",
                "between",
                "--kind",
                "feature",
                "--body",
                "Between",
                "--state",
                "next",
                "--rank",
                &between_rank_arg,
            ],
        );
        assert!(
            between.contains("Added backlog item `between` to next at position 2 of 3"),
            "a mid-bucket insert reports its true position 2 of 3: {between}"
        );
        assert!(
            !between.contains("rank"),
            "the insert says no `rank`: {between}"
        );
        assert!(
            !between.contains(&between_rank_arg),
            "the insert prints no rank value ({between_rank}): {between}"
        );

        // Seed a destination bucket so the move lands between two neighbours.
        backlog_ok(
            &repo,
            &[
                "add", "now-a", "--kind", "feature", "--body", "Now A", "--state", "now",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add", "now-b", "--kind", "feature", "--body", "Now B", "--state", "now",
            ],
        );

        let moved = backlog_ok(&repo, &["move", "first", "now", "--before", "now-b"]);
        assert!(
            moved.contains("Moved backlog item `first` to now at position 2 of 3"),
            "the move reports its true destination position 2 of 3: {moved}"
        );
        let moved_rank = reread_item(&repo, "first").rank;
        assert!(!moved.contains("rank"), "the move says no `rank`: {moved}");
        assert!(
            !moved.contains(&moved_rank.to_string()),
            "the move prints no rank value ({moved_rank}): {moved}"
        );

        // The reported position is the destination bucket's served order:
        // `list` and `board` both place `first` between `now-a` and `now-b`.
        let list = backlog_ok(&repo, &["list"]);
        let now_a = list.find("now-a\tfeature\tnow").expect("now-a in now");
        let first_now = list
            .find("first\tfeature\tnow")
            .expect("first moved to now");
        let now_b = list.find("now-b\tfeature\tnow").expect("now-b in now");
        assert!(
            now_a < first_now && first_now < now_b,
            "list serves first at position 2 of the now bucket: {list}"
        );
        let board = backlog_ok(&repo, &["board"]);
        let now_a = board.find("now-a").expect("now-a on the board");
        let first_now = board.find("first").expect("first on the board");
        let now_b = board.find("now-b").expect("now-b on the board");
        assert!(
            now_a < first_now && first_now < now_b,
            "board serves first at position 2 of the now bucket: {board}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn rm_deletes_the_file_and_drops_the_row() {
        let repo = cli_repo("cli-rm");
        backlog_ok(
            &repo,
            &["add", "keep", "--kind", "feature", "--body", "keep me"],
        );
        backlog_ok(
            &repo,
            &["add", "gone", "--kind", "feature", "--body", "remove me"],
        );
        assert!(backlog_item_path(&repo, "gone").is_file());
        assert!(backlog_ok(&repo, &["list"]).contains("gone"));

        backlog_ok(&repo, &["rm", "gone"]);
        assert!(
            !backlog_item_path(&repo, "gone").exists(),
            "the item file is deleted"
        );
        let list = backlog_ok(&repo, &["list"]);
        assert!(
            !list.contains("gone"),
            "the deleted item's index row is dropped: {list}"
        );
        assert!(list.contains("keep"));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn update_edits_body_and_metadata() {
        let repo = cli_repo("cli-update");
        backlog_ok(
            &repo,
            &[
                "add", "task", "--kind", "feature", "--body", "original", "--state", "later",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "update",
                "task",
                "--body",
                "revised body",
                "--state",
                "now",
                "--rank",
                "7",
            ],
        );
        let item = reread_item(&repo, "task");
        assert_eq!(item.body, "revised body");
        assert_eq!(item.state, BacklogState::Now);
        assert_eq!(item.rank, 7);

        // `doing` is claim-only: `update --state doing` refuses and leaves it put.
        let out = run_backlog(&repo, &["update", "task", "--state", "doing"]);
        assert!(!out.status.success(), "update --state doing refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg project start task"),
            "the refusal names the claim: {err}"
        );
        let item = reread_item(&repo, "task");
        assert_eq!(item.state, BacklogState::Now);
        assert_eq!(item.body, "revised body");

        // `done` requires a recorded reason: `update --state done` refuses and
        // leaves the item untouched.
        let out = run_backlog(&repo, &["update", "task", "--state", "done"]);
        assert!(!out.status.success(), "update --state done refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg backlog complete task") && err.contains("--merged|--dropped"),
            "the refusal names the reason-recording path: {err}"
        );
        let item = reread_item(&repo, "task");
        assert_eq!(item.state, BacklogState::Now);
        assert_eq!(item.body, "revised body");

        assert!(backlog_ok(&repo, &["list"]).contains("revised body"));
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn add_and_update_write_depends_on() {
        let repo = cli_repo("cli-depends-on");
        for id in ["a", "b", "c"] {
            backlog_ok(
                &repo,
                &["add", id, "--kind", "feature", "--body", "dependency"],
            );
        }
        // The `depends-on:` lines the item file carries, joined: a second line
        // would show up here, so one line is pinned exactly.
        let depends_on_lines = |id: &str| -> String {
            std::fs::read_to_string(backlog_item_path(&repo, id))
                .unwrap()
                .lines()
                .filter(|line| line.starts_with("depends-on:"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // `--depends-on` repeats: the ids land as one comma-separated line.
        backlog_ok(
            &repo,
            &[
                "add",
                "spread",
                "--kind",
                "feature",
                "--body",
                "x",
                "--depends-on",
                "a",
                "--depends-on",
                "b",
            ],
        );
        assert_eq!(depends_on_lines("spread"), "depends-on: a, b");

        // One flag carrying the comma-separated list writes the same ids.
        backlog_ok(
            &repo,
            &[
                "add",
                "comma",
                "--kind",
                "feature",
                "--body",
                "x",
                "--depends-on",
                "a,b",
            ],
        );
        assert_eq!(depends_on_lines("comma"), "depends-on: a, b");

        // `update --depends-on` replaces the list, never appends to it.
        backlog_ok(&repo, &["update", "spread", "--depends-on", "c"]);
        assert_eq!(depends_on_lines("spread"), "depends-on: c");

        // An update without the flag leaves the line byte-identical.
        let before = depends_on_lines("spread");
        backlog_ok(&repo, &["update", "spread", "--body", "revised"]);
        assert_eq!(depends_on_lines("spread"), before);

        // Every list row carries its own full depends-on list in the last cell,
        // comma-space joined in the item's own order and empty when it has none.
        let list = backlog_ok(&repo, &["list"]);
        for (id, expected_depends_on) in [
            ("a", ""),
            ("b", ""),
            ("c", ""),
            ("spread", "c"),
            ("comma", "a, b"),
        ] {
            let row = list
                .lines()
                .find(|line| line.starts_with(&format!("{id}\t")))
                .unwrap_or_else(|| panic!("list serves {id}: {list}"));
            let fields: Vec<&str> = row.split('\t').collect();
            assert_eq!(fields.len(), 7, "list row for {id} has seven fields: {row}");
            assert_eq!(
                fields[6], expected_depends_on,
                "the depends-on cell for {id} carries its full list: {row}"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn list_and_board_mark_blocked_items() {
        let (repo, _dir) = scratch_backlog("cli-blocked-reads");
        backlog_ok(
            &repo,
            &[
                "add", "dep", "--kind", "feature", "--body", "dep body", "--state", "now",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add",
                "blocked",
                "--kind",
                "feature",
                "--body",
                "blocked body",
                "--state",
                "now",
                "--depends-on",
                "dep",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add",
                "free",
                "--kind",
                "feature",
                "--body",
                "free body",
                "--state",
                "now",
            ],
        );

        // Both reads render an unstarted item with an unfinished dependency
        // without any blocked marker.
        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list.lines().next(),
            Some("id\tkind\tstate\tblocked\treason\tbody\tdepends-on"),
            "list headers the seven columns: {list}"
        );
        let blocked_row = list
            .lines()
            .find(|line| line.starts_with("blocked\t"))
            .unwrap_or_else(|| panic!("list serves the blocked item: {list}"));
        assert_eq!(
            blocked_row, "blocked\tfeature\tnow\t\t\tblocked body\tdep",
            "an unstarted item with an unfinished dependency leaves both middle cells empty and carries its full depends-on list: {blocked_row}"
        );
        let free_row = list
            .lines()
            .find(|line| line.starts_with("free\t"))
            .unwrap_or_else(|| panic!("list serves the unblocked item: {list}"));
        assert_eq!(
            free_row, "free\tfeature\tnow\t\t\tfree body\t",
            "an unblocked row leaves both middle cells empty and its depends-on cell empty: {free_row}"
        );

        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board
                .lines()
                .any(|line| line == "  blocked\t[feature]\tblocked body"),
            "the board renders no blocked suffix on an unstarted item: {board}"
        );
        assert!(
            board
                .lines()
                .any(|line| line == "  free\t[feature]\tfree body"),
            "an unblocked board row has no blocked cell: {board}"
        );

        // Completing the dependency leaves the unstarted item's cells empty on
        // the next read, rewriting only the dependency's own file.
        let blocked_before = std::fs::read_to_string(backlog_item_path(&repo, "blocked")).unwrap();
        backlog_ok(&repo, &["complete", "dep", "--merged"]);
        assert_eq!(reread_item(&repo, "dep").state, BacklogState::Done);
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "blocked")).unwrap(),
            blocked_before,
            "the dependent's file is never touched by its target's completion"
        );
        assert_eq!(
            reread_item(&repo, "blocked").depends_on,
            vec!["dep".to_string()],
            "the dependency edge stays recorded"
        );

        let list = backlog_ok(&repo, &["list"]);
        let blocked_row = list
            .lines()
            .find(|line| line.starts_with("blocked\t"))
            .unwrap_or_else(|| panic!("list serves the blocked item: {list}"));
        assert_eq!(
            blocked_row, "blocked\tfeature\tnow\t\t\tblocked body\tdep",
            "a completed dependency clears the list's cells while the depends-on list stays full: {blocked_row}"
        );
        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board
                .lines()
                .any(|line| line == "  blocked\t[feature]\tblocked body"),
            "a completed dependency clears the board's cell: {board}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn dependency_refusals_cover_self_edge_cycle_and_dependents_delete() {
        let (repo, dir) = scratch_backlog("cli-depends-on-refusals");

        // A self-edge is refused before anything is written.
        let out = run_backlog(
            &repo,
            &[
                "add",
                "x",
                "--kind",
                "feature",
                "--body",
                "x",
                "--depends-on",
                "x",
            ],
        );
        assert!(!out.status.success(), "a self-edge add is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("backlog item `x` cannot depend on itself"),
            "the refusal names the self-edge: {err}"
        );
        assert!(
            !backlog_item_path(&repo, "x").exists(),
            "a refused add writes no item file"
        );

        // A dangling id is accepted at write, but closing the loop over it is
        // refused and leaves the updated item's file byte-identical.
        backlog_ok(&repo, &["add", "b", "--kind", "feature", "--body", "b"]);
        backlog_ok(
            &repo,
            &[
                "add",
                "a",
                "--kind",
                "feature",
                "--body",
                "a",
                "--depends-on",
                "b",
            ],
        );
        let b_before = std::fs::read_to_string(backlog_item_path(&repo, "b")).unwrap();
        let out = run_backlog(&repo, &["update", "b", "--depends-on", "a"]);
        assert!(!out.status.success(), "a cycle-forming update is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("backlog item `b` would form a dependency cycle"),
            "the refusal names the cycle: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "b")).unwrap(),
            b_before,
            "a refused update leaves the item file byte-identical"
        );

        // `rm` refuses while another item still waits on the target.
        backlog_ok(
            &repo,
            &[
                "add",
                "dependent",
                "--kind",
                "feature",
                "--body",
                "dependent",
                "--depends-on",
                "a",
            ],
        );
        let out = run_backlog(&repo, &["rm", "a"]);
        assert!(!out.status.success(), "a depended-on delete is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`dependent`"),
            "the refusal names the dependent: {err}"
        );
        assert!(
            backlog_item_path(&repo, "a").is_file(),
            "the refused delete keeps the item file"
        );

        // The escape hatch: clearing the dependent's list drops its
        // `depends-on:` line, so nothing derives a blocked reason for it, and
        // the former target deletes.
        backlog_ok(&repo, &["update", "dependent", "--no-depends-on"]);
        let cleared_text = std::fs::read_to_string(backlog_item_path(&repo, "dependent")).unwrap();
        assert!(
            !cleared_text
                .lines()
                .any(|line| line.starts_with("depends-on:")),
            "the cleared item carries no `depends-on:` line: {cleared_text}"
        );
        let cleared = reread_item(&repo, "dependent");
        assert!(cleared.depends_on.is_empty());
        assert!(
            unfinished_depends_on(&cleared, &load_dir(&dir).unwrap()).is_empty(),
            "no dependency is unfinished once the list is cleared"
        );

        backlog_ok(&repo, &["rm", "a"]);
        assert!(
            !backlog_item_path(&repo, "a").exists(),
            "the former target's file is deleted"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn no_depends_on_refuses_a_supplied_value_and_the_combined_flag() {
        let (repo, _dir) = scratch_backlog("cli-no-depends-on-refusals");
        // `dependent` genuinely governs `a`, so the positive path has a
        // `depends-on:` line to clear.
        backlog_ok(
            &repo,
            &["add", "a", "--kind", "feature", "--body", "dependency"],
        );
        backlog_ok(
            &repo,
            &[
                "add",
                "dependent",
                "--kind",
                "feature",
                "--body",
                "dependent",
                "--depends-on",
                "a",
            ],
        );
        let before = std::fs::read_to_string(backlog_item_path(&repo, "dependent")).unwrap();
        assert!(
            before.lines().any(|line| line.starts_with("depends-on:")),
            "the fixture carries a `depends-on:` line to clear: {before}"
        );

        // A supplied value is refused, and the item file is untouched.
        let out = run_backlog(&repo, &["update", "dependent", "--no-depends-on=x"]);
        assert!(
            !out.status.success(),
            "a supplied --no-depends-on value is refused"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--no-depends-on takes no value"), "{err}");
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "dependent")).unwrap(),
            before,
            "the refused value leaves the item file byte-identical"
        );

        // The flag combined with `--depends-on` is refused, and the file is
        // untouched.
        let out = run_backlog(
            &repo,
            &[
                "update",
                "dependent",
                "--no-depends-on",
                "--depends-on",
                "a",
            ],
        );
        assert!(!out.status.success(), "the combined flags are refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("--no-depends-on cannot be combined with --depends-on"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "dependent")).unwrap(),
            before,
            "the refused combination leaves the item file byte-identical"
        );

        // The flag alone is not simply always refused: it clears the list, so
        // the item carries no `depends-on:` line afterwards.
        backlog_ok(&repo, &["update", "dependent", "--no-depends-on"]);
        assert!(reread_item(&repo, "dependent").depends_on.is_empty());
        let cleared = std::fs::read_to_string(backlog_item_path(&repo, "dependent")).unwrap();
        assert!(
            !cleared.lines().any(|line| line.starts_with("depends-on:")),
            "the cleared item carries no `depends-on:` line: {cleared}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg; run via cargo test-e2e"]
    fn project_start_refuses_a_blocked_item() {
        // A durable, scanned main checkout with the dependency already queued:
        // `project start` seeds the branch from main's scan, so main must be
        // fresh — the seed commits below are backlog-only, which the freshness
        // key ignores.
        let repo = durable_scanned_repo("cli-start-blocked", "dep", "now");
        backlog_ok(
            &repo,
            &[
                "add",
                "blocked",
                "--kind",
                "feature",
                "--body",
                "blocked body",
                "--state",
                "now",
                "--depends-on",
                "dep",
            ],
        );
        repo.commit_all("seed the blocked item");
        let wt = repo.project_worktree_dir("blocked");

        // While `dep` is unfinished the claim refuses, naming it, before any
        // branch, worktree or registry row exists.
        let out = run_apg(&repo, &["project", "start", "blocked"]);
        assert!(!out.status.success(), "a blocked claim is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`blocked`") && err.contains("`dep`") && err.contains("unfinished"),
            "the refusal names the unfinished dependency: {err}"
        );
        assert!(
            !wt.exists(),
            "a refused start creates no worktree: {}",
            wt.display()
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("blocked")
                .unwrap()
                .is_none(),
            "a refused start registers no project row"
        );

        // `complete` takes exactly one of `--merged`/`--dropped` (there is no
        // `--reason` flag); completing the dependency unblocks the claim. The
        // durable queue edit is committed so the main checkout stays clean.
        backlog_ok(&repo, &["complete", "dep", "--merged"]);
        assert_eq!(reread_item(&repo, "dep").state, BacklogState::Done);
        repo.commit_all("complete the dependency");

        // The same start now claims `blocked`: it prints the worktree path and
        // records the claim in the item file — `doing.active`, with no bucket
        // line written by the claim.
        let started = apg_ok(&repo, &["project", "start", "blocked"]);
        // `project start` prints the canonical main-checkout path; resolve the
        // fixture root the same way to compare.
        let claimed_wt = std::fs::canonicalize(&repo.root)
            .unwrap()
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("blocked");
        let stdout = String::from_utf8_lossy(&started.stdout);
        assert!(
            stdout.contains(claimed_wt.to_str().unwrap()),
            "start prints the worktree path: {stdout}"
        );
        assert!(wt.is_dir(), "the started project's worktree exists");
        let item = reread_item(&repo, "blocked");
        assert_eq!(
            item.state,
            BacklogState::Doing,
            "the item is claimed as doing"
        );
        let claimed_text = std::fs::read_to_string(backlog_item_path(&repo, "blocked")).unwrap();
        assert!(
            !claimed_text.lines().any(|line| line.starts_with("bucket:")),
            "the claim writes no bucket line: {claimed_text}"
        );
        assert_eq!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("blocked")
                .unwrap()
                .expect("the claim registers the project")
                .worktree,
            claimed_wt,
            "the project row points at the claimed worktree"
        );

        // Leave no registered project behind for the rest of the suite.
        apg_ok(&repo, &["project", "delete", "blocked"]);
        assert!(!wt.exists(), "the deleted project's worktree is removed");
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("blocked")
                .unwrap()
                .is_none(),
            "the deleted project's row is removed"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn promote_advances_one_state() {
        let (repo, dir) = scratch_backlog("cli-promote");
        backlog_ok(
            &repo,
            &[
                "add",
                "p",
                "--kind",
                "feature",
                "--body",
                "promote me",
                "--state",
                "later",
            ],
        );
        backlog_ok(&repo, &["promote", "p"]);
        assert_eq!(reread_item(&repo, "p").state, BacklogState::Next);
        backlog_ok(&repo, &["promote", "p"]);
        assert_eq!(reread_item(&repo, "p").state, BacklogState::Now);
        // The now → doing crossing is claim-only: promote refuses it.
        let out = run_backlog(&repo, &["promote", "p"]);
        assert!(!out.status.success(), "the now → doing crossing refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg project start p"),
            "the refusal names the claim: {err}"
        );
        assert_eq!(reread_item(&repo, "p").state, BacklogState::Now);

        // The doing → done crossing also requires a recorded reason: a
        // hand-edited reason-less doing item refuses to promote.
        write_doing_item(&dir, "q", 10);
        let out = run_backlog(&repo, &["promote", "q"]);
        assert!(
            !out.status.success(),
            "the doing → done crossing refuses without a reason"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg backlog complete q") && err.contains("--merged|--dropped"),
            "the refusal names the reason-recording path: {err}"
        );
        assert_eq!(reread_item(&repo, "q").state, BacklogState::Doing);

        // A hand-edited item that already records a reason still promotes into
        // `done`.
        write_backlog_item(
            &dir,
            &lint_item("r", BacklogState::Doing, 20, Some(BacklogReason::Merged)),
        );
        backlog_ok(&repo, &["promote", "r"]);
        assert_eq!(reread_item(&repo, "r").state, BacklogState::Done);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn complete_lands_done_without_a_reason() {
        let (repo, dir) = scratch_backlog("cli-complete");
        // A hand-edited `doing` item: the claim is the only CLI path into it.
        // It carries a defined `feature` kind so the later lint stays clean.
        write_backlog_item(&dir, &lint_item("done-me", BacklogState::Doing, 10, None));

        // `complete` requires exactly one reason flag: a bare completion refuses
        // before any write, so the item stays `doing`.
        let out = run_backlog(&repo, &["complete", "done-me"]);
        assert!(!out.status.success(), "a bare complete refuses");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("--merged|--dropped"),
            "the refusal names the required flags: {err}"
        );
        assert_eq!(reread_item(&repo, "done-me").state, BacklogState::Doing);

        // Both flags refuse too — exactly one reason is required.
        let out = run_backlog(&repo, &["complete", "done-me", "--merged", "--dropped"]);
        assert!(!out.status.success(), "both reason flags refuse");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--merged|--dropped"),
            "the both-flag refusal names the flags"
        );

        // `--merged` records the reason and lands it in `done`.
        backlog_ok(&repo, &["complete", "done-me", "--merged"]);
        let item = reread_item(&repo, "done-me");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(
            item.reason,
            Some(BacklogReason::Merged),
            "--merged records `reason: merged`"
        );

        // A recorded completion is not a lint finding.
        assert!(
            backlog_ok(&repo, &["lint"]).contains("no inconsistencies"),
            "a done item with a recorded reason lints clean"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn move_and_promote_refuse_a_done_source() {
        let (repo, _dir) = scratch_backlog("cli-done-terminal");
        backlog_ok(
            &repo,
            &[
                "add",
                "finished",
                "--kind",
                "feature",
                "--body",
                "already landed",
                "--state",
                "now",
            ],
        );
        backlog_ok(&repo, &["complete", "finished", "--merged"]);
        let item = reread_item(&repo, "finished");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(item.reason, Some(BacklogReason::Merged));

        for (verb, out) in [
            ("move", run_backlog(&repo, &["move", "finished", "now"])),
            ("promote", run_backlog(&repo, &["promote", "finished"])),
        ] {
            assert!(!out.status.success(), "{verb} refuses a done source");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("`finished`"),
                "{verb} refusal names the item: {err}"
            );
            assert!(
                err.contains("`done` is terminal"),
                "{verb} refusal names terminal done: {err}"
            );
            assert!(
                err.contains("keep it finished") && err.contains("add a new item"),
                "{verb} refusal names the keep-finished and add-new paths: {err}"
            );
            let item = reread_item(&repo, "finished");
            assert_eq!(
                item.state,
                BacklogState::Done,
                "{verb} leaves the item done"
            );
            assert_eq!(item.reason, Some(BacklogReason::Merged));
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn update_state_refuses_a_done_source() {
        let (repo, _dir) = scratch_backlog("cli-update-done-terminal");
        backlog_ok(
            &repo,
            &[
                "add",
                "finished",
                "--kind",
                "feature",
                "--body",
                "already landed",
                "--state",
                "now",
            ],
        );
        backlog_ok(&repo, &["complete", "finished", "--merged"]);
        let item = reread_item(&repo, "finished");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(item.reason, Some(BacklogReason::Merged));

        for state in ["later", "next", "now"] {
            let out = run_backlog(&repo, &["update", "finished", "--state", state]);
            assert!(
                !out.status.success(),
                "update --state {state} refuses a done source"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("`finished`"),
                "update --state {state} refusal names the item: {err}"
            );
            assert!(
                err.contains("`done` is terminal"),
                "update --state {state} refusal names terminal done: {err}"
            );
            assert!(
                err.contains("keep it finished") && err.contains("add a new item"),
                "update --state {state} refusal names the keep-finished and add-new paths: {err}"
            );
            let item = reread_item(&repo, "finished");
            assert_eq!(
                item.state,
                BacklogState::Done,
                "update --state {state} leaves the item done"
            );
            assert_eq!(item.reason, Some(BacklogReason::Merged));
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn complete_lands_done_from_any_state() {
        let (repo, _dir) = scratch_backlog("cli-complete-any-state");
        for (id, state) in [
            ("from-later", "later"),
            ("from-next", "next"),
            ("from-now", "now"),
        ] {
            backlog_ok(
                &repo,
                &[
                    "add", id, "--kind", "feature", "--body", "land me", "--state", state,
                ],
            );
            backlog_ok(&repo, &["complete", id, "--merged"]);
            let item = reread_item(&repo, id);
            assert_eq!(
                item.state,
                BacklogState::Done,
                "{id} lands in done from {state}"
            );
            assert_eq!(
                item.reason,
                Some(BacklogReason::Merged),
                "{id} keeps the merged reason recorded from {state}"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem/CLI; run via cargo test-e2e"]
    fn complete_dropped_records_the_reason_and_keeps_the_item_on_the_board() {
        let (repo, dir) = scratch_backlog("cli-complete-dropped");
        backlog_ok(
            &repo,
            &[
                "add", "dropped", "--kind", "feature", "--body", "abandon", "--state", "next",
                "--rank", "10",
            ],
        );
        // A hand-edited `done` item with no recorded reason: the only way a
        // reason-less terminal item now exists (the CLI refuses to write one).
        write_item(
            &dir,
            "bare",
            "---\nstate: done\nrank: 20\nkind: feature\n---\nbare body\n",
        );

        // `--dropped` records the abandonment reason and leaves the item in
        // `done` on the board (the file stays; the board includes `done`).
        backlog_ok(&repo, &["complete", "dropped", "--dropped"]);
        let item = reread_item(&repo, "dropped");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(
            item.reason,
            Some(BacklogReason::Dropped),
            "--dropped records `reason: dropped`"
        );
        assert!(
            backlog_item_path(&repo, "dropped").is_file(),
            "a dropped item stays on the board"
        );
        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list.lines().next().unwrap(),
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
            "list prints the seven-column header"
        );
        // A `done` item renders compactly: the completion reason `--dropped`
        // recorded sits in the `reason` cell with an empty body cell, while an
        // unblocked item's blocked cell stays empty.
        let row = list
            .lines()
            .find(|line| line.starts_with("dropped\t"))
            .unwrap_or_else(|| panic!("list serves the dropped item: {list}"));
        assert_eq!(
            row, "dropped\tfeature\tdone\t\tdropped\t\t",
            "the compact done row carries the completion reason, an empty body and an empty depends-on cell: {row}"
        );
        let full = backlog_ok(&repo, &["list", "--full"]);
        assert_eq!(
            full.lines()
                .find(|line| line.starts_with("dropped\t"))
                .unwrap_or_else(|| panic!("list --full serves the dropped item: {full}")),
            "dropped\tfeature\tdone\t\t\tabandon\t",
            "--full restores the full row with the body in the body cell"
        );
        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board.lines().any(|line| line == "done") && board.contains("dropped"),
            "the dropped item sits in the done bucket: {board}"
        );

        // A hand-edited done item with no recorded reason is a lint finding,
        // while the explicitly dropped item is clean.
        let out = run_backlog(&repo, &["lint"]);
        assert!(
            !out.status.success(),
            "the hand-edited reason-less done item is an unrecorded-completion finding"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("bare") && err.contains("done without a recorded completion reason"),
            "{err}"
        );
        assert!(
            !err.contains("dropped"),
            "the explicit drop is not a finding: {err}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg backlog list/board; run via cargo test-e2e"]
    fn done_item_renders_compactly_by_default_and_full_under_full() {
        let (repo, dir) = scratch_backlog("cli-compact-done");
        // Non-done rows: a plain next item and a blocked next item, both with
        // multi-line prose to prove their escaped full rows stay byte-identical.
        write_item(
            &dir,
            "open-next",
            "---\nstate: next\nrank: 10\nkind: feature\n---\nnext body line one\nnext body line two\n",
        );
        write_item(
            &dir,
            "blocked-next",
            "---\nstate: next\nrank: 20\nkind: feature\ndepends-on: open-next\n---\nblocked next body\n",
        );
        // Done items: merged prose spanning two lines, dropped, a legacy
        // reason-less done item, and a done item still blocked on an unfinished
        // dependency (the blocked marker stays while the `blocked by` text goes).
        write_item(
            &dir,
            "done-merged",
            "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\nmerged body line one\nsecond line\n",
        );
        write_item(
            &dir,
            "done-dropped",
            "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndropped body\n",
        );
        write_item(
            &dir,
            "bare-done",
            "---\nstate: done\nrank: 30\nkind: feature\n---\nbare body\n",
        );
        write_item(
            &dir,
            "done-blocked",
            "---\nstate: done\nrank: 40\nkind: feature\nreason: merged\ndepends-on: open-next\n---\ndone blocked body\n",
        );

        let before = snapshot(&dir);

        let list = backlog_ok(&repo, &["list"]);
        let expected_list = concat!(
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on\n",
            "open-next\tfeature\tnext\t\t\tnext body line one\\nnext body line two\t\n",
            "blocked-next\tfeature\tnext\t\t\tblocked next body\topen-next\n",
            "done-merged\tfeature\tdone\t\tmerged\t\t\n",
            "done-dropped\tfeature\tdone\t\tdropped\t\t\n",
            "bare-done\tfeature\tdone\t\t\t\t\n",
            "done-blocked\tfeature\tdone\tblocked\tmerged\t\topen-next\n",
        );
        assert_eq!(
            list, expected_list,
            "list renders compact done rows (reason in `reason`, empty body) and leaves non-done rows unchanged apart from the full depends-on cell: {list}"
        );
        assert_eq!(
            list.lines()
                .find(|line| line.starts_with("bare-done\t"))
                .unwrap_or_else(|| panic!("list serves the legacy done item: {list}")),
            "bare-done\tfeature\tdone\t\t\t\t",
            "a legacy reason-less done row carries an empty completion reason"
        );

        let list_full = backlog_ok(&repo, &["list", "--full"]);
        let expected_list_full = concat!(
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on\n",
            "open-next\tfeature\tnext\t\t\tnext body line one\\nnext body line two\t\n",
            "blocked-next\tfeature\tnext\t\t\tblocked next body\topen-next\n",
            "done-merged\tfeature\tdone\t\t\tmerged body line one\\nsecond line\t\n",
            "done-dropped\tfeature\tdone\t\t\tdropped body\t\n",
            "bare-done\tfeature\tdone\t\t\tbare body\t\n",
            "done-blocked\tfeature\tdone\tblocked\tblocked by open-next\tdone blocked body\topen-next\n",
        );
        assert_eq!(
            list_full, expected_list_full,
            "list --full restores the exact previous full row for every item: {list_full}"
        );
        let list_non_done = |out: &str| -> Vec<String> {
            out.lines()
                .filter(|line| line.split('\t').nth(2) != Some("done"))
                .map(str::to_string)
                .collect()
        };
        assert_eq!(
            list_non_done(&list),
            list_non_done(&list_full),
            "non-done list rows are byte-identical with and without --full"
        );

        let board = backlog_ok(&repo, &["board"]);
        let expected_board = concat!(
            "later\n",
            "next\n",
            "  open-next\t[feature]\tnext body line one\\nnext body line two\n",
            "  blocked-next\t[feature]\tblocked next body\n",
            "now\n",
            "doing\n",
            "done\n",
            "  done-merged\t[feature]\tmerged\n",
            "  done-dropped\t[feature]\tdropped\n",
            "  bare-done\t[feature]\t\n",
            "  done-blocked\t[feature]\tmerged\tblocked by open-next\n",
        );
        assert_eq!(
            board, expected_board,
            "board renders compact done rows (`reason` in place of the body) and leaves non-done rows unchanged: {board}"
        );

        let board_full = backlog_ok(&repo, &["board", "--full"]);
        let expected_board_full = concat!(
            "later\n",
            "next\n",
            "  open-next\t[feature]\tnext body line one\\nnext body line two\n",
            "  blocked-next\t[feature]\tblocked next body\n",
            "now\n",
            "doing\n",
            "done\n",
            "  done-merged\t[feature]\tmerged body line one\\nsecond line\n",
            "  done-dropped\t[feature]\tdropped body\n",
            "  bare-done\t[feature]\tbare body\n",
            "  done-blocked\t[feature]\tdone blocked body\tblocked by open-next\n",
        );
        assert_eq!(
            board_full, expected_board_full,
            "board --full restores the exact previous full row for every item: {board_full}"
        );
        let board_non_done = |out: &str| -> Vec<String> {
            out.split("\ndone\n")
                .next()
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        };
        assert_eq!(
            board_non_done(&board),
            board_non_done(&board_full),
            "non-done board rows are byte-identical with and without --full"
        );

        for args in [
            ["list", "--bogus"],
            ["board", "--bogus"],
            ["list", "--full=yes"],
            ["board", "--full=yes"],
        ] {
            let out = run_backlog(&repo, &args);
            assert!(
                !out.status.success(),
                "apg backlog {args:?} must be refused, not render the queue"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            let expected = if args[1].starts_with("--full=") {
                "--full takes no value"
            } else {
                "unexpected argument `--bogus`"
            };
            assert!(
                err.contains(expected),
                "apg backlog {args:?} names the refusal `{expected}`: {err}"
            );
        }

        assert_eq!(
            snapshot(&dir),
            before,
            "a compact (or --full) read never rewrites an item file"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg backlog list/board; run via cargo test-e2e"]
    fn durable_and_local_render_the_same_compact_done_rows() {
        let (durable, durable_dir) = scratch_backlog("compact-done-durable");
        let (local, local_dir) = scratch_backlog("compact-done-local");
        set_durable(&durable, true);
        assert_eq!(
            config_json(&durable)["durable"].as_bool(),
            Some(true),
            "the durable fixture commits durable mode"
        );
        assert_eq!(
            config_json(&local)["durable"].as_bool(),
            None,
            "the local fixture leaves durable unset"
        );

        // The same item files in both queues: open, merged, dropped, legacy
        // reason-less done, and a done item still blocked on open.
        let items: [(&str, &str); 5] = [
            (
                "open-next",
                "---\nstate: next\nrank: 10\nkind: feature\n---\nnext body line one\nnext body line two\n",
            ),
            (
                "done-merged",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\nmerged body line one\nsecond line\n",
            ),
            (
                "done-dropped",
                "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndropped body\n",
            ),
            (
                "bare-done",
                "---\nstate: done\nrank: 30\nkind: feature\n---\nbare body\n",
            ),
            (
                "done-blocked",
                "---\nstate: done\nrank: 40\nkind: feature\nreason: merged\ndepends-on: open-next\n---\ndone blocked body\n",
            ),
        ];
        for (id, content) in items {
            write_item(&durable_dir, id, content);
            write_item(&local_dir, id, content);
        }
        let durable_before = snapshot(&durable_dir);
        let local_before = snapshot(&local_dir);
        assert_eq!(
            durable_before, local_before,
            "both queues hold the same item files"
        );

        let list = backlog_ok(&durable, &["list"]);
        assert_eq!(
            list,
            backlog_ok(&local, &["list"]),
            "list renders the same compact done rows in durable and local mode"
        );
        assert!(
            list.contains("done-merged\tfeature\tdone\t\tmerged\t\t\n")
                && list.contains("done-dropped\tfeature\tdone\t\tdropped\t\t\n")
                && list.contains("bare-done\tfeature\tdone\t\t\t\t\n")
                && list.contains("done-blocked\tfeature\tdone\tblocked\tmerged\t\topen-next\n"),
            "done rows are compact by default: {list}"
        );

        let board = backlog_ok(&durable, &["board"]);
        assert_eq!(
            board,
            backlog_ok(&local, &["board"]),
            "board renders the same compact done rows in durable and local mode"
        );
        assert!(
            board.contains("  done-merged\t[feature]\tmerged\n")
                && board.contains("  done-dropped\t[feature]\tdropped\n")
                && board.contains("  bare-done\t[feature]\t\n")
                && board.contains("  done-blocked\t[feature]\tmerged\tblocked by open-next\n"),
            "done board rows are compact by default: {board}"
        );

        let list_full = backlog_ok(&durable, &["list", "--full"]);
        assert_eq!(
            list_full,
            backlog_ok(&local, &["list", "--full"]),
            "list --full expands identically in durable and local mode"
        );
        assert!(
            list_full
                .contains("done-merged\tfeature\tdone\t\t\tmerged body line one\\nsecond line\t\n"),
            "--full restores the full list row: {list_full}"
        );

        let board_full = backlog_ok(&durable, &["board", "--full"]);
        assert_eq!(
            board_full,
            backlog_ok(&local, &["board", "--full"]),
            "board --full expands identically in durable and local mode"
        );
        assert!(
            board_full.contains("  done-merged\t[feature]\tmerged body line one\\nsecond line\n"),
            "--full restores the full board row: {board_full}"
        );

        assert_eq!(
            snapshot(&durable_dir),
            durable_before,
            "a compact read leaves the durable item files unchanged"
        );
        assert_eq!(
            snapshot(&local_dir),
            local_before,
            "a compact read leaves the local item files unchanged"
        );

        testutil::remove(&durable);
        testutil::remove(&local);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb + spawned apg; run via cargo test-e2e"]
    fn sync_and_rebuild_rederive_the_index() {
        let (repo, dir) = scratch_backlog("cli-sync-rebuild");
        // Write the item files directly: no index exists yet.
        write_backlog_item(&dir, &fixture_item("a", BacklogState::Next, 10));
        write_backlog_item(&dir, &fixture_item("b", BacklogState::Later, 10));

        // `sync` derives the index from the files.
        let out = backlog_ok(&repo, &["sync"]);
        assert!(out.contains("2 item(s)"), "sync reports the count: {out}");
        let list = backlog_ok(&repo, &["list"]);
        assert!(list.contains("a\t\tnext"));
        assert!(list.contains("b\t\tlater"));

        // A direct deletion plus `rebuild` drops the row: a deletion does not
        // advance the newest item mtime, so the forced rebuild is the path.
        std::fs::remove_file(dir.join("b.md")).unwrap();
        let out = backlog_ok(&repo, &["rebuild"]);
        assert!(
            out.contains("1 item(s)"),
            "rebuild reports the count: {out}"
        );
        let list = backlog_ok(&repo, &["list"]);
        assert!(list.contains("a\t\tnext"));
        assert!(
            !list.contains("b\t\tlater"),
            "rebuild drops the deleted row: {list}"
        );

        // A read-triggered rebuild reflects a deletion too. Add a third item
        // out of band and let a `list` index it, then delete it: the very next
        // `list` re-derives the index with no `rebuild`/`sync` in between.
        write_backlog_item(&dir, &fixture_item("c", BacklogState::Next, 20));
        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("c\t\tnext"),
            "the added item is served: {list}"
        );
        std::fs::remove_file(dir.join("c.md")).unwrap();
        let list = backlog_ok(&repo, &["list"]);
        assert!(list.contains("a\t\tnext"));
        assert!(
            !list.contains("c\t\tnext"),
            "a read-triggered rebuild drops the deleted row: {list}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb registry + spawned apg; run via cargo test-e2e"]
    fn lint_reports_each_inconsistency_then_a_clean_queue() {
        let (repo, dir) = scratch_backlog("cli-lint");
        // Duplicate rank within `next`: both items are findings.
        write_backlog_item(&dir, &lint_item("dup-a", BacklogState::Next, 10, None));
        write_backlog_item(&dir, &lint_item("dup-b", BacklogState::Next, 10, None));
        // A doing item whose id names no live project.
        write_backlog_item(&dir, &lint_item("doing-x", BacklogState::Doing, 20, None));
        // A done item with no recorded completion reason.
        write_backlog_item(&dir, &lint_item("done-x", BacklogState::Done, 30, None));

        let out = run_backlog(&repo, &["lint"]);
        assert!(!out.status.success(), "inconsistencies exit non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("duplicate rank"), "duplicate rank: {err}");
        assert!(err.contains("dup-a") && err.contains("dup-b"), "{err}");
        assert!(
            err.contains("doing without a live project") && err.contains("doing-x"),
            "{err}"
        );
        assert!(
            err.contains("done without a recorded completion reason") && err.contains("done-x"),
            "{err}"
        );

        // A consistent queue reports none.
        let clean = Repo::new("cli-lint-clean");
        backlog::types::seed_default_types(&clean.root).unwrap();
        let clean_dir = clean.apg_root().join("backlog");
        std::fs::create_dir_all(&clean_dir).unwrap();
        write_backlog_item(
            &clean_dir,
            &lint_item(
                "done-ok",
                BacklogState::Done,
                10,
                Some(BacklogReason::Merged),
            ),
        );
        let out = run_backlog(&clean, &["lint"]);
        assert!(
            out.status.success(),
            "a consistent queue lints clean: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("no inconsistencies"));

        testutil::remove(&repo);
        testutil::remove(&clean);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb registry + spawned apg; run via cargo test-e2e"]
    fn lint_reports_dependency_self_edge_cycle_and_dangling() {
        let (repo, dir) = scratch_backlog("cli-lint-depends-on");
        // `add`/`update` refuse a self-edge and a cycle, so these fixtures are
        // written straight to their item files — the pulled/hand-edited shape
        // `lint` must still report. Every rank is unique and no item is
        // `doing` or `done`, so the older checks stay quiet and only the
        // dependency findings are reported.
        write_item(
            &dir,
            "a-self",
            "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: a-self\n---\na-self body\n",
        );
        write_item(
            &dir,
            "b-ring",
            "---\nstate: next\nrank: 20\nkind: feature\ndepends-on: c-ring\n---\nb-ring body\n",
        );
        write_item(
            &dir,
            "c-ring",
            "---\nstate: next\nrank: 30\nkind: feature\ndepends-on: b-ring\n---\nc-ring body\n",
        );
        write_item(
            &dir,
            "d-dangle",
            "---\nstate: next\nrank: 40\nkind: feature\ndepends-on: ghost-item\n---\nd-dangle body\n",
        );

        let out = run_backlog(&repo, &["lint"]);
        assert!(!out.status.success(), "dependency findings exit non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        // Each `describe` arm's exact rendered text: a self-edge, the two-item
        // ring's path in order (reported once per item in the ring), and a
        // dangling id.
        let self_edge = "`a-self` depends on itself";
        let ring_b = "`b-ring` has a dependency cycle: b-ring -> c-ring -> b-ring";
        let ring_c = "`c-ring` has a dependency cycle: c-ring -> b-ring -> c-ring";
        let dangling = "`d-dangle` depends on `ghost-item`, which is not in the queue";
        for line in [self_edge, ring_b, ring_c, dangling] {
            assert!(err.contains(line), "expected `{line}` in: {err}");
        }
        let position = |needle: &str| {
            err.find(needle)
                .unwrap_or_else(|| panic!("`{needle}` missing from: {err}"))
        };
        assert!(
            position(self_edge) < position(ring_b)
                && position(ring_b) < position(ring_c)
                && position(ring_c) < position(dangling),
            "findings render in kind order (self-edge, cycle, dangling): {err}"
        );
        assert!(err.contains("found 4 inconsistency(ies)"), "{err}");

        // A clean queue proves the command is not permanently failing and
        // reports none of the dependency findings.
        let clean = Repo::new("cli-lint-depends-on-clean");
        backlog::types::seed_default_types(&clean.root).unwrap();
        let clean_dir = clean.apg_root().join("backlog");
        std::fs::create_dir_all(&clean_dir).unwrap();
        write_item(
            &clean_dir,
            "clean",
            "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: other\n---\nclean body\n",
        );
        write_item(
            &clean_dir,
            "other",
            "---\nstate: next\nrank: 20\nkind: feature\n---\nother body\n",
        );
        let out = run_backlog(&clean, &["lint"]);
        let clean_err = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "a consistent queue lints clean: {clean_err}"
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("no inconsistencies"));
        for line in [
            "depends on itself",
            "has a dependency cycle",
            "which is not in the queue",
        ] {
            assert!(
                !clean_err.contains(line),
                "a clean queue reports no `{line}`: {clean_err}"
            );
        }

        testutil::remove(&repo);
        testutil::remove(&clean);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb + spawned apg; run via cargo test-e2e"]
    fn edited_item_file_appears_on_the_next_list() {
        let repo = cli_repo("cli-pull");
        backlog_ok(
            &repo,
            &[
                "add", "pulled", "--kind", "feature", "--body", "before", "--state", "later",
            ],
        );
        // Materialise a current index.
        let _ = backlog_ok(&repo, &["list"]);

        // Edit the item file directly (a `git checkout` or a copy restoring
        // the mtime), preserving the item's original mtime. The index is newer
        // than it, so an mtime comparison sees nothing; only the content key
        // can see the edit.
        let dir = repo.apg_root().join("backlog");
        let item_path = dir.join("pulled.md");
        let original_mtime = std::fs::metadata(&item_path).unwrap().modified().unwrap();
        let edited = BacklogItem {
            id: "pulled".into(),
            state: BacklogState::Now,
            rank: 5,
            body: "after a pull".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        write_backlog_item(&dir, &edited);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&item_path)
            .unwrap();
        file.set_modified(original_mtime).unwrap();
        drop(file);

        // No rebuild verb: `list` rebuilds the stale index itself.
        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("pulled\t\tnow\t\t\tafter a pull\t"),
            "the pulled edit is served as a seven-column row (id, kind, state, blocked, reason, body, depends-on — no rank): {list}"
        );
        assert!(list.contains("after a pull"), "{list}");

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn durable_mode_keeps_the_same_cli_behaviour() {
        let repo = cli_repo("cli-durable");
        // The committed mode controls gitignore/tracking, not the item
        // operations; the CLI verbs behave identically in durable mode.
        set_durable(&repo, true);
        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(true));

        backlog_ok(
            &repo,
            &[
                "add",
                "d",
                "--kind",
                "feature",
                "--body",
                "durable item",
                "--state",
                "next",
            ],
        );
        assert!(backlog_item_path(&repo, "d").is_file());
        let list = backlog_ok(&repo, &["list"]);
        assert!(list.contains("d\tfeature\tnext") && list.contains("durable item"));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn unknown_id_and_duplicate_are_refused_verbatim() {
        let repo = cli_repo("cli-refusal");
        backlog_ok(&repo, &["add", "dup", "--kind", "feature", "--body", "one"]);

        let out = run_backlog(&repo, &["add", "dup", "--kind", "feature", "--body", "two"]);
        assert!(!out.status.success(), "a duplicate add is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("backlog item `dup` already exists"), "{err}");

        for verb in ["rm", "promote"] {
            let out = run_backlog(&repo, &[verb, "missing"]);
            assert!(
                !out.status.success(),
                "`{verb}` on an unknown id is refused"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("backlog item `missing` not found"),
                "`{verb}` names the unknown id: {err}"
            );
        }

        // `complete` requires a reason flag before it loads the item, so its
        // unknown-id refusal is exercised with `--merged`.
        let out = run_backlog(&repo, &["complete", "missing", "--merged"]);
        assert!(
            !out.status.success(),
            "`complete` on an unknown id is refused"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("backlog item `missing` not found"),
            "`complete` names the unknown id: {err}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn add_requires_a_kind_and_refuses_an_unknown_one() {
        // No `apg/types/` definition is seeded: the bare fixture writes none.
        let repo = Repo::new("cli-add-kind");
        let index = index_path(&repo.root);

        // An absent `--kind` refuses before anything is written.
        let out = run_backlog(&repo, &["add", "no-kind", "--body", "x"]);
        assert!(!out.status.success(), "an absent --kind is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("--kind"),
            "the refusal names the required flag: {err}"
        );

        // A kind naming no `apg/types/<stem>.md` refuses, naming the directory.
        let out = run_backlog(
            &repo,
            &["add", "ghost-kind", "--kind", "ghost", "--body", "x"],
        );
        assert!(!out.status.success(), "an undefined kind is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg/types") && err.contains("ghost"),
            "the refusal names the apg/types/ directory and the stem: {err}"
        );

        // Neither refusal wrote an item file nor derived an index.
        assert!(
            !backlog_item_path(&repo, "no-kind").exists()
                && !backlog_item_path(&repo, "ghost-kind").exists(),
            "a refused add writes no item file"
        );
        assert!(
            !index.exists(),
            "a refused add refreshes no index: {}",
            index.display()
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn update_refuses_an_undefined_kind_and_writes_nothing() {
        let repo = cli_repo("cli-update-kind");
        backlog_ok(
            &repo,
            &["add", "item", "--kind", "feature", "--body", "original"],
        );
        // Materialise the index so the refusal has a row it must leave untouched.
        let _ = backlog_ok(&repo, &["list"]);
        let item_before = std::fs::read(backlog_item_path(&repo, "item")).unwrap();
        let index_before = std::fs::read(index_path(&repo.root)).unwrap();

        let out = run_backlog(
            &repo,
            &["update", "item", "--kind", "ghost", "--body", "revised"],
        );
        assert!(!out.status.success(), "an undefined kind is refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("apg/types") && err.contains("ghost"),
            "the refusal names the apg/types/ directory and the stem: {err}"
        );

        assert_eq!(
            std::fs::read(backlog_item_path(&repo, "item")).unwrap(),
            item_before,
            "a refused update leaves the item file byte-identical"
        );
        assert_eq!(
            reread_item(&repo, "item").kind,
            Some("feature".to_string()),
            "the item keeps its kind"
        );
        assert_eq!(
            std::fs::read(index_path(&repo.root)).unwrap(),
            index_before,
            "a refused update leaves the index byte-identical"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-11 acceptance: the durable backlog integration seen from the
    // candidate binary against scratch /tmp repos — the project lifecycle in
    // commit trees, the mode switch, index freshness, a real git merge, the
    // three lint findings, and the scan exclusion. Everything is asserted from
    // the real files, the real redb stores and the real git commits.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan/merge; run via cargo test-e2e"]
    fn project_lifecycle_claims_then_merges_the_item_in_committed_trees() {
        let repo = durable_scanned_repo("phase11-life-merge", "life", "next");
        let git = testutil::git2_repo(&repo);
        let pre = git.head().unwrap().peel_to_commit().unwrap();

        // Materialise the derived index at the pre-claim state: every read
        // after a lifecycle write must re-derive it, never serve this row.
        let pre_claim = backlog_ok(&repo, &["list"]);
        assert!(
            pre_claim.contains("life\tfeature\tnext\t"),
            "the fixture item seeds as `next`: {pre_claim}"
        );

        apg_ok(&repo, &["project", "start", "life"]);

        // A new claim writes `state: doing` and no `bucket:` line.
        let claimed_text = std::fs::read_to_string(backlog_item_path(&repo, "life")).unwrap();
        assert!(
            claimed_text.lines().any(|line| line == "state: doing")
                && !claimed_text.lines().any(|line| line.starts_with("bucket:")),
            "the claim writes `state: doing` and no bucket line: {claimed_text}"
        );

        // The claim is visible on the very next list/board read, with no
        // `apg backlog rebuild`/`sync` in between.
        let claimed_list = backlog_ok(&repo, &["list"]);
        assert!(
            claimed_list.contains("life\tfeature\tdoing\t"),
            "the claim reaches the very next list read: {claimed_list}"
        );
        assert!(
            !claimed_list.contains("life\tfeature\tnext\t"),
            "the claimed item no longer reads as `next`: {claimed_list}"
        );
        let claimed_board = backlog_ok(&repo, &["board"]);
        assert!(
            claimed_board.contains("doing\n  life\t"),
            "the claimed item sits in the board's doing bucket on the next read: {claimed_board}"
        );

        // Exactly one local commit on the default branch: the claim, parented
        // on the pre-claim tip.
        let claim = git.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&git, claim.id(), pre.id()),
            vec![claim.id()],
            "start adds exactly one commit to the default branch"
        );
        assert_eq!(claim.parent_count(), 1);
        assert_eq!(claim.parent(0).unwrap().id(), pre.id());

        // The claim commit's TREE carries the item in `doing` and no `bucket:`
        // line; the pre-claim tree still has it `next`.
        let claimed = item_at(&git, &claim, "life");
        assert_eq!(claimed.state, BacklogState::Doing);
        let claimed_render = claimed.render();
        assert!(
            !claimed_render.contains("bucket:"),
            "the claimed item carries no bucket line: {claimed_render}"
        );
        assert_eq!(item_at(&git, &pre, "life").state, BacklogState::Next);

        // The new project branch is cut from the commit that carries the claim,
        // and nothing was pushed (the scratch repo has no remote).
        let branch_tip = git
            .find_branch("life", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        assert_eq!(branch_tip.id(), claim.id());
        assert_eq!(
            item_at(&git, &branch_tip, "life").state,
            BacklogState::Doing
        );
        assert_eq!(
            git.remotes().unwrap().len(),
            0,
            "the claim is local-only: nothing was pushed"
        );

        // Author the durable spec and the transient plan on the project branch
        // (one spec commit; `.trans` never commits), then merge from main.
        let wt_apg = repo.project_worktree_dir("life").join(specs::LAYOUT);
        write_merge_spec(&wt_apg, "life", "go.scratch/a.A");
        merge_plan(&wt_apg, "life");
        assert_eq!(
            item_at(&git, &branch_tip, "life").state,
            BacklogState::Doing,
            "the branch still carries the item `doing`; completion is the merge's act"
        );

        // Issue the verify gate's aggregate stamp set in the project worktree —
        // after the spec commit and the plan-store seed (which issues the
        // phase's implementation-phase review stamp), before the merge
        // re-verifies internally.
        testutil::issue_plan_stamps(&wt_apg, "life").unwrap();

        let pre_merge = git.head().unwrap().peel_to_commit().unwrap();

        // The index still reads the claimed item `doing`: the next read after
        // the merge must see the completion.
        let pre_merge_list = backlog_ok(&repo, &["list"]);
        assert!(
            pre_merge_list.contains("life\tfeature\tdoing\t"),
            "the item still reads `doing` before the merge: {pre_merge_list}"
        );

        apg_ok(&repo, &["project", "merge", "life"]);

        // The completion is visible on the very next list/board read, with no
        // `apg backlog rebuild`/`sync` in between.
        let merged_list = backlog_ok(&repo, &["list"]);
        let merged_row = merged_list
            .lines()
            .find(|row| row.starts_with("life\t"))
            .unwrap_or_else(|| panic!("the completed item is absent from the list: {merged_list}"));
        assert!(
            merged_row.starts_with("life\tfeature\tdone\t"),
            "the completion reaches the very next list read: {merged_list}"
        );
        // The compact done row carries the completion reason `merged` in its
        // `reason` cell with an empty body; the merge reason is also asserted
        // on the landing commit's tree.
        let merged_board = backlog_ok(&repo, &["board"]);
        assert!(
            merged_board.contains("done\n  life\t"),
            "the completed item sits in the board's done bucket on the next read: {merged_board}"
        );

        // One squashed landing commit: single parent = the pre-merge tip, so
        // the completion sits inside it — never a second commit.
        let landed = git.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&git, landed.id(), pre_merge.id()),
            vec![landed.id()],
            "the merge is exactly one commit beyond the pre-merge tip"
        );
        assert_eq!(landed.parent_count(), 1);
        assert_eq!(landed.parent(0).unwrap().id(), pre_merge.id());

        // The merge commit's TREE carries the item done with `reason: merged`
        // and no bucket line.
        let completed = item_at(&git, &landed, "life");
        assert_eq!(completed.state, BacklogState::Done);
        assert_eq!(
            completed.reason,
            Some(BacklogReason::Merged),
            "the merge records `reason: merged` inside the landing commit"
        );
        assert!(
            !completed.render().contains("bucket:"),
            "the completed item carries no bucket line: {}",
            completed.render()
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan; run via cargo test-e2e"]
    fn project_delete_abandons_the_claimed_item_in_one_committed_tree() {
        let repo = durable_scanned_repo("phase11-life-delete", "abandon", "now");

        // Materialise the derived index at the pre-claim state.
        let pre_claim = backlog_ok(&repo, &["list"]);
        assert!(
            pre_claim.contains("abandon\tfeature\tnow\t"),
            "the fixture item seeds as `now`: {pre_claim}"
        );

        apg_ok(&repo, &["project", "start", "abandon"]);

        // The claim lands on the very next read.
        let claimed_list = backlog_ok(&repo, &["list"]);
        assert!(
            claimed_list.contains("abandon\tfeature\tdoing\t"),
            "the claim reaches the very next list read: {claimed_list}"
        );

        let git = testutil::git2_repo(&repo);
        let claimed = git.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            item_at(&git, &claimed, "abandon").state,
            BacklogState::Doing
        );

        apg_ok(&repo, &["project", "delete", "abandon"]);

        // The abandonment is visible on the very next list/board read, with no
        // `apg backlog rebuild`/`sync` in between: the linked item lands `done`
        // with reason `dropped`.
        let abandoned_list = backlog_ok(&repo, &["list"]);
        let abandoned_row = abandoned_list
            .lines()
            .find(|row| row.starts_with("abandon\t"))
            .unwrap_or_else(|| {
                panic!("the abandoned item is absent from the list: {abandoned_list}")
            });
        assert_eq!(
            abandoned_row, "abandon\tfeature\tdone\t\tdropped\t\t",
            "the abandonment reaches the very next list read: {abandoned_list}"
        );
        assert!(
            !abandoned_list.contains("abandon\tfeature\tnow\t")
                && !abandoned_list.contains("abandon\tfeature\tdoing\t"),
            "the abandoned item leaves neither `now` nor `doing`: {abandoned_list}"
        );
        let abandoned_board = backlog_ok(&repo, &["board"]);
        assert!(
            abandoned_board.contains("done\n  abandon\t"),
            "the abandoned item sits in the board's done bucket on the next read: {abandoned_board}"
        );

        // The abandonment is one local commit whose tree carries the item done
        // with `reason: dropped` and no bucket line.
        let abandoned = git.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&git, abandoned.id(), claimed.id()),
            vec![abandoned.id()],
            "delete abandonment adds exactly one commit to the default branch"
        );
        assert_eq!(abandoned.parent_count(), 1);
        assert_eq!(
            abandoned.parent(0).unwrap().id(),
            claimed.id(),
            "the abandonment commit is parented on the claim commit"
        );
        let done_item = item_at(&git, &abandoned, "abandon");
        assert_eq!(done_item.state, BacklogState::Done);
        assert_eq!(
            done_item.reason,
            Some(BacklogReason::Dropped),
            "the abandonment records `reason: dropped` inside the commit"
        );
        let rendered = done_item.render();
        assert!(
            rendered.contains("reason: dropped") && !rendered.contains("bucket:"),
            "the abandoned item carries `reason: dropped` and no bucket line: {rendered}"
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "abandon")).unwrap(),
            rendered,
            "the item file carries the abandoned markdown"
        );

        // The deleted project's worktree, branch and registry row are gone.
        assert!(
            !repo.project_worktree_dir("abandon").exists(),
            "the deleted project's worktree is removed"
        );
        assert!(
            git.find_branch("abandon", git2::BranchType::Local).is_err(),
            "the deleted project's branch is removed"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("abandon")
                .unwrap()
                .is_none(),
            "the deleted project's registry row is removed"
        );

        // The item is terminal, so re-starting the abandoned project is refused
        // with the keep-finished / add-a-new-item repair and changes nothing.
        let restart = run_apg(&repo, &["project", "start", "abandon"]);
        assert!(
            !restart.status.success(),
            "re-starting an abandoned project is refused: {}",
            String::from_utf8_lossy(&restart.stderr)
        );
        let err = String::from_utf8_lossy(&restart.stderr);
        assert!(
            err.contains("`abandon`"),
            "the refusal names the item: {err}"
        );
        assert!(
            err.contains("`done` is terminal")
                && err.contains("keep it finished")
                && err.contains("add a new item"),
            "the refusal names terminal done and the keep-finished/add-new paths: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "abandon")).unwrap(),
            rendered,
            "the refused re-start leaves the abandoned item byte-identical"
        );
        assert_eq!(
            git.head().unwrap().peel_to_commit().unwrap().id(),
            abandoned.id(),
            "the refused re-start makes no commit on the default branch"
        );
        assert!(!repo.project_worktree_dir("abandon").exists());
        assert!(git.find_branch("abandon", git2::BranchType::Local).is_err());

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan; run via cargo test-e2e"]
    fn project_delete_leaves_the_queue_unchanged_for_unlinked_or_terminal_items() {
        // No linked `doing` item — the item is absent — so delete removes the
        // worktree, branch and row and changes no item and adds no commit.
        let repo = durable_scanned_repo("phase11-life-unlinked", "ghost", "now");
        apg_ok(&repo, &["project", "start", "ghost"]);
        let git = testutil::git2_repo(&repo);
        std::fs::remove_file(backlog_item_path(&repo, "ghost")).unwrap();
        repo.commit_all("remove the linked backlog item");
        let before = git.head().unwrap().peel_to_commit().unwrap().id();

        apg_ok(&repo, &["project", "delete", "ghost"]);
        assert_eq!(
            git.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "an unlinked delete adds no commit to the default branch"
        );
        assert!(
            !backlog_item_path(&repo, "ghost").exists(),
            "an absent item is not recreated by the delete"
        );
        assert!(
            !repo.project_worktree_dir("ghost").exists(),
            "an unlinked delete removes the project worktree"
        );
        assert!(
            git.find_branch("ghost", git2::BranchType::Local).is_err(),
            "an unlinked delete deletes the project branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("ghost")
                .unwrap()
                .is_none(),
            "an unlinked delete removes the registry row"
        );

        // The linked item is already `done`, so delete leaves it byte-identical
        // and adds no commit while removing the project.
        backlog_ok(
            &repo,
            &[
                "add",
                "late",
                "--kind",
                "feature",
                "--body",
                "late body",
                "--state",
                "now",
            ],
        );
        repo.commit_all("seed the late item");
        apg_ok(&repo, &["project", "start", "late"]);
        backlog_ok(&repo, &["complete", "late", "--dropped"]);
        repo.commit_all("complete the linked item");
        let before_item = std::fs::read_to_string(backlog_item_path(&repo, "late")).unwrap();
        let parsed = reread_item(&repo, "late");
        assert_eq!(parsed.state, BacklogState::Done);
        assert_eq!(parsed.reason, Some(BacklogReason::Dropped));
        let before = git.head().unwrap().peel_to_commit().unwrap().id();

        apg_ok(&repo, &["project", "delete", "late"]);
        assert_eq!(
            git.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "deleting an already-terminal project adds no commit"
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "late")).unwrap(),
            before_item,
            "the already-terminal item file is untouched"
        );
        assert!(
            !repo.project_worktree_dir("late").exists(),
            "deleting a terminal project removes its worktree"
        );
        assert!(
            git.find_branch("late", git2::BranchType::Local).is_err(),
            "deleting a terminal project deletes its branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("late")
                .unwrap()
                .is_none(),
            "deleting a terminal project removes its registry row"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan; run via cargo test-e2e"]
    fn project_delete_requeue_lands_the_linked_item_in_each_pre_start_bucket_in_one_commit() {
        for (dest, expected) in [
            ("now", BacklogState::Now),
            ("next", BacklogState::Next),
            ("later", BacklogState::Later),
        ] {
            let repo = durable_scanned_repo(&format!("phase-req-{dest}"), "ticket", "next");
            apg_ok(&repo, &["project", "start", "ticket"]);

            // A blocked doing item carrying a stale completion reason and a
            // legacy bucket line: the requeue keeps its body and kind and
            // clears the reason, sub-state, blocked record and bucket.
            std::fs::write(
                backlog_item_path(&repo, "ticket"),
                "---\nstate: doing\nrank: 10\nkind: chore\nsubstate: blocked\nblocked: reason waiting on review\nreason: dropped\nbucket: next\n---\npatch the widget\n",
            )
            .unwrap();
            repo.commit_all("block backlog item ticket");
            let git = testutil::git2_repo(&repo);
            let before = git.head().unwrap().peel_to_commit().unwrap();
            let blocked = item_at(&git, &before, "ticket");
            assert_eq!(blocked.state, BacklogState::Doing);
            assert_eq!(blocked.substate, Some(DoingStatus::Blocked));
            assert_eq!(
                blocked.blocked_reason,
                Some(BlockedReason::Explicit("waiting on review".to_string()))
            );
            assert_eq!(blocked.reason, Some(BacklogReason::Dropped));

            apg_ok(&repo, &["project", "delete", "ticket", "--requeue", dest]);

            // The requeue is visible on the very next list/board read, with no
            // `apg backlog rebuild`/`sync` in between.
            let list = backlog_ok(&repo, &["list"]);
            assert!(
                list.contains(&format!("ticket\tchore\t{dest}\t\t\tpatch the widget\t")),
                "the requeued item reaches the very next list read: {list}"
            );
            assert!(
                !list.contains("ticket\tchore\tdoing\t") && !list.contains("ticket\tchore\tdone\t"),
                "the requeued item leaves `doing` and never lands `done`: {list}"
            );
            let board = backlog_ok(&repo, &["board"]);
            assert!(
                board.contains(&format!("{dest}\n  ticket\t[chore]\tpatch the widget")),
                "the requeued item sits in the board's `{dest}` bucket on the next read: {board}"
            );

            // The requeue is one local commit on the default branch whose tree
            // carries the item in `dest` with body and kind preserved and no
            // completion/doing/legacy fields.
            let requeued = git.head().unwrap().peel_to_commit().unwrap();
            assert_eq!(
                commits_between(&git, requeued.id(), before.id()),
                vec![requeued.id()],
                "requeue adds exactly one commit to the default branch"
            );
            assert_eq!(requeued.parent_count(), 1);
            assert_eq!(
                requeued.parent(0).unwrap().id(),
                before.id(),
                "the requeue commit is parented on the pre-delete tip"
            );
            let item = item_at(&git, &requeued, "ticket");
            assert_eq!(item.state, expected, "item lands in `{dest}`");
            assert_eq!(item.body, "patch the widget");
            assert_eq!(item.kind.as_deref(), Some("chore"));
            assert_eq!(item.reason, None);
            assert_eq!(item.substate, None);
            assert_eq!(item.blocked_reason, None);
            let rendered = item.render();
            assert!(
                !rendered.contains("reason:")
                    && !rendered.contains("substate:")
                    && !rendered.contains("blocked:")
                    && !rendered.contains("bucket:"),
                "the requeued item carries no reason/substate/blocked/bucket line: {rendered}"
            );
            assert!(
                rendered.contains("kind: chore"),
                "the requeued item keeps its kind: {rendered}"
            );
            assert_eq!(
                std::fs::read_to_string(backlog_item_path(&repo, "ticket")).unwrap(),
                rendered,
                "the item file carries the requeued markdown"
            );

            // The deleted project's worktree, branch and registry row are gone.
            assert!(
                !repo.project_worktree_dir("ticket").exists(),
                "the deleted project's worktree is removed"
            );
            assert!(
                git.find_branch("ticket", git2::BranchType::Local).is_err(),
                "the deleted project's branch is removed"
            );
            assert!(
                registry::Registry::open(&registry::registry_path(&repo.root))
                    .unwrap()
                    .get("ticket")
                    .unwrap()
                    .is_none(),
                "the deleted project's registry row is removed"
            );

            // The requeued item is claimable again: `project start` claims it
            // back to `doing.active` and preserves its body and kind.
            apg_ok(&repo, &["project", "start", "ticket"]);
            let reclaimed = git.head().unwrap().peel_to_commit().unwrap();
            assert_eq!(
                commits_between(&git, reclaimed.id(), requeued.id()),
                vec![reclaimed.id()],
                "re-claiming the requeued item adds exactly one claim commit"
            );
            let claimed = item_at(&git, &reclaimed, "ticket");
            assert_eq!(claimed.state, BacklogState::Doing);
            assert_eq!(claimed.substate, Some(DoingStatus::Active));
            assert_eq!(claimed.body, "patch the widget");
            assert_eq!(claimed.kind.as_deref(), Some("chore"));

            testutil::remove(&repo);
        }
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan; run via cargo test-e2e"]
    fn project_delete_requeue_leaves_an_absent_item_and_the_queue_unchanged() {
        // No linked `doing` item — the item is absent — so delete with
        // `--requeue` removes the worktree, branch and row and changes no item
        // and adds no commit.
        let repo = durable_scanned_repo("phase-req-absent", "ghost", "now");
        apg_ok(&repo, &["project", "start", "ghost"]);
        let git = testutil::git2_repo(&repo);
        std::fs::remove_file(backlog_item_path(&repo, "ghost")).unwrap();
        repo.commit_all("remove the linked backlog item");
        let backlog_dir = repo.apg_root().join("backlog");
        let before_items = snapshot(&backlog_dir);
        let before = git.head().unwrap().peel_to_commit().unwrap().id();

        apg_ok(&repo, &["project", "delete", "ghost", "--requeue", "now"]);
        assert_eq!(
            git.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "requeueing an absent item adds no commit to the default branch"
        );
        assert!(
            !backlog_item_path(&repo, "ghost").exists(),
            "an absent item is not recreated by the requeue delete"
        );
        assert_eq!(
            snapshot(&backlog_dir),
            before_items,
            "every queue item stays byte-identical with --requeue"
        );
        assert!(
            !repo.project_worktree_dir("ghost").exists(),
            "the project worktree is removed"
        );
        assert!(
            git.find_branch("ghost", git2::BranchType::Local).is_err(),
            "the project branch is removed"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("ghost")
                .unwrap()
                .is_none(),
            "the project registry row is removed"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan; run via cargo test-e2e"]
    fn project_delete_requeue_leaves_an_already_terminal_item_byte_identical() {
        let repo = durable_scanned_repo("phase-req-terminal", "late", "now");
        apg_ok(&repo, &["project", "start", "late"]);
        backlog_ok(&repo, &["complete", "late", "--dropped"]);
        repo.commit_all("complete the linked item");
        let git = testutil::git2_repo(&repo);
        let backlog_dir = repo.apg_root().join("backlog");
        let before_item = std::fs::read_to_string(backlog_item_path(&repo, "late")).unwrap();
        let parsed = reread_item(&repo, "late");
        assert_eq!(parsed.state, BacklogState::Done);
        assert_eq!(parsed.reason, Some(BacklogReason::Dropped));
        let before_items = snapshot(&backlog_dir);
        let before = git.head().unwrap().peel_to_commit().unwrap().id();

        apg_ok(&repo, &["project", "delete", "late", "--requeue", "later"]);
        assert_eq!(
            git.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "requeueing an already-terminal item adds no commit to the default branch"
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "late")).unwrap(),
            before_item,
            "the already-terminal item file is untouched"
        );
        assert_eq!(
            snapshot(&backlog_dir),
            before_items,
            "every queue item stays byte-identical with --requeue"
        );
        assert!(
            !repo.project_worktree_dir("late").exists(),
            "deleting a terminal project removes its worktree"
        );
        assert!(
            git.find_branch("late", git2::BranchType::Local).is_err(),
            "deleting a terminal project deletes its branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("late")
                .unwrap()
                .is_none(),
            "deleting a terminal project removes its registry row"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg backlog list/lint; run via cargo test-e2e"]
    fn legacy_bucket_line_parses_and_passes_lint() {
        let (repo, dir) = scratch_backlog("legacy-bucket");
        write_item(
            &dir,
            "legacy-bucket",
            "---\nstate: next\nrank: 10\nkind: feature\nbucket: next\n---\nlegacy bucket body\n",
        );
        // A legacy line with any value is tolerated: the parser ignores it.
        write_item(
            &dir,
            "legacy-someday",
            "---\nstate: next\nrank: 20\nkind: feature\nbucket: someday\n---\nlegacy someday body\n",
        );

        let item = reread_item(&repo, "legacy-bucket");
        assert_eq!(item.state, BacklogState::Next);
        assert_eq!(item.rank, 10);
        assert_eq!(item.body, "legacy bucket body");
        let parsed = reread_item(&repo, "legacy-someday");
        assert_eq!(parsed.state, BacklogState::Next);

        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("legacy-bucket\tfeature\tnext\t\t\tlegacy bucket body\t"),
            "list serves the legacy item with its state: {list}"
        );

        let out = run_backlog(&repo, &["lint"]);
        assert!(
            out.status.success(),
            "lint passes a legacy bucket: item: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("no inconsistencies"),
            "a sound queue lints clean: {}",
            String::from_utf8_lossy(&out.stdout)
        );

        // A render emits no bucket: line and drops the legacy field.
        let rendered = item.render();
        assert!(
            !rendered.contains("bucket:"),
            "render emits no bucket line: {rendered}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init/project start; run via cargo test-e2e"]
    fn mode_switch_via_init_and_start_keeps_every_item_wholly_tracked() {
        let repo = Repo::new("phase11-mode-switch");
        repo.write("docs/a.md", "# a\n");
        repo.commit_all("docs");
        let home = init_home("phase11-mode-switch");
        strip_fixture_config(&repo);
        run_init(&repo, &home); // the local-mode scaffold

        let dir = repo.apg_root().join("backlog");
        std::fs::create_dir_all(&dir).unwrap();
        // The started projects' ids (`to-durable`, `switch`) are their item
        // ids, so seed them too.
        let ids = ["alpha", "beta", "gamma", "to-durable", "switch"];
        write_items(&dir, &ids);
        repo.commit_all("local-mode items on disk");

        // Local mode: the whole directory is gitignored, so no item is tracked.
        assert!(gitignore_ignores_backlog(&repo));
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode tracks no backlog item"
        );

        // local -> durable through `apg project start`'s self-heal. The mode
        // choice is committed first so the main checkout is clean for start.
        set_durable(&repo, true);
        repo.commit_all("request durable backlog mode");
        apg_ok(&repo, &["scan", "."]);
        apg_ok(&repo, &["project", "start", "to-durable"]);
        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(true));
        assert!(
            !gitignore_ignores_backlog(&repo),
            "durable mode drops the apg/backlog/ .gitignore entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&ids),
            "durable mode tracks every item, none half-tracked"
        );

        // Release the first claimed project: the single-active guard would
        // otherwise refuse the mode-switch start while `to-durable` is still
        // `doing.active`.
        apg_ok(&repo, &["project", "delete", "to-durable"]);

        // durable -> local through `apg project start`'s self-heal. The mode
        // choice is committed first so the main checkout is clean for start.
        set_durable(&repo, false);
        repo.commit_all("request local backlog mode");
        assert!(
            !gitignore_ignores_backlog(&repo),
            "the switch is not applied until start heals the layout"
        );
        apg_ok(&repo, &["scan", "."]);
        apg_ok(&repo, &["project", "start", "switch"]);

        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(false));
        assert!(
            gitignore_ignores_backlog(&repo),
            "local mode re-adds the apg/backlog/ .gitignore entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode drops every item, none half-tracked"
        );
        for id in ids {
            assert!(
                dir.join(format!("{id}.md")).is_file(),
                "{id} stays on disk in local mode (untracking never deletes)"
            );
        }
        assert!(
            repo.is_clean(),
            "start commits the healed local layout, leaving the main checkout clean"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    #[ignore = "e2e tier: real FS + spawned apg backlog list/board; run via cargo test-e2e"]
    fn a_pulled_item_is_served_by_list_and_board_without_a_rebuild() {
        let repo = cli_repo("phase11-pull");
        backlog_ok(
            &repo,
            &[
                "add",
                "seeded",
                "--kind",
                "feature",
                "--body",
                "seeded body",
                "--state",
                "later",
            ],
        );
        // Materialise a current index first.
        let _ = backlog_ok(&repo, &["list"]);

        // A `git pull` copies the item file with its original (older) mtime, so
        // nothing advances the newest item mtime; only the content key sees the
        // new item.
        let dir = repo.apg_root().join("backlog");
        let source_mtime = std::fs::metadata(dir.join("seeded.md"))
            .unwrap()
            .modified()
            .unwrap();
        let pulled = BacklogItem {
            id: "pulled".into(),
            state: BacklogState::Now,
            rank: 5,
            body: "pulled body".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        write_backlog_item(&dir, &pulled);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("pulled.md"))
            .unwrap();
        file.set_modified(source_mtime).unwrap();
        drop(file);

        // No `rebuild`/`sync` verb: the next read re-derives the stale index.
        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("pulled\t\tnow\t\t\tpulled body\t"),
            "the pulled item is served as a seven-column row (id, kind, state, blocked, reason, body, depends-on — no rank): {list}"
        );
        assert!(list.contains("pulled body"), "{list}");
        assert!(
            list.contains("seeded\tfeature\tlater"),
            "the prior item stays: {list}"
        );

        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board
                .lines()
                .any(|line| line.trim_start().starts_with("pulled\t")),
            "the pulled item is served by board: {board}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git merge + spawned merge driver; run via cargo test-e2e"]
    fn a_real_backlog_merge_conflict_resolves_through_the_shipped_driver() {
        let base = merge_item("alpha\nbravo\ncharlie\ndelta\necho");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        ours.body = "alpha\nBRAVO\ncharlie\ndelta\necho".into();
        let mut theirs = base.clone();
        theirs.rank = 20;
        theirs.body = "alpha\nbravo\ncharlie\ndelta\nECHO".into();
        let repo = two_sided_item_repo("phase11-merge-union", "apg/backlog", &base, &ours, &theirs);

        let merge = run_git(&repo, &["merge", "--no-edit", "theirs"]);
        assert!(
            merge.status.success(),
            "a disjoint metadata/body conflict must merge structurally: {}{}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );

        // The working file is one canonical item: metadata merged per field,
        // body per line — not a text union with conflict markers.
        let path = backlog_item_path(&repo, "demo");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("<<<<<<<") && !text.contains(">>>>>>>"),
            "the structural merge leaves no conflict markers: {text}"
        );
        let merged = BacklogItem::parse(&path, &text).unwrap();
        assert_eq!(merged.state, BacklogState::Now, "ours' state survives");
        assert_eq!(merged.rank, 20, "theirs' rank survives");
        assert_eq!(
            merged.body, "alpha\nBRAVO\ncharlie\ndelta\nECHO",
            "both disjoint body lines survive"
        );
        assert_eq!(
            text,
            merged.render(),
            "the driver writes the canonical item"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git merge + spawned merge driver; run via cargo test-e2e"]
    fn a_same_field_backlog_merge_conflict_exits_non_zero_and_stays_conflicted() {
        let base = merge_item("alpha\nbravo");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        let mut theirs = base.clone();
        theirs.state = BacklogState::Done;
        let repo = two_sided_item_repo("phase11-merge-field", "apg/backlog", &base, &ours, &theirs);

        let merge = run_git(&repo, &["merge", "--no-edit", "theirs"]);
        assert!(
            !merge.status.success(),
            "a same-field metadata conflict must exit non-zero"
        );

        // The path stays conflicted: git recorded the three stages and left
        // the driver's `%A` (ours) byte-identical in the working file.
        let git = testutil::git2_repo(&repo);
        assert!(
            git.index().unwrap().has_conflicts(),
            "the path stays unmerged in the index"
        );
        let text = std::fs::read_to_string(backlog_item_path(&repo, "demo")).unwrap();
        assert_eq!(
            text,
            ours.render(),
            "a refused merge leaves the driver's %A untouched"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git merge + spawned merge driver; run via cargo test-e2e"]
    fn a_real_archived_backlog_merge_conflict_resolves_through_the_shipped_driver() {
        let base = merge_item("alpha\nbravo\ncharlie\ndelta\necho");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        ours.body = "alpha\nBRAVO\ncharlie\ndelta\necho".into();
        let mut theirs = base.clone();
        theirs.rank = 20;
        theirs.body = "alpha\nbravo\ncharlie\ndelta\nECHO".into();
        let repo = two_sided_item_repo(
            "phase11-merge-archive-union",
            "apg/backlog/archive",
            &base,
            &ours,
            &theirs,
        );

        let merge = run_git(&repo, &["merge", "--no-edit", "theirs"]);
        assert!(
            merge.status.success(),
            "a disjoint metadata/body conflict on an archived item must merge structurally: {}{}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );

        // The archived item is routed through the structural backlog merge:
        // metadata merged per field, body per line — not a text union.
        let path = repo.apg_root().join("backlog/archive/demo.md");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("<<<<<<<") && !text.contains(">>>>>>>"),
            "the structural merge leaves no conflict markers: {text}"
        );
        let merged = BacklogItem::parse(&path, &text).unwrap();
        assert_eq!(merged.state, BacklogState::Now, "ours' state survives");
        assert_eq!(merged.rank, 20, "theirs' rank survives");
        assert_eq!(
            merged.body, "alpha\nBRAVO\ncharlie\ndelta\nECHO",
            "both disjoint body lines survive"
        );
        assert_eq!(
            text,
            merged.render(),
            "the driver writes the canonical item"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git merge + spawned merge driver; run via cargo test-e2e"]
    fn a_same_field_archived_backlog_merge_conflict_exits_non_zero_and_stays_conflicted() {
        let base = merge_item("alpha\nbravo");
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        let mut theirs = base.clone();
        theirs.state = BacklogState::Done;
        let repo = two_sided_item_repo(
            "phase11-merge-archive-field",
            "apg/backlog/archive",
            &base,
            &ours,
            &theirs,
        );

        let merge = run_git(&repo, &["merge", "--no-edit", "theirs"]);
        assert!(
            !merge.status.success(),
            "a same-field metadata conflict on an archived item must exit non-zero"
        );

        // The path stays conflicted: git recorded the three stages and left
        // the driver's `%A` (ours) byte-identical in the working file.
        let git = testutil::git2_repo(&repo);
        assert!(
            git.index().unwrap().has_conflicts(),
            "the archived path stays unmerged in the index"
        );
        let text =
            std::fs::read_to_string(repo.apg_root().join("backlog/archive/demo.md")).unwrap();
        assert_eq!(
            text,
            ours.render(),
            "a refused merge leaves the driver's %A untouched"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real filesystem + real redb registry + spawned apg; run via cargo test-e2e"]
    fn lint_reports_the_three_inconsistencies_of_a_durable_queue() {
        let (repo, dir) = scratch_backlog("phase11-lint");
        // Two `next` items share a sparse rank (a hand-edited collision).
        backlog_ok(
            &repo,
            &[
                "add", "dup-a", "--kind", "feature", "--body", "a", "--state", "next", "--rank",
                "10",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add", "dup-b", "--kind", "feature", "--body", "b", "--state", "next", "--rank",
                "10",
            ],
        );
        // `doing` whose id names no live registered project (hand-edited: the
        // claim is the only CLI path into `doing`). The inline front-matter
        // carries a defined kind so the only finding is the missing project.
        write_item(
            &dir,
            "doing-x",
            "---\nstate: doing\nrank: 20\nkind: feature\n---\ndoing-x body\n",
        );
        // `done` with no recorded completion reason (hand-edited: the CLI
        // refuses to write a reason-less terminal item).
        write_item(
            &dir,
            "done-x",
            "---\nstate: done\nrank: 30\nkind: feature\n---\ndone-x body\n",
        );

        let out = run_backlog(&repo, &["lint"]);
        assert!(!out.status.success(), "inconsistencies exit non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("duplicate rank"), "duplicate rank: {err}");
        assert!(err.contains("dup-a") && err.contains("dup-b"), "{err}");
        assert!(
            err.contains("doing without a live project") && err.contains("doing-x"),
            "{err}"
        );
        assert!(
            err.contains("done without a recorded completion reason") && err.contains("done-x"),
            "{err}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init/scan/query; run via cargo test-e2e"]
    fn durable_scan_is_unaffected_and_emits_no_backlog_file_nodes() {
        let (repo, dir) = scratch_backlog("phase11-scan");
        let home = init_home("phase11-scan");
        strip_fixture_config(&repo);
        run_init(&repo, &home); // the local-mode scaffold

        // Durable mode is applied by `apg project start`'s self-heal (a second
        // `apg init` would refuse), which tracks the items; a control markdown
        // outside apg/backlog/ proves the scan ran. The started project's id
        // (`scan`) is its item id, so seed it too.
        let ids = ["first", "second", "scan"];
        write_items(&dir, &ids);
        repo.write("docs/control.md", "# control\n");
        set_durable(&repo, true);
        repo.commit_all("switch to durable backlog mode");
        testutil::scan_checkout(&repo.root).unwrap();
        project_start_at(&repo.apg_root(), "scan").unwrap();
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&ids),
            "durable mode tracks every item"
        );

        // A real whole-base scan (every installed frontend runs, claiming what
        // it can) still succeeds; the backlog scaffolding does not disturb it.
        apg_ok(&repo, &["scan", "."]);

        assert_eq!(
            query_file_fqns(
                &repo,
                "MATCH (f:File) WHERE f.fqn STARTS WITH 'apg/backlog' RETURN f.fqn",
            ),
            Vec::<String>::new(),
            "the tool-owned top-level apg/ layout keeps item markdown out of the graph"
        );
        assert_eq!(
            query_file_fqns(
                &repo,
                "MATCH (f:File) WHERE f.fqn = 'docs/control.md' RETURN f.fqn",
            ),
            vec!["docs/control.md".to_string()],
            "the scan still graphs the control markdown outside apg/backlog/"
        );

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb + spawned apg backlog list; run via cargo test-e2e"]
    fn a_held_index_gate_is_waited_out_then_the_read_succeeds() {
        let (repo, dir) = scratch_backlog("index-wait");
        let expected = seed_board(&dir);
        let path = index_path(&repo.root);

        // Materialise a current index and close it, so the child's successful
        // open serves it as-is rather than rebuilding it from the files.
        {
            let index = open_fresh(&path, &dir).unwrap();
            assert_eq!(index.list().unwrap(), expected);
        }
        let item_files_before = snapshot(&dir);

        // Hold the external gate in-process. The contender must be a spawned
        // child: a second in-process descriptor would burn the whole budget at
        // the advisory lock instead of blocking and succeeding.
        let gate = BacklogLock::acquire(&path).unwrap();
        let mut child = ApgCommand::new(&["backlog", "list"])
            .cwd(&repo.root)
            .env("APG_BACKLOG_INDEX_LOCK_BUDGET_MS", "20000")
            .spawn();

        // Rendezvous: the child cannot have taken the gate we hold, and a
        // 20 s child budget against this ~0.3 s hold leaves over a minute of
        // headroom. `try_wait` merely proves the child is alive and inside the
        // poll; a slow start that has not yet reached the lock also stays
        // alive, and is admitted the moment the gate is released.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            child.try_wait().unwrap().is_none(),
            "the child must still be waiting at the held gate"
        );
        drop(gate);

        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "the waited open succeeds once the gate is released: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let list = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            list.lines().next(),
            Some("id\tkind\tstate\tblocked\treason\tbody\tdepends-on"),
            "the list read serves the seven-column header: {list}"
        );
        for item in &expected {
            assert!(
                list.lines()
                    .any(|line| line.starts_with(&format!("{}\t", item.id))),
                "the waited list serves item `{}`: {list}",
                item.id
            );
        }

        assert_eq!(
            snapshot(&dir),
            item_files_before,
            "a waited open loses no item file"
        );
        assert!(path.exists(), "the waited open leaves the index in place");
        let served = {
            let index = open_fresh(&path, &dir).unwrap();
            index.list().unwrap()
        };
        assert_eq!(
            served, expected,
            "the waited open leaves the index uncorrupted, still serving the full item-file board"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + real redb + spawned apg backlog list; run via cargo test-e2e"]
    fn an_expired_index_gate_refuses_the_read_and_leaves_the_index_intact() {
        let (repo, dir) = scratch_backlog("index-refuse");
        seed_board(&dir);
        let path = index_path(&repo.root);

        {
            let index = open_fresh(&path, &dir).unwrap();
            assert_eq!(index.list().unwrap().len(), 6, "all six items are indexed");
        }
        let item_files_before = snapshot(&dir);
        let index_before = std::fs::read(&path).unwrap();

        // Hold the gate across the child's whole 200 ms budget: the refusal is
        // deterministic, and costs the budget rather than the 10 s default.
        let gate = BacklogLock::acquire(&path).unwrap();
        let out = ApgCommand::new(&["backlog", "list"])
            .cwd(&repo.root)
            .env("APG_BACKLOG_INDEX_LOCK_BUDGET_MS", "200")
            .output();
        drop(gate);

        assert!(
            !out.status.success(),
            "a gate held past the budget refuses the open: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("backlog index") && err.contains("backlog.db"),
            "the refusal names the index path: {err}"
        );
        assert!(
            err.contains("held by another invocation"),
            "the refusal names the contention: {err}"
        );
        assert!(
            err.contains("waited") && err.contains("budget") && err.contains("retryable"),
            "the refusal names the wait, the budget and retryability: {err}"
        );

        assert_eq!(
            snapshot(&dir),
            item_files_before,
            "a refused open loses no item file"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            index_before,
            "a refused open neither corrupts nor drops the index"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree); run via cargo test-e2e"]
    fn an_item_file_round_trips_the_doing_substate_and_blocked_record() {
        let (repo, dir) = scratch_backlog("doing-substate");

        write_item(
            &dir,
            "dep-blocked",
            "---\nstate: doing\nrank: 1\nsubstate: blocked\nblocked: dependency\n---\ndep-blocked body\n",
        );
        write_item(
            &dir,
            "reason-blocked",
            "---\nstate: doing\nrank: 2\nsubstate: blocked\nblocked: reason waiting on review\n---\nreason-blocked body\n",
        );
        write_item(
            &dir,
            "plain-doing",
            "---\nstate: doing\nrank: 3\n---\nplain-doing body\n",
        );

        let loaded = load_dir(&dir).unwrap();
        assert_eq!(loaded.len(), 3, "every item file loads");
        let dep = loaded.iter().find(|item| item.id == "dep-blocked").unwrap();
        let reason = loaded
            .iter()
            .find(|item| item.id == "reason-blocked")
            .unwrap();
        let plain = loaded.iter().find(|item| item.id == "plain-doing").unwrap();

        assert_eq!(dep.state, BacklogState::Doing);
        assert_eq!(dep.substate, Some(DoingStatus::Blocked));
        assert_eq!(dep.blocked_reason, Some(BlockedReason::Dependency));
        assert_eq!(reason.state, BacklogState::Doing);
        assert_eq!(reason.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            reason.blocked_reason,
            Some(BlockedReason::Explicit("waiting on review".into()))
        );
        assert_eq!(plain.state, BacklogState::Doing);
        assert_eq!(plain.substate, None);
        assert_eq!(plain.blocked_reason, None);
        assert_eq!(plain.effective_doing_status(), DoingStatus::Active);

        for item in [dep, reason, plain] {
            let path = dir.join(format!("{}.md", item.id));
            let rendered = item.render();
            let reparsed = BacklogItem::parse(&path, &rendered).unwrap();
            assert_eq!(
                reparsed, *item,
                "render→parse round-trips the sub-state and blocked record for {}",
                item.id
            );
        }

        let index = open_fresh(&index_path(&repo.root), &dir).unwrap();
        let listed = index.list().unwrap();
        let listed_dep = listed.iter().find(|item| item.id == "dep-blocked").unwrap();
        assert_eq!(listed_dep.substate, Some(DoingStatus::Blocked));
        assert_eq!(listed_dep.blocked_reason, Some(BlockedReason::Dependency));
        let listed_reason = listed
            .iter()
            .find(|item| item.id == "reason-blocked")
            .unwrap();
        assert_eq!(listed_reason.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            listed_reason.blocked_reason,
            Some(BlockedReason::Explicit("waiting on review".into()))
        );
        let listed_plain = listed.iter().find(|item| item.id == "plain-doing").unwrap();
        assert_eq!(listed_plain.substate, None);
        assert_eq!(listed_plain.blocked_reason, None);
        assert_eq!(listed_plain.effective_doing_status(), DoingStatus::Active);

        drop(index);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree) + spawned apg; run via cargo test-e2e"]
    fn block_and_unblock_verbs_toggle_doing_substate() {
        let (repo, dir) = scratch_backlog("doing-block-unblock");

        write_item(
            &dir,
            "dep",
            "---\nstate: now\nrank: 10\nkind: feature\n---\ndep body\n",
        );
        write_item(
            &dir,
            "free",
            "---\nstate: next\nrank: 10\nkind: feature\n---\nfree body\n",
        );
        write_item(
            &dir,
            "blocked-dep",
            "---\nstate: doing\nrank: 10\nbucket: now\ndepends-on: dep\n---\nblocked-dep body\n",
        );
        write_item(
            &dir,
            "blocked-reason",
            "---\nstate: doing\nrank: 20\nbucket: now\n---\nblocked-reason body\n",
        );

        let assert_only_changed =
            |before: &BTreeMap<String, String>, after: &BTreeMap<String, String>, changed: &str| {
                assert_ne!(
                    before.get(changed),
                    after.get(changed),
                    "{changed} must be rewritten"
                );
                let mut expected = before.clone();
                expected.insert(changed.to_string(), after.get(changed).cloned().unwrap());
                assert_eq!(
                    after, &expected,
                    "only {changed} may change; every other item file stays byte-identical"
                );
            };

        // `block` refuses an item not in `doing` and writes nothing.
        let before = snapshot(&dir);
        let out = run_backlog(&repo, &["block", "free"]);
        assert!(
            !out.status.success(),
            "blocking a non-doing item must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("`free`") && stderr.contains("not `doing`"),
            "the refusal names the item and its state: {stderr}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "a refused block leaves every item file unchanged"
        );

        // A `doing` item with an unfinished `depends-on` records the dependency marker.
        let before = snapshot(&dir);
        let out = backlog_ok(&repo, &["block", "blocked-dep"]);
        assert!(
            out.contains("Blocked backlog item `blocked-dep`"),
            "block confirmation names the item: {out}"
        );
        let after = snapshot(&dir);
        assert_only_changed(&before, &after, "blocked-dep.md");
        let blocked = reread_item(&repo, "blocked-dep");
        assert_eq!(blocked.state, BacklogState::Doing);
        assert_eq!(blocked.substate, Some(DoingStatus::Blocked));
        assert_eq!(blocked.blocked_reason, Some(BlockedReason::Dependency));
        assert_eq!(blocked.depends_on, vec!["dep".to_string()]);
        let text = std::fs::read_to_string(backlog_item_path(&repo, "blocked-dep")).unwrap();
        assert!(
            text.lines().any(|line| line == "substate: blocked"),
            "the file records the blocked sub-state: {text}"
        );
        assert!(
            text.lines().any(|line| line == "blocked: dependency"),
            "the file records the dependency-blocked marker: {text}"
        );
        assert!(
            !text.lines().any(|line| line.starts_with("bucket:")),
            "the rewritten file emits no bucket line: {text}"
        );

        // `--reason <text>` records that explicit reason, not the dependency marker.
        let before = snapshot(&dir);
        let out = backlog_ok(
            &repo,
            &["block", "blocked-reason", "--reason", "waiting on review"],
        );
        assert!(
            out.contains("Blocked backlog item `blocked-reason`"),
            "block confirmation names the item: {out}"
        );
        let after = snapshot(&dir);
        assert_only_changed(&before, &after, "blocked-reason.md");
        let explicit = reread_item(&repo, "blocked-reason");
        assert_eq!(explicit.state, BacklogState::Doing);
        assert_eq!(explicit.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            explicit.blocked_reason,
            Some(BlockedReason::Explicit("waiting on review".into()))
        );
        let text = std::fs::read_to_string(backlog_item_path(&repo, "blocked-reason")).unwrap();
        assert!(
            text.lines()
                .any(|line| line == "blocked: reason waiting on review"),
            "the file records the explicit reason: {text}"
        );
        assert!(
            !text.lines().any(|line| line.starts_with("bucket:")),
            "the rewritten file emits no bucket line: {text}"
        );

        // `unblock` refuses an item that is not blocked.
        let before = snapshot(&dir);
        let out = run_backlog(&repo, &["unblock", "free"]);
        assert!(
            !out.status.success(),
            "unblocking a non-blocked item must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("`free`") && stderr.contains("not `doing.blocked`"),
            "the refusal names the item and its state: {stderr}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "a refused unblock leaves every item file unchanged"
        );

        // `unblock` refuses while a dependency is unfinished, naming it.
        let out = run_backlog(&repo, &["unblock", "blocked-dep"]);
        assert!(
            !out.status.success(),
            "unblocking with an unfinished dependency must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unfinished dependencies: dep"),
            "the refusal names the unfinished dependency: {stderr}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "a dependency refusal leaves every item file unchanged"
        );

        // `unblock` returns the blocked item to `doing.active`, rewriting only its own file.
        let before = snapshot(&dir);
        let out = backlog_ok(&repo, &["unblock", "blocked-reason"]);
        assert!(
            out.contains("Unblocked backlog item `blocked-reason`"),
            "unblock confirmation names the item: {out}"
        );
        let after = snapshot(&dir);
        assert_only_changed(&before, &after, "blocked-reason.md");
        let unblocked = reread_item(&repo, "blocked-reason");
        assert_eq!(unblocked.state, BacklogState::Doing);
        assert_eq!(unblocked.substate, Some(DoingStatus::Active));
        assert_eq!(unblocked.blocked_reason, None);
        assert_eq!(unblocked.effective_doing_status(), DoingStatus::Active);
        let text = std::fs::read_to_string(backlog_item_path(&repo, "blocked-reason")).unwrap();
        assert!(
            !text.lines().any(|line| line.starts_with("blocked:")),
            "a successful unblock leaves no `blocked:` line: {text}"
        );
        assert!(
            text.lines().any(|line| line == "substate: active"),
            "the file records the active sub-state: {text}"
        );

        // `unblock` refuses while another item is `doing.active`, naming it.
        let before = snapshot(&dir);
        let out = run_backlog(&repo, &["unblock", "blocked-dep"]);
        assert!(
            !out.status.success(),
            "unblocking while another item is doing.active must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("`blocked-reason`") && stderr.contains("doing.active"),
            "the refusal names the active blocker: {stderr}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "an active-blocker refusal leaves every item file unchanged"
        );

        // Re-block the active item, finish the dependency, then unblock `blocked-dep`.
        let out = backlog_ok(
            &repo,
            &["block", "blocked-reason", "--reason", "waiting again"],
        );
        assert!(
            out.contains("Blocked backlog item `blocked-reason`"),
            "block confirmation names the item: {out}"
        );
        backlog_ok(&repo, &["complete", "dep", "--merged"]);
        assert_eq!(reread_item(&repo, "dep").state, BacklogState::Done);

        let before = snapshot(&dir);
        let out = backlog_ok(&repo, &["unblock", "blocked-dep"]);
        assert!(
            out.contains("Unblocked backlog item `blocked-dep`"),
            "unblock confirmation names the item: {out}"
        );
        let after = snapshot(&dir);
        assert_only_changed(&before, &after, "blocked-dep.md");
        let unblocked = reread_item(&repo, "blocked-dep");
        assert_eq!(unblocked.state, BacklogState::Doing);
        assert_eq!(unblocked.substate, Some(DoingStatus::Active));
        assert_eq!(unblocked.blocked_reason, None);
        assert_eq!(
            unblocked.depends_on,
            vec!["dep".to_string()],
            "the dependency edge stays recorded"
        );
        assert_eq!(unblocked.effective_doing_status(), DoingStatus::Active);
        let text = std::fs::read_to_string(backlog_item_path(&repo, "blocked-dep")).unwrap();
        assert!(
            !text.lines().any(|line| line.starts_with("blocked:")),
            "a successful unblock leaves no `blocked:` line: {text}"
        );
        assert!(
            text.lines().any(|line| line == "substate: active"),
            "the file records the active sub-state: {text}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree) + spawned apg backlog list/board; run via cargo test-e2e"]
    fn doing_substate_rendering_covers_four_forms() {
        let (repo, dir) = scratch_backlog("doing-substate-render");

        // `dep-blocked` names its two unfinished dependencies in its own
        // `depends_on` order (`dep-b` before `dep-a`).
        write_item(
            &dir,
            "dep-a",
            "---\nstate: later\nrank: 10\nkind: feature\n---\ndep-a body\n",
        );
        write_item(
            &dir,
            "dep-b",
            "---\nstate: now\nrank: 10\nkind: feature\n---\ndep-b body\n",
        );
        write_item(
            &dir,
            "dep-blocked",
            "---\nstate: doing\nrank: 20\nkind: feature\nsubstate: blocked\nblocked: dependency\ndepends-on: dep-b, dep-a\n---\ndep-blocked body\n",
        );
        write_item(
            &dir,
            "reason-blocked",
            "---\nstate: doing\nrank: 30\nkind: feature\nsubstate: blocked\nblocked: reason waiting on review\n---\nreason-blocked body\n",
        );
        write_item(
            &dir,
            "bare-blocked",
            "---\nstate: doing\nrank: 40\nkind: feature\nsubstate: blocked\n---\nbare-blocked body\n",
        );
        write_item(
            &dir,
            "active-item",
            "---\nstate: doing\nrank: 10\nkind: feature\nsubstate: active\n---\nactive-item body\n",
        );
        write_item(
            &dir,
            "waiting",
            "---\nstate: now\nrank: 20\nkind: feature\ndepends-on: dep-a\n---\nwaiting body\n",
        );
        write_item(
            &dir,
            "free",
            "---\nstate: next\nrank: 10\nkind: feature\n---\nfree body\n",
        );

        let list_row = |list: &str, id: &str| -> String {
            list.lines()
                .find(|line| line.starts_with(&format!("{id}\t")))
                .unwrap_or_else(|| panic!("list serves {id}: {list}"))
                .to_string()
        };
        let board_row = |board: &str, id: &str| -> String {
            board
                .lines()
                .find(|line| line.starts_with(&format!("  {id}\t")))
                .unwrap_or_else(|| panic!("board serves {id}: {board}"))
                .to_string()
        };

        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list.lines().next(),
            Some("id\tkind\tstate\tblocked\treason\tbody\tdepends-on"),
            "list headers the seven columns: {list}"
        );
        for (index, row) in list.lines().skip(1).enumerate() {
            assert_eq!(
                row.split('\t').count(),
                7,
                "list row {} has seven columns: {row}",
                index + 1
            );
        }

        // The `active` doing form, with its reason cell empty.
        assert_eq!(
            list_row(&list, "active-item"),
            "active-item\tfeature\tdoing\tactive\t\tactive-item body\t",
            "list renders a doing item as active: {list}"
        );
        // The dependency-blocked form names each unfinished dependency in the
        // item's own `depends_on` order.
        assert_eq!(
            list_row(&list, "dep-blocked"),
            "dep-blocked\tfeature\tdoing\tblocked by dep-b, dep-a\t\tdep-blocked body\tdep-b, dep-a",
            "list names each unfinished dependency in order and carries the full depends-on list: {list}"
        );
        // The explicit-reason form.
        assert_eq!(
            list_row(&list, "reason-blocked"),
            "reason-blocked\tfeature\tdoing\tblocked (waiting on review)\t\treason-blocked body\t",
            "list renders the explicit blocked reason: {list}"
        );
        // The deterministic label for a `doing.blocked` item with no blocked record.
        assert_eq!(
            list_row(&list, "bare-blocked"),
            "bare-blocked\tfeature\tdoing\tblocked\t\tbare-blocked body\t",
            "list renders the bare blocked label: {list}"
        );
        // An unstarted item with an unfinished dependency renders no blocked marker.
        assert_eq!(
            list_row(&list, "waiting"),
            "waiting\tfeature\tnow\t\t\twaiting body\tdep-a",
            "an unstarted blocked-by-dependency item renders empty blocked and reason cells and carries its depends-on list: {list}"
        );
        // Every other non-done row without unfinished dependencies is unchanged.
        assert_eq!(
            list_row(&list, "free"),
            "free\tfeature\tnext\t\t\tfree body\t",
            "an unstarted item without dependencies is unchanged: {list}"
        );

        let board = backlog_ok(&repo, &["board"]);
        let headers: Vec<&str> = board
            .lines()
            .filter(|line| !line.starts_with("  "))
            .collect();
        assert_eq!(
            headers,
            vec!["later", "next", "now", "doing", "done"],
            "board keeps its five bucket headers and order: {board}"
        );

        assert_eq!(
            board_row(&board, "active-item"),
            "  active-item\t[feature]\tactive-item body\tactive",
            "board renders a doing item as active: {board}"
        );

        // The exact full board row for the dependency-blocked doing item: one
        // label cell in place of the legacy suffix, never a duplicate.
        let dep_board_row = board_row(&board, "dep-blocked");
        assert_eq!(
            dep_board_row, "  dep-blocked\t[feature]\tdep-blocked body\tblocked by dep-b, dep-a",
            "board appends the dependency label once: {board}"
        );
        assert_eq!(
            dep_board_row.matches("blocked by").count(),
            1,
            "the dependency label appears exactly once, never duplicated: {dep_board_row}"
        );
        assert_eq!(
            dep_board_row.split('\t').count(),
            4,
            "the doing board row carries a single trailing label cell: {dep_board_row}"
        );

        assert_eq!(
            board_row(&board, "reason-blocked"),
            "  reason-blocked\t[feature]\treason-blocked body\tblocked (waiting on review)",
            "board renders the explicit blocked reason: {board}"
        );
        assert_eq!(
            board_row(&board, "bare-blocked"),
            "  bare-blocked\t[feature]\tbare-blocked body\tblocked",
            "board renders the bare blocked label: {board}"
        );
        assert_eq!(
            board_row(&board, "waiting"),
            "  waiting\t[feature]\twaiting body",
            "an unstarted item with an unfinished dependency renders no blocked suffix: {board}"
        );
        assert_eq!(
            board_row(&board, "free"),
            "  free\t[feature]\tfree body",
            "an unstarted item without dependencies is unchanged: {board}"
        );

        // One dependency finished: the label names only the still-unfinished one.
        backlog_ok(&repo, &["complete", "dep-b", "--merged"]);
        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list_row(&list, "dep-blocked"),
            "dep-blocked\tfeature\tdoing\tblocked by dep-a\t\tdep-blocked body\tdep-b, dep-a",
            "the completed dependency leaves the label while the depends-on list stays full: {list}"
        );
        let board = backlog_ok(&repo, &["board"]);
        assert_eq!(
            board_row(&board, "dep-blocked"),
            "  dep-blocked\t[feature]\tdep-blocked body\tblocked by dep-a",
            "the board names only the unfinished dependency: {board}"
        );

        // Every dependency finished while still blocked: the resolved form.
        backlog_ok(&repo, &["complete", "dep-a", "--merged"]);
        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list_row(&list, "dep-blocked"),
            "dep-blocked\tfeature\tdoing\tblocked (resolved, awaiting the slot)\t\tdep-blocked body\tdep-b, dep-a",
            "list renders the resolved form while the item stays blocked and keeps its full depends-on list: {list}"
        );
        assert_eq!(
            list_row(&list, "waiting"),
            "waiting\tfeature\tnow\t\t\twaiting body\tdep-a",
            "an unstarted item still renders no blocked marker once its dependency is done and keeps its depends-on list: {list}"
        );
        let board = backlog_ok(&repo, &["board"]);
        assert_eq!(
            board_row(&board, "dep-blocked"),
            "  dep-blocked\t[feature]\tdep-blocked body\tblocked (resolved, awaiting the slot)",
            "board renders the resolved form while the item stays blocked: {board}"
        );
        assert_eq!(
            board_row(&board, "waiting"),
            "  waiting\t[feature]\twaiting body",
            "an unstarted item still has no blocked suffix once its dependency is done: {board}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree) + spawned apg; run via cargo test-e2e"]
    fn complete_merged_refuses_non_merging_kind_naming_dropped_path() {
        let (repo, dir) = scratch_backlog("complete-merged-kind-guard");
        // `spike` is the seeded `merge: false` kind; `feature` is `merge: true`.
        write_item(
            &dir,
            "spike-item",
            "---\nstate: doing\nrank: 10\nkind: spike\n---\nspike body\n",
        );
        write_item(
            &dir,
            "legacy",
            "---\nstate: doing\nrank: 20\n---\nlegacy body\n",
        );
        write_item(
            &dir,
            "ghost-item",
            "---\nstate: doing\nrank: 30\nkind: ghost\n---\nghost body\n",
        );
        write_item(
            &dir,
            "feature-item",
            "---\nstate: doing\nrank: 40\nkind: feature\n---\nfeature body\n",
        );

        // `--merged` on a `merge: false` kind refuses before writing, naming
        // the kind and the `--dropped` path, and leaves the item `doing`.
        let before = snapshot(&dir);
        let out = run_backlog(&repo, &["complete", "spike-item", "--merged"]);
        assert!(
            !out.status.success(),
            "--merged on a merge: false kind must refuse"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("`spike`"), "the refusal names the kind: {err}");
        assert!(
            err.contains("apg backlog complete spike-item --dropped"),
            "the refusal names the --dropped path: {err}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "a refused --merged writes no item file"
        );
        let item = reread_item(&repo, "spike-item");
        assert_eq!(item.state, BacklogState::Doing);
        assert_eq!(item.reason, None);

        // A merge: true kind's `--merged` still lands the item done/merged.
        backlog_ok(&repo, &["complete", "feature-item", "--merged"]);
        let item = reread_item(&repo, "feature-item");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(item.reason, Some(BacklogReason::Merged));

        // Absent kind or a kind with no definition is not `merge: false`:
        // `--merged` keeps its existing result, never refused as non-merging.
        backlog_ok(&repo, &["complete", "legacy", "--merged"]);
        let item = reread_item(&repo, "legacy");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(item.reason, Some(BacklogReason::Merged));
        backlog_ok(&repo, &["complete", "ghost-item", "--merged"]);
        let item = reread_item(&repo, "ghost-item");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(item.reason, Some(BacklogReason::Merged));

        // `--dropped` completes the `merge: false` kind as done/dropped.
        backlog_ok(&repo, &["complete", "spike-item", "--dropped"]);
        let item = reread_item(&repo, "spike-item");
        assert_eq!(item.state, BacklogState::Done);
        assert_eq!(item.reason, Some(BacklogReason::Dropped));

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg; run via cargo test-e2e"]
    fn project_start_refuses_while_another_item_is_active() {
        // Durable main checkout with the items seeded and committed; the seed
        // commits are backlog-only (freshness-blind), so main's scan stays
        // fresh for `project start`.
        let repo = durable_scanned_repo("p3-single-active", "alpha", "now");
        backlog_ok(
            &repo,
            &[
                "add",
                "beta",
                "--kind",
                "feature",
                "--body",
                "beta body",
                "--state",
                "now",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add", "dep", "--kind", "feature", "--body", "dep body", "--state", "now",
            ],
        );
        backlog_ok(
            &repo,
            &[
                "add",
                "gamma",
                "--kind",
                "feature",
                "--body",
                "gamma body",
                "--state",
                "now",
                "--depends-on",
                "dep",
            ],
        );
        repo.commit_all("seed beta and the dependency-gated gamma");
        let git = testutil::git2_repo(&repo);
        let list_row = |list: &str, id: &str| -> String {
            list.lines()
                .find(|line| line.starts_with(&format!("{id}\t")))
                .unwrap_or_else(|| panic!("list serves {id}: {list}"))
                .to_string()
        };
        let board_row = |board: &str, id: &str| -> String {
            board
                .lines()
                .find(|line| line.starts_with(&format!("  {id}\t")))
                .unwrap_or_else(|| panic!("board serves {id}: {board}"))
                .to_string()
        };

        // An unstarted item with an unfinished `depends-on` is unclaimable:
        // `project start` refuses naming the dependency id, creates nothing,
        // and the item stays unclaimed with no `doing` sub-state.
        let out = run_apg(&repo, &["project", "start", "gamma"]);
        assert!(
            !out.status.success(),
            "claiming gamma before `dep` is refused"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`gamma`") && err.contains("`dep`") && err.contains("unfinished"),
            "the refusal names the dependency id as unclaimable: {err}"
        );
        let gamma_wt = repo.project_worktree_dir("gamma");
        assert!(
            !gamma_wt.exists(),
            "a refused start creates no gamma worktree: {}",
            gamma_wt.display()
        );
        assert!(
            git.find_branch("gamma", git2::BranchType::Local).is_err(),
            "a refused start creates no gamma branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("gamma")
                .unwrap()
                .is_none(),
            "a refused start registers no gamma row"
        );
        let gamma_item = reread_item(&repo, "gamma");
        assert_eq!(gamma_item.state, BacklogState::Now);
        assert_eq!(
            gamma_item.substate, None,
            "an unstarted item carries no doing sub-state"
        );
        assert_eq!(gamma_item.blocked_reason, None);
        let gamma_text = std::fs::read_to_string(backlog_item_path(&repo, "gamma")).unwrap();
        assert!(
            !gamma_text.lines().any(|line| line.starts_with("bucket:")),
            "an unstarted item carries no bucket line: {gamma_text}"
        );
        assert!(
            !gamma_text.lines().any(|line| line.starts_with("substate:")),
            "an unstarted item carries no substate line: {gamma_text}"
        );
        assert!(
            !gamma_text.lines().any(|line| line.starts_with("blocked:")),
            "an unstarted item carries no blocked line: {gamma_text}"
        );
        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list_row(&list, "gamma"),
            "gamma\tfeature\tnow\t\t\tgamma body\tdep",
            "an unstarted item with an unfinished dependency renders empty blocked and reason cells and carries its depends-on list: {list}"
        );
        let board = backlog_ok(&repo, &["board"]);
        let gamma_board = board_row(&board, "gamma");
        assert_eq!(
            gamma_board, "  gamma\t[feature]\tgamma body",
            "an unstarted item with an unfinished dependency renders no blocked suffix: {board}"
        );
        assert!(!gamma_board.contains("blocked by"));

        // `apg project start alpha` with the calling session named claims alpha
        // into `doing.active`.
        let started = ApgCommand::new(&["project", "start", "alpha"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-alpha")
            .output();
        assert!(
            started.status.success(),
            "project start alpha: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        let alpha_item = reread_item(&repo, "alpha");
        assert_eq!(alpha_item.state, BacklogState::Doing);
        assert_eq!(alpha_item.substate, Some(DoingStatus::Active));
        let alpha_text = std::fs::read_to_string(backlog_item_path(&repo, "alpha")).unwrap();
        assert!(
            !alpha_text.lines().any(|line| line.starts_with("bucket:")),
            "the claim writes no bucket line: {alpha_text}"
        );
        assert!(
            alpha_text.lines().any(|line| line == "substate: active"),
            "the item file records the active sub-state: {alpha_text}"
        );
        let alpha_wt = repo.project_worktree_dir("alpha").canonicalize().unwrap();
        let reg = registry::Registry::open(&registry::registry_path(&repo.root)).unwrap();
        let alpha_row = reg
            .get("alpha")
            .unwrap()
            .expect("the claim registers the project");
        assert_eq!(
            alpha_row.owner.as_deref(),
            Some("session-alpha"),
            "the registry row owner is the calling session"
        );
        assert_eq!(alpha_row.worktree, alpha_wt);
        drop(reg);

        // While alpha is `doing.active`, starting beta refuses naming alpha,
        // its owning session and its worktree, creating nothing for beta.
        let out = run_apg(&repo, &["project", "start", "beta"]);
        assert!(
            !out.status.success(),
            "starting a second item while alpha is doing.active must refuse"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`alpha`"),
            "the refusal names the active item: {err}"
        );
        assert!(
            err.contains("session-alpha"),
            "the refusal names the owning session: {err}"
        );
        assert!(
            err.contains(alpha_wt.to_str().unwrap()),
            "the refusal names alpha's worktree path: {err}"
        );
        let beta_wt = repo.project_worktree_dir("beta");
        assert!(
            !beta_wt.exists(),
            "a refused start creates no beta worktree: {}",
            beta_wt.display()
        );
        assert!(
            git.find_branch("beta", git2::BranchType::Local).is_err(),
            "a refused start creates no beta branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("beta")
                .unwrap()
                .is_none(),
            "a refused start registers no beta row"
        );
        let beta_item = reread_item(&repo, "beta");
        assert_eq!(beta_item.state, BacklogState::Now, "beta stays unclaimed");
        assert_ne!(beta_item.state, BacklogState::Doing);
        assert_eq!(beta_item.substate, None, "beta carries no doing sub-state");
        let beta_text = std::fs::read_to_string(backlog_item_path(&repo, "beta")).unwrap();
        assert!(
            !beta_text.lines().any(|line| line.starts_with("bucket:")),
            "an unclaimed item carries no bucket line: {beta_text}"
        );
        let list = backlog_ok(&repo, &["list"]);
        assert_eq!(
            list_row(&list, "beta"),
            "beta\tfeature\tnow\t\t\tbeta body\t",
            "beta renders with empty blocked, reason and depends-on cells: {list}"
        );
        let board = backlog_ok(&repo, &["board"]);
        let beta_board = board_row(&board, "beta");
        assert_eq!(
            beta_board, "  beta\t[feature]\tbeta body",
            "beta renders with no blocked suffix: {board}"
        );
        assert!(!beta_board.contains("blocked by"));

        // Leave no registered project behind.
        apg_ok(&repo, &["project", "delete", "alpha"]);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg; run via cargo test-e2e"]
    fn project_start_allows_zero_active_and_keeps_blocked_items_blocked() {
        // Durable main checkout with alpha seeded and scanned; beta is added
        // and committed so the main checkout is clean for the second start.
        let repo = durable_scanned_repo("p3-zero-active", "alpha", "now");
        backlog_ok(
            &repo,
            &[
                "add",
                "beta",
                "--kind",
                "feature",
                "--body",
                "beta body",
                "--state",
                "now",
            ],
        );
        repo.commit_all("seed beta");
        let git = testutil::git2_repo(&repo);
        let backlog_dir = repo.apg_root().join("backlog");
        let active_ids = || -> Vec<String> {
            let mut ids: Vec<String> = load_dir(&backlog_dir)
                .unwrap()
                .into_iter()
                .filter(|item| {
                    item.state == BacklogState::Doing
                        && item.effective_doing_status() == DoingStatus::Active
                })
                .map(|item| item.id)
                .collect();
            ids.sort();
            ids
        };

        // Start alpha: the one active item, claimed into `doing.active`.
        let started = ApgCommand::new(&["project", "start", "alpha"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-alpha")
            .output();
        assert!(
            started.status.success(),
            "project start alpha: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        let alpha = reread_item(&repo, "alpha");
        assert_eq!(alpha.state, BacklogState::Doing);
        assert_eq!(alpha.substate, Some(DoingStatus::Active));
        let alpha_item_text = std::fs::read_to_string(backlog_item_path(&repo, "alpha")).unwrap();
        assert!(
            !alpha_item_text
                .lines()
                .any(|line| line.starts_with("bucket:")),
            "the claim writes no bucket line: {alpha_item_text}"
        );
        assert_eq!(active_ids(), vec!["alpha".to_string()]);
        let alpha_wt = repo.project_worktree_dir("alpha").canonicalize().unwrap();
        assert!(
            alpha_wt.is_dir(),
            "alpha's worktree exists: {}",
            alpha_wt.display()
        );
        let reg = registry::Registry::open(&registry::registry_path(&repo.root)).unwrap();
        let alpha_row = reg
            .get("alpha")
            .unwrap()
            .expect("the claim registers alpha");
        assert_eq!(alpha_row.owner.as_deref(), Some("session-alpha"));
        assert_eq!(alpha_row.worktree, alpha_wt);
        drop(reg);

        // Block alpha explicitly: zero `doing.active` items is legal. The
        // durable queue edit is committed by the user (backlog verbs never
        // auto-commit), keeping the main checkout clean for the next start.
        let out = backlog_ok(&repo, &["block", "alpha", "--reason", "waiting"]);
        assert!(
            out.contains("Blocked backlog item `alpha`"),
            "block confirmation names the item: {out}"
        );
        let alpha_blocked = reread_item(&repo, "alpha");
        assert_eq!(alpha_blocked.state, BacklogState::Doing);
        assert_eq!(alpha_blocked.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            alpha_blocked.blocked_reason,
            Some(BlockedReason::Explicit("waiting".into()))
        );
        let alpha_text = std::fs::read_to_string(backlog_item_path(&repo, "alpha")).unwrap();
        assert!(
            alpha_text.lines().any(|line| line == "substate: blocked"),
            "the file records the blocked sub-state: {alpha_text}"
        );
        assert!(
            alpha_text
                .lines()
                .any(|line| line == "blocked: reason waiting"),
            "the file records the explicit reason: {alpha_text}"
        );
        assert!(
            !alpha_text.lines().any(|line| line.starts_with("bucket:")),
            "the rewritten file emits no bucket line: {alpha_text}"
        );
        assert!(
            active_ids().is_empty(),
            "blocking the only active item leaves zero doing.active items: {:?}",
            active_ids()
        );
        repo.commit_all("block alpha");

        // With zero active items, starting beta succeeds and claims beta into
        // `doing.active`; alpha is not auto-started and stays `doing.blocked`.
        apg_ok(&repo, &["project", "start", "beta"]);
        let beta = reread_item(&repo, "beta");
        assert_eq!(beta.state, BacklogState::Doing);
        assert_eq!(beta.substate, Some(DoingStatus::Active));
        let beta_text = std::fs::read_to_string(backlog_item_path(&repo, "beta")).unwrap();
        assert!(
            !beta_text.lines().any(|line| line.starts_with("bucket:")),
            "the claim writes no bucket line: {beta_text}"
        );
        assert_eq!(active_ids(), vec!["beta".to_string()]);
        let beta_wt = repo.project_worktree_dir("beta");
        assert!(
            beta_wt.is_dir(),
            "beta's worktree exists: {}",
            beta_wt.display()
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("beta")
                .unwrap()
                .is_some(),
            "starting beta registers a beta row"
        );
        let alpha_still = reread_item(&repo, "alpha");
        assert_eq!(alpha_still.state, BacklogState::Doing);
        assert_eq!(alpha_still.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            alpha_still.blocked_reason,
            Some(BlockedReason::Explicit("waiting".into()))
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "alpha")).unwrap(),
            alpha_text,
            "starting beta leaves alpha's item file byte-identical"
        );
        assert!(
            alpha_wt.is_dir(),
            "starting beta leaves alpha's worktree untouched: {}",
            alpha_wt.display()
        );
        let reg = registry::Registry::open(&registry::registry_path(&repo.root)).unwrap();
        let alpha_row = reg
            .get("alpha")
            .unwrap()
            .expect("alpha keeps its registry row");
        assert_eq!(alpha_row.owner.as_deref(), Some("session-alpha"));
        assert_eq!(alpha_row.worktree, alpha_wt);
        drop(reg);

        // Deleting beta abandons it as `done` with reason `dropped` and returns
        // to zero active items without starting alpha.
        apg_ok(&repo, &["project", "delete", "beta"]);
        let beta_abandoned = reread_item(&repo, "beta");
        assert_eq!(
            beta_abandoned.state,
            BacklogState::Done,
            "deleting beta abandons it as `done`"
        );
        assert_eq!(
            beta_abandoned.reason,
            Some(BacklogReason::Dropped),
            "the abandoned beta records `reason: dropped`"
        );
        let beta_text = std::fs::read_to_string(backlog_item_path(&repo, "beta")).unwrap();
        assert!(
            !beta_text.lines().any(|line| line.starts_with("bucket:")),
            "the abandoned item carries no bucket line: {beta_text}"
        );
        assert!(
            active_ids().is_empty(),
            "deleting beta returns to zero doing.active items without starting alpha: {:?}",
            active_ids()
        );
        let alpha_after = reread_item(&repo, "alpha");
        assert_eq!(alpha_after.state, BacklogState::Doing);
        assert_eq!(alpha_after.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            alpha_after.blocked_reason,
            Some(BlockedReason::Explicit("waiting".into()))
        );
        assert_eq!(
            std::fs::read_to_string(backlog_item_path(&repo, "alpha")).unwrap(),
            alpha_text,
            "deleting beta leaves alpha's item file byte-identical"
        );
        assert!(
            alpha_wt.is_dir(),
            "deleting beta leaves alpha's worktree untouched: {}",
            alpha_wt.display()
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("alpha")
                .unwrap()
                .is_some(),
            "deleting beta leaves alpha's registry row"
        );
        assert!(
            !beta_wt.exists(),
            "deleting beta removes its worktree: {}",
            beta_wt.display()
        );
        assert!(
            git.find_branch("beta", git2::BranchType::Local).is_err(),
            "deleting beta deletes its branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("beta")
                .unwrap()
                .is_none(),
            "deleting beta removes its registry row"
        );

        // Leave no registered project behind.
        apg_ok(&repo, &["project", "delete", "alpha"]);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg project start; run via cargo test-e2e"]
    fn two_concurrent_project_starts_cannot_both_win() {
        // Durable main checkout with two claimable items, each in `now`, and a
        // fresh main scan; the second item's commit is backlog-only, so main
        // stays fresh for both starts.
        let repo = durable_scanned_repo("p3-concurrent-start", "one", "now");
        backlog_ok(
            &repo,
            &[
                "add", "two", "--kind", "feature", "--body", "two body", "--state", "now",
            ],
        );
        repo.commit_all("seed two");
        let git = testutil::git2_repo(&repo);

        // Hold the main checkout's spec lock in this process: both children are
        // separate processes, so they block on the shared doing-slot critical
        // section (the same extended flock `project start` takes before
        // `refuse_other_active`).
        let lock = apg::artifacts::acquire_spec_lock(&repo.apg_root()).unwrap();
        let mut one = ApgCommand::new(&["project", "start", "one"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-one")
            .spawn();
        let mut two = ApgCommand::new(&["project", "start", "two"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-two")
            .spawn();

        // Rendezvous: a bounded poll proves neither child exits while the lock
        // is held; a slow start also stays alive and proceeds on release.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            for (label, child) in [("one", &mut one), ("two", &mut two)] {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!(
                        "`apg project start {label}` exited while the spec lock was held: {status}"
                    );
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        drop(lock);

        let out_one = one.wait_with_output().unwrap();
        let out_two = two.wait_with_output().unwrap();
        assert_ne!(
            out_one.status.success(),
            out_two.status.success(),
            "exactly one concurrent start wins: one={} two={}",
            String::from_utf8_lossy(&out_one.stderr),
            String::from_utf8_lossy(&out_two.stderr)
        );
        let (winner, loser, _win_out, lose_out) = if out_one.status.success() {
            ("one", "two", &out_one, &out_two)
        } else {
            ("two", "one", &out_two, &out_one)
        };
        let winner_session = format!("session-{winner}");

        // The loser refuses naming the winner's item, its owning session and
        // its worktree, and leaves no branch, worktree, registry row or claim.
        let err = String::from_utf8_lossy(&lose_out.stderr);
        let winner_wt = repo.project_worktree_dir(winner).canonicalize().unwrap();
        assert!(
            err.contains(&format!("`{winner}`")),
            "the loser's refusal names the winning item: {err}"
        );
        assert!(
            err.contains(&winner_session),
            "the loser's refusal names the owning session: {err}"
        );
        assert!(
            err.contains(winner_wt.to_str().unwrap()),
            "the loser's refusal names the winner's worktree path: {err}"
        );
        let loser_wt = repo.project_worktree_dir(loser);
        assert!(
            !loser_wt.exists(),
            "the loser creates no worktree: {}",
            loser_wt.display()
        );
        assert!(
            git.find_branch(loser, git2::BranchType::Local).is_err(),
            "the loser creates no branch"
        );
        let reg = registry::Registry::open(&registry::registry_path(&repo.root)).unwrap();
        assert!(
            reg.get(loser).unwrap().is_none(),
            "the loser registers no project row"
        );
        let loser_item = reread_item(&repo, loser);
        assert_eq!(
            loser_item.state,
            BacklogState::Now,
            "the loser stays unclaimed"
        );
        assert_eq!(loser_item.substate, None);
        let loser_text = std::fs::read_to_string(backlog_item_path(&repo, loser)).unwrap();
        assert!(
            !loser_text.lines().any(|line| line.starts_with("bucket:")),
            "the loser's item carries no bucket line: {loser_text}"
        );

        // The winner's item, branch, worktree and registry row all exist; the
        // claim writes no bucket line.
        let winner_item = reread_item(&repo, winner);
        assert_eq!(winner_item.state, BacklogState::Doing);
        assert_eq!(winner_item.substate, Some(DoingStatus::Active));
        let winner_text = std::fs::read_to_string(backlog_item_path(&repo, winner)).unwrap();
        assert!(
            !winner_text.lines().any(|line| line.starts_with("bucket:")),
            "the winner's claim writes no bucket line: {winner_text}"
        );
        assert!(
            git.find_branch(winner, git2::BranchType::Local).is_ok(),
            "the winner creates its branch"
        );
        assert!(
            winner_wt.is_dir(),
            "the winner's worktree exists: {}",
            winner_wt.display()
        );
        let winner_row = reg
            .get(winner)
            .unwrap()
            .expect("the winner registers its project row");
        assert_eq!(winner_row.owner.as_deref(), Some(winner_session.as_str()));
        assert_eq!(winner_row.worktree, winner_wt);
        drop(reg);

        // Exactly one item is doing.active in the queue.
        let active: Vec<String> = load_dir(&repo.apg_root().join("backlog"))
            .unwrap()
            .into_iter()
            .filter(|item| {
                item.state == BacklogState::Doing
                    && item.effective_doing_status() == DoingStatus::Active
            })
            .map(|item| item.id)
            .collect();
        assert_eq!(active, vec![winner.to_string()]);

        // Leave no registered project behind.
        apg_ok(&repo, &["project", "delete", winner]);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg project start and backlog unblock; run via cargo test-e2e"]
    fn concurrent_start_and_unblock_cannot_both_win() {
        // Durable main checkout with item `one` claimable in `now` and a fresh
        // main scan. Start `one` so its item is doing.active with a real
        // project row, then block it with an explicit reason: the claim of
        // `two` and the unblock of `one` now compete for the single active slot.
        let repo = durable_scanned_repo("p3-concurrent-start-unblock", "one", "now");
        let started = ApgCommand::new(&["project", "start", "one"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-one")
            .output();
        assert!(
            started.status.success(),
            "`apg project start one` failed: stdout={} stderr={}",
            String::from_utf8_lossy(&started.stdout),
            String::from_utf8_lossy(&started.stderr)
        );
        backlog_ok(&repo, &["block", "one", "--reason", "waiting on review"]);
        backlog_ok(
            &repo,
            &[
                "add", "two", "--kind", "feature", "--body", "two body", "--state", "now",
            ],
        );
        repo.commit_all("seed two");

        // Hold the main checkout's spec lock in this process: both children are
        // separate processes, so they block on the shared doing-slot critical
        // section (the same extended flock `project start` and `unblock` take).
        let lock = apg::artifacts::acquire_spec_lock(&repo.apg_root()).unwrap();
        let mut start = ApgCommand::new(&["project", "start", "two"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-two")
            .spawn();
        let mut unblock = ApgCommand::new(&["backlog", "unblock", "one"])
            .cwd(&repo.root)
            .spawn();

        // Rendezvous: a bounded poll proves neither child exits while the lock
        // is held; a slow command also stays alive and proceeds on release.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            for (label, child) in [
                ("project start two", &mut start),
                ("backlog unblock one", &mut unblock),
            ] {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("`apg {label}` exited while the spec lock was held: {status}");
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        drop(lock);

        let out_start = start.wait_with_output().unwrap();
        let out_unblock = unblock.wait_with_output().unwrap();
        assert_ne!(
            out_start.status.success(),
            out_unblock.status.success(),
            "exactly one concurrent transition wins: project start={} backlog unblock={}",
            String::from_utf8_lossy(&out_start.stderr),
            String::from_utf8_lossy(&out_unblock.stderr)
        );

        // Exactly one of the two items is doing.active; the winner is the
        // active item the loser's refusal must name.
        let active: Vec<String> = load_dir(&repo.apg_root().join("backlog"))
            .unwrap()
            .into_iter()
            .filter(|item| {
                item.state == BacklogState::Doing
                    && item.effective_doing_status() == DoingStatus::Active
            })
            .map(|item| item.id)
            .collect();
        assert_eq!(
            active.len(),
            1,
            "exactly one item is doing.active: {active:?}"
        );

        if out_start.status.success() {
            // `project start two` won the slot: `unblock one` refuses naming
            // the active item `two`.
            let err = String::from_utf8_lossy(&out_unblock.stderr);
            assert!(
                err.contains("`two`"),
                "a refused unblock names the active item: {err}"
            );
            assert_eq!(active, vec!["two".to_string()]);
            let two = reread_item(&repo, "two");
            assert_eq!(two.state, BacklogState::Doing);
            assert_eq!(two.substate, Some(DoingStatus::Active));
            let one = reread_item(&repo, "one");
            assert_eq!(one.state, BacklogState::Doing);
            assert_eq!(one.substate, Some(DoingStatus::Blocked));
            assert_eq!(
                one.blocked_reason,
                Some(BlockedReason::Explicit("waiting on review".into())),
                "the lost unblock leaves `one` blocked"
            );
            apg_ok(&repo, &["project", "delete", "two"]);
        } else {
            // `backlog unblock one` won the slot: `project start two` refuses
            // naming the active item `one`, its owning session and its worktree.
            let err = String::from_utf8_lossy(&out_start.stderr);
            assert!(
                err.contains("`one`"),
                "a refused start names the active item: {err}"
            );
            assert!(
                err.contains("session-one"),
                "a refused start names the active item's owning session: {err}"
            );
            let one_wt = repo.project_worktree_dir("one").canonicalize().unwrap();
            assert!(
                err.contains(one_wt.to_str().unwrap()),
                "a refused start names the active item's worktree: {err}"
            );
            assert_eq!(active, vec!["one".to_string()]);
            let one = reread_item(&repo, "one");
            assert_eq!(one.state, BacklogState::Doing);
            assert_eq!(one.substate, Some(DoingStatus::Active));
            assert_eq!(one.blocked_reason, None);
            let two = reread_item(&repo, "two");
            assert_eq!(
                two.state,
                BacklogState::Now,
                "the refused start leaves `two` unclaimed"
            );
            assert_eq!(two.substate, None);
            let two_text = std::fs::read_to_string(backlog_item_path(&repo, "two")).unwrap();
            assert!(
                !two_text.lines().any(|line| line.starts_with("bucket:")),
                "the refused item carries no bucket line: {two_text}"
            );
            let git = testutil::git2_repo(&repo);
            assert!(
                git.find_branch("two", git2::BranchType::Local).is_err(),
                "the refused start creates no branch"
            );
            assert!(
                !repo.project_worktree_dir("two").exists(),
                "the refused start creates no worktree"
            );
            let reg = registry::Registry::open(&registry::registry_path(&repo.root)).unwrap();
            assert!(
                reg.get("two").unwrap().is_none(),
                "the refused start registers no project row"
            );
        }

        // Leave no registered project behind.
        apg_ok(&repo, &["project", "delete", "one"]);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg backlog block and project delete; run via cargo test-e2e"]
    fn block_and_delete_wait_on_the_slot_lock() {
        // Durable main checkout holding one `doing.blocked` project (`blocked`)
        // and one `doing.active` project (`active`) before the lock is taken.
        let repo = durable_scanned_repo("p3-block-delete-slot", "blocked", "now");
        let started = ApgCommand::new(&["project", "start", "blocked"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-blocked")
            .output();
        assert!(
            started.status.success(),
            "`apg project start blocked` failed: stdout={} stderr={}",
            String::from_utf8_lossy(&started.stdout),
            String::from_utf8_lossy(&started.stderr)
        );
        backlog_ok(
            &repo,
            &["block", "blocked", "--reason", "waiting on review"],
        );
        let blocked_item = reread_item(&repo, "blocked");
        assert_eq!(blocked_item.state, BacklogState::Doing);
        assert_eq!(blocked_item.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            blocked_item.blocked_reason,
            Some(BlockedReason::Explicit("waiting on review".into()))
        );
        let blocked_text = std::fs::read_to_string(backlog_item_path(&repo, "blocked")).unwrap();
        assert!(
            !blocked_text.lines().any(|line| line.starts_with("bucket:")),
            "the blocked item carries no bucket line: {blocked_text}"
        );

        backlog_ok(
            &repo,
            &[
                "add",
                "active",
                "--kind",
                "feature",
                "--body",
                "active body",
                "--state",
                "now",
            ],
        );
        repo.commit_all("seed active and block blocked");
        let started = ApgCommand::new(&["project", "start", "active"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-active")
            .output();
        assert!(
            started.status.success(),
            "`apg project start active` failed: stdout={} stderr={}",
            String::from_utf8_lossy(&started.stdout),
            String::from_utf8_lossy(&started.stderr)
        );
        let active_item = reread_item(&repo, "active");
        assert_eq!(active_item.state, BacklogState::Doing);
        assert_eq!(active_item.substate, Some(DoingStatus::Active));
        let active_item_text = std::fs::read_to_string(backlog_item_path(&repo, "active")).unwrap();
        assert!(
            !active_item_text
                .lines()
                .any(|line| line.starts_with("bucket:")),
            "the active claim writes no bucket line: {active_item_text}"
        );
        let blocked_wt = repo.project_worktree_dir("blocked");
        assert!(
            blocked_wt.is_dir(),
            "blocked's worktree exists before delete: {}",
            blocked_wt.display()
        );

        // Hold the main checkout's spec lock in this process: both children are
        // separate processes, so they block on the shared doing-slot critical
        // section (`backlog block` and `project delete` both take it).
        let lock = apg::artifacts::acquire_spec_lock(&repo.apg_root()).unwrap();
        let mut block = ApgCommand::new(&[
            "backlog",
            "block",
            "active",
            "--reason",
            "waiting on the slot",
        ])
        .cwd(&repo.root)
        .spawn();
        let mut delete = ApgCommand::new(&["project", "delete", "blocked"])
            .cwd(&repo.root)
            .spawn();

        // Rendezvous: a bounded poll proves neither child exits while the lock
        // is held; a slow command also stays alive and proceeds on release.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            for (label, child) in [
                ("backlog block active", &mut block),
                ("project delete blocked", &mut delete),
            ] {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("`apg {label}` exited while the spec lock was held: {status}");
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        drop(lock);

        let out_block = block.wait_with_output().unwrap();
        let out_delete = delete.wait_with_output().unwrap();
        assert!(
            out_block.status.success(),
            "`apg backlog block active` failed after the lock released: stdout={} stderr={}",
            String::from_utf8_lossy(&out_block.stdout),
            String::from_utf8_lossy(&out_block.stderr)
        );
        assert!(
            out_delete.status.success(),
            "`apg project delete blocked` failed after the lock released: stdout={} stderr={}",
            String::from_utf8_lossy(&out_delete.stdout),
            String::from_utf8_lossy(&out_delete.stderr)
        );

        // The active item is now `doing.blocked` with the explicit reason and
        // no bucket line.
        let active_blocked = reread_item(&repo, "active");
        assert_eq!(active_blocked.state, BacklogState::Doing);
        assert_eq!(active_blocked.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            active_blocked.blocked_reason,
            Some(BlockedReason::Explicit("waiting on the slot".into()))
        );
        let active_text = std::fs::read_to_string(backlog_item_path(&repo, "active")).unwrap();
        assert!(
            !active_text.lines().any(|line| line.starts_with("bucket:")),
            "the rewritten file emits no bucket line: {active_text}"
        );
        assert!(
            active_text.lines().any(|line| line == "substate: blocked"),
            "the active item records the blocked sub-state: {active_text}"
        );
        assert!(
            active_text
                .lines()
                .any(|line| line == "blocked: reason waiting on the slot"),
            "the active item records the explicit reason: {active_text}"
        );

        // The blocked project's item is abandoned as `done` with reason
        // `dropped` and its worktree, branch and registry row are gone.
        let blocked_abandoned = reread_item(&repo, "blocked");
        assert_eq!(
            blocked_abandoned.state,
            BacklogState::Done,
            "deleting blocked abandons its item as `done`"
        );
        assert_eq!(
            blocked_abandoned.reason,
            Some(BacklogReason::Dropped),
            "the abandoned blocked item records `reason: dropped`"
        );
        let blocked_text = std::fs::read_to_string(backlog_item_path(&repo, "blocked")).unwrap();
        assert!(
            !blocked_text.lines().any(|line| line.starts_with("bucket:")),
            "the abandoned item carries no bucket line: {blocked_text}"
        );
        let git = testutil::git2_repo(&repo);
        assert!(
            !blocked_wt.exists(),
            "deleting blocked removes its worktree: {}",
            blocked_wt.display()
        );
        assert!(
            git.find_branch("blocked", git2::BranchType::Local).is_err(),
            "deleting blocked deletes its branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("blocked")
                .unwrap()
                .is_none(),
            "deleting blocked removes its registry row"
        );
        assert!(
            repo.project_worktree_dir("active").is_dir(),
            "deleting blocked leaves active's worktree untouched"
        );

        // Leave no registered project behind.
        apg_ok(&repo, &["project", "delete", "active"]);
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree) + spawned apg backlog unblock; run via cargo test-e2e"]
    fn unblock_refuses_a_legacy_two_doing_queue_with_the_fix() {
        let (repo, dir) = scratch_backlog("unblock-legacy-two-doing");
        let ids = ["legacy-a", "legacy-b"];

        write_item(
            &dir,
            "legacy-a",
            "---\nstate: doing\nrank: 10\nkind: feature\n---\nlegacy-a body\n",
        );
        write_item(
            &dir,
            "legacy-b",
            "---\nstate: doing\nrank: 20\nkind: feature\n---\nlegacy-b body\n",
        );
        let bytes = |id: &str| std::fs::read(dir.join(format!("{id}.md"))).unwrap();
        let before: Vec<Vec<u8>> = ids.iter().map(|id| bytes(id)).collect();

        let out = run_backlog(&repo, &["unblock", "legacy-a"]);
        assert!(
            !out.status.success(),
            "unblocking one of two legacy sub-state-less doing items exits non-zero"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        for id in ids {
            assert!(
                err.contains(&format!("`{id}` (`apg/backlog/{id}.md`)")),
                "the legacy item `{id}` is named with its item file: {err}"
            );
        }
        for fix in [
            "declare each item's sub-state explicitly",
            "apg project delete",
        ] {
            assert!(
                err.contains(fix),
                "the refusal names the fix `{fix}`: {err}"
            );
        }
        let after: Vec<Vec<u8>> = ids.iter().map(|id| bytes(id)).collect();
        assert_eq!(
            before, after,
            "every item file stays byte-identical: no sub-state is coerced or written"
        );
        for id in ids {
            let item = reread_item(&repo, id);
            assert_eq!(item.state, BacklogState::Doing, "`{id}` stays state doing");
            let text = String::from_utf8(bytes(id)).unwrap();
            assert!(
                !text.lines().any(|line| line.starts_with("substate:")),
                "no sub-state line is added to `{id}`: {text}"
            );
        }

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg; run via cargo test-e2e"]
    fn project_start_refuses_a_legacy_two_doing_queue_with_the_fix() {
        let repo = durable_scanned_repo("p5-start-legacy-two-doing", "legacy-a", "doing");
        let dir = repo.apg_root().join("backlog");
        write_item(
            &dir,
            "legacy-b",
            "---\nstate: doing\nrank: 20\nkind: feature\n---\nlegacy-b body\n",
        );
        repo.commit_all("seed the second legacy doing item");
        let git = testutil::git2_repo(&repo);
        let ids = ["legacy-a", "legacy-b"];
        let bytes = |id: &str| std::fs::read(dir.join(format!("{id}.md"))).unwrap();
        let before: Vec<Vec<u8>> = ids.iter().map(|id| bytes(id)).collect();

        let out = run_apg(&repo, &["project", "start", "legacy-a"]);
        assert!(
            !out.status.success(),
            "starting a project from a legacy two-doing queue exits non-zero"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        for id in ids {
            assert!(
                err.contains(&format!("`{id}` (`apg/backlog/{id}.md`)")),
                "the legacy item `{id}` is named with its item file: {err}"
            );
        }
        for fix in [
            "declare each item's sub-state explicitly",
            "apg project delete",
        ] {
            assert!(
                err.contains(fix),
                "the refusal names the fix `{fix}`: {err}"
            );
        }
        let wt = repo.project_worktree_dir("legacy-a");
        assert!(
            !wt.exists(),
            "a refused start creates no legacy-a worktree: {}",
            wt.display()
        );
        assert!(
            git.find_branch("legacy-a", git2::BranchType::Local)
                .is_err(),
            "a refused start creates no legacy-a branch"
        );
        assert!(
            registry::Registry::open(&registry::registry_path(&repo.root))
                .unwrap()
                .get("legacy-a")
                .unwrap()
                .is_none(),
            "a refused start registers no legacy-a row"
        );
        let after: Vec<Vec<u8>> = ids.iter().map(|id| bytes(id)).collect();
        assert_eq!(
            before, after,
            "every item file stays byte-identical: no sub-state is coerced or written"
        );
        for id in ids {
            let item = reread_item(&repo, id);
            assert_eq!(item.state, BacklogState::Doing, "`{id}` stays state doing");
            let text = String::from_utf8(bytes(id)).unwrap();
            assert!(
                !text.lines().any(|line| line.starts_with("substate:")),
                "no sub-state line is added to `{id}`: {text}"
            );
        }
        assert!(
            repo.is_clean(),
            "a legacy refusal leaves the main checkout clean"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree) + spawned apg backlog prune; run via cargo test-e2e"]
    fn prune_refuses_an_existing_archive_file_in_durable_mode() {
        let (repo, dir) = scratch_backlog("prune-archive-collision");
        set_durable(&repo, true);
        write_item(
            &dir,
            "x",
            "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\nx body\n",
        );
        let archive_path = dir.join("archive").join("x.md");
        std::fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
        std::fs::write(&archive_path, "earlier archived content\n").unwrap();
        let item_before = std::fs::read(dir.join("x.md")).unwrap();

        let out = run_backlog(&repo, &["prune", "x", "--yes"]);
        assert!(
            !out.status.success(),
            "pruning onto an existing archive file exits non-zero"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(&format!(
                "refused: the archive file `{}` already exists",
                archive_path.canonicalize().unwrap().display()
            )),
            "the refusal names the existing archive file: {err}"
        );
        assert_eq!(
            std::fs::read(&archive_path).unwrap(),
            b"earlier archived content\n",
            "the earlier archive file is kept intact"
        );
        assert_eq!(
            std::fs::read(dir.join("x.md")).unwrap(),
            item_before,
            "the selected item stays in the queue"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS (scratch apg/backlog tree) + spawned apg backlog prune/archive; run via cargo test-e2e"]
    fn prune_and_archive_refuse_an_invalid_durable_config() {
        for (tag, config) in [
            ("retention-malformed-config", "{ not json\n"),
            ("retention-non-boolean-durable", "{\"durable\": \"yes\"}\n"),
        ] {
            let (repo, dir) = scratch_backlog(tag);
            set_durable(&repo, true);
            std::fs::write(repo.root.join("apg/config.json"), config).unwrap();
            write_item(
                &dir,
                "x",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\nx body\n",
            );
            let item = dir.join("x.md");
            let before = std::fs::read(&item).unwrap();

            let out = run_backlog(&repo, &["prune", "x", "--yes"]);
            assert!(
                !out.status.success(),
                "prune refuses the invalid config `{config}`"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("apg/config.json"),
                "the refusal names the config: {err}"
            );
            assert_eq!(
                std::fs::read(&item).unwrap(),
                before,
                "the selected item is not deleted on an invalid config"
            );
            assert!(
                !dir.join("archive/x.md").exists(),
                "no archive file is created on an invalid config"
            );

            let out = run_backlog(&repo, &["archive", "x"]);
            assert!(
                !out.status.success(),
                "archive refuses the invalid config `{config}`"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("apg/config.json"),
                "the refusal names the config: {err}"
            );
            assert!(
                !err.contains("local backlog mode"),
                "archive does not report local mode: {err}"
            );
            assert_eq!(
                std::fs::read(&item).unwrap(),
                before,
                "the archived item stays in the queue on an invalid config"
            );

            testutil::remove(&repo);
        }
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg backlog archive/list/board; run via cargo test-e2e"]
    fn archive_moves_a_done_item_as_one_staged_rename_in_durable_mode() {
        let (repo, dir) = scratch_backlog("durable-archive");
        set_durable(&repo, true);
        write_item(
            &dir,
            "done-a",
            "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-a body\n",
        );
        write_item(
            &dir,
            "done-b",
            "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndone-b body\n",
        );
        write_item(
            &dir,
            "next-a",
            "---\nstate: next\nrank: 10\nkind: feature\n---\nnext-a body\n",
        );
        repo.commit_all("durable archive fixture");
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&["done-a", "done-b", "next-a"]),
            "the durable fixture tracks its committed items"
        );
        let archived = std::fs::read(dir.join("done-a.md")).unwrap();
        let list_before = backlog_ok(&repo, &["list"]);
        let board_before = backlog_ok(&repo, &["board"]);
        let git = testutil::git2_repo(&repo);
        let base = git.head().unwrap().peel_to_commit().unwrap().id();

        let out = backlog_ok(&repo, &["archive", "done-a"]);
        assert!(
            out.contains("Archived backlog item `done-a` to apg/backlog/archive/done-a.md"),
            "archive names the moved item and destination: {out}"
        );

        assert!(
            !dir.join("done-a.md").exists(),
            "the archived item leaves the queue"
        );
        assert_eq!(
            std::fs::read(dir.join("archive/done-a.md")).unwrap(),
            archived,
            "the archived file keeps its content byte-for-byte"
        );
        let mut expected = expected_backlog_paths(&["done-b", "next-a"]);
        expected.push("apg/backlog/archive/done-a.md".to_string());
        expected.sort();
        assert_eq!(
            tracked_backlog(&repo),
            expected,
            "the index tracks only the archive destination"
        );
        assert_eq!(
            git_lines(&repo, &["diff", "--cached", "--name-status", "-M"]),
            vec!["R100\tapg/backlog/done-a.md\tapg/backlog/archive/done-a.md".to_string()],
            "the move is one staged rename, not a delete plus add"
        );
        assert!(
            git_lines(&repo, &["diff", "--name-status"]).is_empty(),
            "archive leaves no unstaged working-tree change"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert_eq!(head, base, "archive commits nothing");
        assert!(
            commits_between(&git, head, base).is_empty(),
            "archive adds no commit between base and HEAD"
        );

        let list_after = backlog_ok(&repo, &["list"]);
        let board_after = backlog_ok(&repo, &["board"]);
        assert_eq!(
            list_after.lines().collect::<Vec<_>>(),
            list_before
                .lines()
                .filter(|line| !line.contains("done-a"))
                .collect::<Vec<_>>(),
            "list keeps every remaining row unchanged and drops the archived item"
        );
        assert_eq!(
            board_after.lines().collect::<Vec<_>>(),
            board_before
                .lines()
                .filter(|line| !line.contains("done-a"))
                .collect::<Vec<_>>(),
            "board keeps every remaining row unchanged and drops the archived item"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg backlog prune; run via cargo test-e2e"]
    fn prune_keep_done_selects_by_queue_order_after_a_dry_run_that_touches_nothing() {
        let (repo, dir) = scratch_backlog("durable-prune-keep-done");
        set_durable(&repo, true);
        // Written out of queue order: queue order is rank then id (done-a and
        // done-b tie on rank 10, so the id breaks the tie).
        for (id, rank, reason) in [
            ("done-d", 30, "dropped"),
            ("done-c", 20, "merged"),
            ("done-b", 10, "dropped"),
            ("done-a", 10, "merged"),
        ] {
            write_item(
                &dir,
                id,
                &format!(
                    "---\nstate: done\nrank: {rank}\nkind: feature\nreason: {reason}\n---\n{id} body\n"
                ),
            );
        }
        write_item(
            &dir,
            "next-a",
            "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: done-c, done-d\n---\nnext-a body\n",
        );
        repo.commit_all("durable keep-done fixture");
        let before = snapshot(&dir);
        let tracked_before = tracked_backlog(&repo);
        let git = testutil::git2_repo(&repo);
        let base = git.head().unwrap().peel_to_commit().unwrap().id();

        let out = backlog_ok(&repo, &["prune", "--keep-done", "2"]);
        for line in [
            "would archive backlog item `done-c`",
            "would archive backlog item `done-d`",
            "would rewrite dependent backlog item `next-a` (removing `done-c`, `done-d` from `depends-on`)",
            "would archive 2 items",
        ] {
            assert!(out.contains(line), "dry run prints `{line}`: {out}");
        }
        assert!(
            !out.contains("would archive backlog item `done-a`")
                && !out.contains("would archive backlog item `done-b`"),
            "the first two done items in queue order are kept: {out}"
        );
        assert_eq!(snapshot(&dir), before, "dry run changes no item file");
        assert_eq!(
            tracked_backlog(&repo),
            tracked_before,
            "dry run changes no index entry"
        );
        assert!(
            git_lines(&repo, &["status", "--porcelain"]).is_empty(),
            "dry run leaves the working tree and index untouched"
        );
        assert!(
            !dir.join("archive").exists(),
            "dry run creates no archive directory"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert!(
            commits_between(&git, head, base).is_empty(),
            "dry run commits nothing"
        );

        let out = backlog_ok(&repo, &["prune", "--keep-done", "2", "--yes"]);
        for line in [
            "Archived backlog item `done-c` to apg/backlog/archive/done-c.md",
            "Archived backlog item `done-d` to apg/backlog/archive/done-d.md",
            "Rewrote dependent backlog item `next-a` (removing `done-c`, `done-d` from `depends-on`)",
            "Archived 2 items",
        ] {
            assert!(out.contains(line), "--yes prints `{line}`: {out}");
        }
        for id in ["done-a", "done-b"] {
            assert!(
                dir.join(format!("{id}.md")).is_file(),
                "{id} is kept in the queue"
            );
        }
        for id in ["done-c", "done-d"] {
            assert!(
                dir.join("archive").join(format!("{id}.md")).is_file(),
                "{id} is archived"
            );
            assert!(
                !dir.join(format!("{id}.md")).exists(),
                "{id} leaves the queue"
            );
        }
        assert!(
            reread_item(&repo, "next-a").depends_on.is_empty(),
            "the dependent's pruned ids are stripped"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert!(
            commits_between(&git, head, base).is_empty(),
            "--yes commits nothing"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg backlog prune; run via cargo test-e2e"]
    fn prune_reason_dry_run_and_yes_apply_only_the_matching_reason() {
        let (repo, dir) = scratch_backlog("durable-prune-reason");
        set_durable(&repo, true);
        for (id, content) in [
            (
                "done-m1",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-m1 body\n",
            ),
            (
                "done-d1",
                "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndone-d1 body\n",
            ),
            (
                "done-m2",
                "---\nstate: done\nrank: 30\nkind: feature\nreason: merged\n---\ndone-m2 body\n",
            ),
            (
                "next-a",
                "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: done-m1\n---\nnext-a body\n",
            ),
            (
                "later-a",
                "---\nstate: later\nrank: 10\nkind: feature\n---\nlater-a body\n",
            ),
        ] {
            write_item(&dir, id, content);
        }
        repo.commit_all("durable prune reason fixture");
        let before = snapshot(&dir);
        let tracked_before = tracked_backlog(&repo);
        let git = testutil::git2_repo(&repo);
        let base = git.head().unwrap().peel_to_commit().unwrap().id();

        let out = backlog_ok(&repo, &["prune", "--reason", "merged"]);
        for line in [
            "would archive backlog item `done-m1`",
            "would archive backlog item `done-m2`",
            "would rewrite dependent backlog item `next-a` (removing `done-m1` from `depends-on`)",
            "would archive 2 items",
        ] {
            assert!(out.contains(line), "merged dry run prints `{line}`: {out}");
        }
        assert!(
            !out.contains("done-d1") && !out.contains("later-a"),
            "the merged dry run leaves non-matching done items and non-done items out: {out}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "merged dry run changes no item file"
        );
        assert_eq!(
            tracked_backlog(&repo),
            tracked_before,
            "merged dry run changes no index entry"
        );
        assert!(
            git_lines(&repo, &["status", "--porcelain"]).is_empty(),
            "merged dry run leaves the working tree and index untouched"
        );
        assert!(
            !dir.join("archive").exists(),
            "merged dry run creates no archive directory"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert!(
            commits_between(&git, head, base).is_empty(),
            "merged dry run commits nothing"
        );

        let out = backlog_ok(&repo, &["prune", "--reason", "dropped"]);
        for line in [
            "would archive backlog item `done-d1`",
            "would archive 1 items",
        ] {
            assert!(out.contains(line), "dropped dry run prints `{line}`: {out}");
        }
        assert!(
            !out.contains("done-m1") && !out.contains("done-m2") && !out.contains("later-a"),
            "the dropped dry run leaves non-matching done items and non-done items out: {out}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "dropped dry run changes no item file"
        );
        assert!(
            git_lines(&repo, &["status", "--porcelain"]).is_empty(),
            "dropped dry run leaves the working tree and index untouched"
        );
        assert!(
            !dir.join("archive").exists(),
            "dropped dry run creates no archive directory"
        );

        let out = backlog_ok(&repo, &["prune", "--reason", "merged", "--yes"]);
        for line in [
            "Archived backlog item `done-m1` to apg/backlog/archive/done-m1.md",
            "Archived backlog item `done-m2` to apg/backlog/archive/done-m2.md",
            "Rewrote dependent backlog item `next-a` (removing `done-m1` from `depends-on`)",
            "Archived 2 items",
        ] {
            assert!(out.contains(line), "--yes prints `{line}`: {out}");
        }
        assert!(
            !out.contains("done-d1") && !out.contains("later-a"),
            "--yes retires only the matching reason: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("done-d1.md")).unwrap(),
            before["done-d1.md"],
            "the non-matching done item stays byte-identical in the queue"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("later-a.md")).unwrap(),
            before["later-a.md"],
            "the non-done item stays byte-identical in the queue"
        );
        for id in ["done-m1", "done-m2"] {
            assert_eq!(
                std::fs::read_to_string(dir.join("archive").join(format!("{id}.md"))).unwrap(),
                before[&format!("{id}.md")],
                "{id} is archived with its content unchanged"
            );
            assert!(
                !dir.join(format!("{id}.md")).exists(),
                "{id} leaves the queue"
            );
        }
        let next_a = reread_item(&repo, "next-a");
        assert!(
            next_a.depends_on.is_empty(),
            "the dependent's pruned id is stripped"
        );
        let next_a_text = std::fs::read_to_string(dir.join("next-a.md")).unwrap();
        assert!(
            !next_a_text
                .lines()
                .any(|line| line.starts_with("depends-on:")),
            "the dependent loses its depends-on line: {next_a_text}"
        );
        let mut expected = expected_backlog_paths(&["done-d1", "later-a", "next-a"]);
        expected.push("apg/backlog/archive/done-m1.md".to_string());
        expected.push("apg/backlog/archive/done-m2.md".to_string());
        expected.sort();
        assert_eq!(
            tracked_backlog(&repo),
            expected,
            "the index tracks the two archive destinations"
        );
        assert_eq!(
            git_lines(&repo, &["diff", "--cached", "--name-status", "-M"]),
            vec![
                "R100\tapg/backlog/done-m1.md\tapg/backlog/archive/done-m1.md".to_string(),
                "R100\tapg/backlog/done-m2.md\tapg/backlog/archive/done-m2.md".to_string(),
            ],
            "only the two archive renames are staged"
        );
        assert_eq!(
            git_lines(&repo, &["diff", "--name-status"]),
            vec!["M\tapg/backlog/next-a.md".to_string()],
            "the dependent rewrite is an unstaged working-tree edit"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert_eq!(head, base, "--yes commits nothing");
        assert!(
            commits_between(&git, head, base).is_empty(),
            "--yes adds no commit between base and HEAD"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg backlog prune/lint; run via cargo test-e2e"]
    fn prune_yes_strips_satisfied_dependencies_and_leaves_lint_clean() {
        let (repo, dir) = scratch_backlog("durable-prune-dependencies");
        set_durable(&repo, true);
        for (id, content) in [
            (
                "done-m",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-m body\n",
            ),
            (
                "done-d",
                "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndone-d body\n",
            ),
            (
                "keep-next",
                "---\nstate: done\nrank: 30\nkind: feature\nreason: merged\n---\nkeep-next body\n",
            ),
            (
                "next-m",
                "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: done-m\n---\nnext-m body\n",
            ),
            (
                "next-d",
                "---\nstate: next\nrank: 20\nkind: feature\ndepends-on: done-d\n---\nnext-d body\n",
            ),
            (
                "next-both",
                "---\nstate: next\nrank: 30\nkind: feature\ndepends-on: done-m, keep-next\n---\nnext-both body\n",
            ),
        ] {
            write_item(&dir, id, content);
        }
        repo.commit_all("durable prune dependency fixture");
        let clean = backlog_ok(&repo, &["lint"]);
        assert!(
            clean.contains("no inconsistencies"),
            "the fixture lints clean before the prune: {clean}"
        );

        let out = backlog_ok(&repo, &["prune", "done-m", "done-d", "--yes"]);
        for line in [
            "Archived backlog item `done-m` to apg/backlog/archive/done-m.md",
            "Archived backlog item `done-d` to apg/backlog/archive/done-d.md",
            "Rewrote dependent backlog item `next-m` (removing `done-m` from `depends-on`)",
            "Rewrote dependent backlog item `next-d` (removing `done-d` from `depends-on`)",
            "Rewrote dependent backlog item `next-both` (removing `done-m` from `depends-on`)",
            "Archived 2 items",
        ] {
            assert!(out.contains(line), "--yes prints `{line}`: {out}");
        }

        let items = load_dir(&dir).unwrap();
        for (id, expected_deps) in [
            ("next-m", Vec::new()),
            ("next-d", Vec::new()),
            ("next-both", vec!["keep-next".to_string()]),
        ] {
            let item = reread_item(&repo, id);
            assert_eq!(
                item.depends_on, expected_deps,
                "{id} keeps only its unpruned dependencies"
            );
            assert!(
                unfinished_depends_on(&item, &items).is_empty(),
                "{id} is unblocked after the prune"
            );
        }
        let next_m_text = std::fs::read_to_string(backlog_item_path(&repo, "next-m")).unwrap();
        assert!(
            !next_m_text
                .lines()
                .any(|line| line.starts_with("depends-on:")),
            "a dependent with every dependency pruned loses its depends-on line: {next_m_text}"
        );
        assert!(
            dir.join("keep-next.md").is_file() && !dir.join("archive/keep-next.md").exists(),
            "the unpruned done item stays in the queue"
        );
        let clean = backlog_ok(&repo, &["lint"]);
        assert!(
            clean.contains("no inconsistencies"),
            "the queue lints clean after the prune: {clean}"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg backlog archive/prune/rm/complete; run via cargo test-e2e"]
    fn archive_and_prune_refuse_invalid_ids_and_retention_verbs_keep_dependents_and_done_items() {
        let (repo, dir) = scratch_backlog("durable-retention-refusals");
        set_durable(&repo, true);
        for (id, content) in [
            (
                "done-a",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-a body\n",
            ),
            (
                "next-dep",
                "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: done-a\n---\nnext-dep body\n",
            ),
            (
                "next-a",
                "---\nstate: next\nrank: 20\nkind: feature\n---\nnext-a body\n",
            ),
            (
                "now-finish",
                "---\nstate: now\nrank: 10\nkind: feature\n---\nnow-finish body\n",
            ),
        ] {
            write_item(&dir, id, content);
        }
        repo.commit_all("durable retention refusal fixture");
        let before = snapshot(&dir);
        let tracked_before = tracked_backlog(&repo);
        let git = testutil::git2_repo(&repo);
        let base = git.head().unwrap().peel_to_commit().unwrap().id();

        for (args, expected) in [
            (
                vec!["archive", "missing"],
                "backlog item `missing` not found at",
            ),
            (
                vec!["archive", "next-a"],
                "refused: backlog item `next-a` is `next`, not `done` — only a `done` item can be archived",
            ),
            (
                vec!["prune", "missing"],
                "backlog item `missing` not found at",
            ),
            (
                vec!["prune", "missing", "--yes"],
                "backlog item `missing` not found at",
            ),
            (
                vec!["prune", "next-a"],
                "refused: backlog item `next-a` is `next`, not `done` — only a `done` item can be pruned",
            ),
            (
                vec!["prune", "next-a", "--yes"],
                "refused: backlog item `next-a` is `next`, not `done` — only a `done` item can be pruned",
            ),
        ] {
            let out = run_backlog(&repo, &args);
            assert!(
                !out.status.success(),
                "apg backlog {args:?} refuses the invalid id"
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains(expected),
                "the refusal names `{expected}`: {err}"
            );
        }
        assert_eq!(snapshot(&dir), before, "refusals change no item file");
        assert_eq!(
            tracked_backlog(&repo),
            tracked_before,
            "refusals change no index entry"
        );
        assert!(
            git_lines(&repo, &["status", "--porcelain"]).is_empty(),
            "refusals leave the working tree and index untouched"
        );
        assert!(
            !dir.join("archive").exists(),
            "refusals create no archive directory"
        );

        let out = run_backlog(&repo, &["rm", "done-a"]);
        assert!(!out.status.success(), "rm still refuses with dependents");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`next-dep`"),
            "the rm refusal names the dependent: {err}"
        );
        assert!(
            dir.join("done-a.md").is_file(),
            "the refused rm keeps the item file"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "the refused rm changes no item file"
        );

        let out = backlog_ok(&repo, &["complete", "now-finish", "--merged"]);
        assert!(
            out.contains("Completed backlog item `now-finish`"),
            "complete reports the completion: {out}"
        );
        let completed = reread_item(&repo, "now-finish");
        assert_eq!(completed.state, BacklogState::Done);
        assert_eq!(completed.reason, Some(BacklogReason::Merged));
        assert!(
            dir.join("now-finish.md").is_file() && !dir.join("archive/now-finish.md").exists(),
            "complete leaves the item in the queue, not in the archive"
        );
        let board = backlog_ok(&repo, &["board"]);
        assert!(
            board.contains("  now-finish\t[feature]\tmerged\n"),
            "complete leaves the item on the board: {board}"
        );
        assert!(dir.join("done-a.md").is_file(), "complete archives nothing");
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert!(
            commits_between(&git, head, base).is_empty(),
            "complete commits nothing"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + spawned apg backlog prune; run via cargo test-e2e"]
    fn local_prune_yes_deletes_the_done_item_and_leaves_head_unchanged() {
        // `Repo::new` carries no `durable` flag, so the checkout is in local mode.
        let (repo, dir) = scratch_backlog("local-prune-delete");
        for (id, content) in [
            (
                "done-a",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-a body\n",
            ),
            (
                "done-b",
                "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndone-b body\n",
            ),
            (
                "next-a",
                "---\nstate: next\nrank: 10\nkind: feature\ndepends-on: done-a\n---\nnext-a body\n",
            ),
        ] {
            write_item(&dir, id, content);
        }
        let before = snapshot(&dir);
        let git = testutil::git2_repo(&repo);
        let base = git.head().unwrap().peel_to_commit().unwrap().id();

        // Dry run by default: `would delete`, no file or archive touched.
        let out = backlog_ok(&repo, &["prune", "done-a"]);
        for line in [
            "would delete backlog item `done-a`",
            "would rewrite dependent backlog item `next-a` (removing `done-a` from `depends-on`)",
            "would delete 1 items",
        ] {
            assert!(out.contains(line), "local dry run prints `{line}`: {out}");
        }
        assert!(
            !out.contains("would archive"),
            "local mode reports delete, never archive: {out}"
        );
        assert_eq!(snapshot(&dir), before, "local dry run changes no item file");
        assert!(
            !dir.join("archive").exists(),
            "local dry run creates no archive directory"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert!(
            commits_between(&git, head, base).is_empty(),
            "local dry run commits nothing"
        );

        // `--yes` deletes the selected done item's file, strips it from the
        // dependent, creates no archive, and commits nothing.
        let out = backlog_ok(&repo, &["prune", "done-a", "--yes"]);
        for line in [
            "Deleted backlog item `done-a`",
            "Rewrote dependent backlog item `next-a` (removing `done-a` from `depends-on`)",
            "Deleted 1 items",
        ] {
            assert!(out.contains(line), "local --yes prints `{line}`: {out}");
        }
        assert!(
            !out.contains("Archived"),
            "local mode deletes, never archives: {out}"
        );
        assert!(
            !dir.join("done-a.md").exists(),
            "the pruned done item's file is deleted"
        );
        assert!(
            dir.join("done-b.md").is_file(),
            "the unpruned done item stays in the queue"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("done-b.md")).unwrap(),
            before["done-b.md"],
            "the unpruned done item stays byte-identical"
        );
        assert!(
            !dir.join("archive").exists(),
            "local prune creates no archive file or directory"
        );
        assert!(
            reread_item(&repo, "next-a").depends_on.is_empty(),
            "the dependent's pruned id is stripped"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert_eq!(head, base, "local prune commits nothing");
        assert!(
            commits_between(&git, head, base).is_empty(),
            "local prune adds no commit between base and HEAD"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + spawned apg backlog archive; run via cargo test-e2e"]
    fn local_archive_refuses_naming_the_local_mode_without_an_archive_file() {
        // No `durable` flag in the fixture config means local mode.
        let (repo, dir) = scratch_backlog("local-archive-refusal");
        write_item(
            &dir,
            "done-a",
            "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-a body\n",
        );
        let item_before = std::fs::read(dir.join("done-a.md")).unwrap();
        let git = testutil::git2_repo(&repo);
        let base = git.head().unwrap().peel_to_commit().unwrap().id();

        let out = run_backlog(&repo, &["archive", "done-a"]);
        assert!(
            !out.status.success(),
            "local archive refuses instead of archiving"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("`apg backlog archive` is durable-mode only"),
            "the refusal names archive as durable-mode only: {err}"
        );
        assert!(
            err.contains("local backlog mode"),
            "the refusal names the local mode: {err}"
        );
        assert!(
            !dir.join("archive").exists(),
            "local archive creates no archive directory"
        );
        assert!(
            !dir.join("archive/done-a.md").exists(),
            "local archive creates no archive file"
        );
        assert_eq!(
            std::fs::read(dir.join("done-a.md")).unwrap(),
            item_before,
            "the refused archive leaves the item file unchanged in the queue"
        );
        let head = git.head().unwrap().peel_to_commit().unwrap().id();
        assert!(
            commits_between(&git, head, base).is_empty(),
            "the refused archive commits nothing"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real FS + git + spawned apg init/scan/project start/backlog archive; run via cargo test-e2e"]
    fn durable_to_local_mode_switch_prints_each_stranded_archive_once_and_archived_items_stay_out_of_the_queue()
     {
        let repo = Repo::new("phase02-mode-switch-archives");
        repo.write("docs/a.md", "# a\n");
        repo.commit_all("docs");
        let home = init_home("phase02-mode-switch-archives");
        strip_fixture_config(&repo);
        run_init(&repo, &home); // the local-mode scaffold

        let dir = repo.apg_root().join("backlog");
        std::fs::create_dir_all(&dir).unwrap();
        for (id, content) in [
            (
                "done-a",
                "---\nstate: done\nrank: 10\nkind: feature\nreason: merged\n---\ndone-a body\n",
            ),
            (
                "done-b",
                "---\nstate: done\nrank: 20\nkind: feature\nreason: dropped\n---\ndone-b body\n",
            ),
            (
                "to-durable",
                "---\nstate: next\nrank: 10\nkind: feature\n---\nto-durable body\n",
            ),
            (
                "switch",
                "---\nstate: next\nrank: 20\nkind: feature\n---\nswitch body\n",
            ),
        ] {
            write_item(&dir, id, content);
        }
        repo.commit_all("local-mode items on disk");
        assert!(gitignore_ignores_backlog(&repo));
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode tracks no backlog item"
        );

        // local -> durable through `apg project start`'s self-heal.
        set_durable(&repo, true);
        repo.commit_all("request durable backlog mode");
        apg_ok(&repo, &["scan", "."]);
        apg_ok(&repo, &["project", "start", "to-durable"]);
        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(true));
        assert!(
            !gitignore_ignores_backlog(&repo),
            "durable mode drops the apg/backlog/ .gitignore entry"
        );
        let ids = ["done-a", "done-b", "to-durable", "switch"];
        assert_eq!(
            tracked_backlog(&repo),
            expected_backlog_paths(&ids),
            "durable mode tracks every item, none half-tracked"
        );

        // Release the claimed project so the next start's slot is free.
        apg_ok(&repo, &["project", "delete", "to-durable"]);

        // Archive both done items in durable mode and commit the renames so
        // main is clean for the switch.
        let out = backlog_ok(&repo, &["archive", "done-a"]);
        assert!(
            out.contains("Archived backlog item `done-a` to apg/backlog/archive/done-a.md"),
            "archive names the moved item and destination: {out}"
        );
        let out = backlog_ok(&repo, &["archive", "done-b"]);
        assert!(
            out.contains("Archived backlog item `done-b` to apg/backlog/archive/done-b.md"),
            "archive names the moved item and destination: {out}"
        );
        repo.commit_all("archive the done items");
        let mut expected_durable = expected_backlog_paths(&["to-durable", "switch"]);
        expected_durable.push("apg/backlog/archive/done-a.md".to_string());
        expected_durable.push("apg/backlog/archive/done-b.md".to_string());
        expected_durable.sort();
        assert_eq!(
            tracked_backlog(&repo),
            expected_durable,
            "durable mode tracks the queue items and archive files, none half-tracked"
        );

        // Archived files sit outside the queue and stay out of its reads.
        let queue_ids: Vec<String> = load_dir(&dir)
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert!(
            !queue_ids.iter().any(|id| id == "done-a" || id == "done-b"),
            "archived items are not loaded from the queue: {queue_ids:?}"
        );
        for read in ["list", "board"] {
            let rendered = backlog_ok(&repo, &[read]);
            assert!(
                !rendered.contains("done-a") && !rendered.contains("done-b"),
                "{read} omits the archived items: {rendered}"
            );
        }

        // durable -> local through `apg project start`'s self-heal: every
        // backlog path (archived files included) drops out of the index
        // together, stays on disk, and each stranded archive path is printed
        // once on stderr.
        set_durable(&repo, false);
        repo.commit_all("request local backlog mode");
        assert!(
            !gitignore_ignores_backlog(&repo),
            "the switch is not applied until start heals the layout"
        );
        apg_ok(&repo, &["scan", "."]);
        let out = apg_ok(&repo, &["project", "start", "switch"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("warning: local backlog mode leaves archive path"))
            .collect();
        assert_eq!(
            warnings.len(),
            2,
            "one stranded-archive warning per archive path: {stderr}"
        );
        for id in ["done-a", "done-b"] {
            let path = format!("apg/backlog/archive/{id}.md");
            let warning = format!(
                "warning: local backlog mode leaves archive path {path} untracked on disk (dropped from the index; the file is kept)"
            );
            assert!(
                warnings.iter().any(|line| *line == warning),
                "the stranded archive path {path} is printed: {stderr}"
            );
            assert_eq!(
                stderr.matches(&path).count(),
                1,
                "the stranded archive path {path} is printed once: {stderr}"
            );
            assert!(
                dir.join("archive").join(format!("{id}.md")).is_file(),
                "the stranded archive file {id} stays on disk"
            );
            assert!(
                !dir.join(format!("{id}.md")).exists(),
                "{id} stays out of the queue"
            );
        }
        assert_eq!(config_json(&repo)["durable"].as_bool(), Some(false));
        assert!(
            gitignore_ignores_backlog(&repo),
            "local mode re-adds the apg/backlog/ .gitignore entry"
        );
        assert_eq!(
            tracked_backlog(&repo),
            Vec::<String>::new(),
            "local mode drops every backlog path, archived files included, none half-tracked"
        );
        for id in ["to-durable", "switch"] {
            assert!(
                dir.join(format!("{id}.md")).is_file(),
                "{id} stays on disk in local mode (untracking never deletes)"
            );
        }
        assert!(
            repo.is_clean(),
            "start commits the healed local layout, leaving the main checkout clean"
        );

        // The archived files never re-enter the queue: not through a fresh
        // sync, a forced rebuild, or the reads after either.
        let synced = backlog_ok(&repo, &["sync"]);
        assert!(
            synced.contains("(2 item(s))"),
            "sync counts only the two queue items: {synced}"
        );
        let rebuilt = backlog_ok(&repo, &["rebuild"]);
        assert!(
            rebuilt.contains("(2 item(s))"),
            "rebuild derives only the two queue items: {rebuilt}"
        );
        let queue_ids: Vec<String> = load_dir(&dir)
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(
            queue_ids,
            vec!["switch".to_string(), "to-durable".to_string()],
            "the queue holds only the unarchived items"
        );
        for read in ["list", "board"] {
            let rendered = backlog_ok(&repo, &[read]);
            assert!(
                !rendered.contains("done-a") && !rendered.contains("done-b"),
                "{read} never re-admits archived items: {rendered}"
            );
        }

        testutil::remove(&repo);
        let _ = std::fs::remove_dir_all(&home);
    }
}
