mod common;

use apg::backlog::{
    self, BacklogItem, BacklogLock, BacklogState, DoingStatus, index_path, load_dir, open_fresh,
    ordered,
};
use apg::project_cmd::project_start_at;
use apg::registry;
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
// candidate-binary fixtures: the lifecycle/read helpers that run the built
// `apg` binary, and the real-git merge fixture that drives `git merge`
// through the shipped `apg spec merge-driver`. File scope, outside the tier.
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

/// Every commit reachable from `tip` but not from `base` — the delta one
/// operation added to the default branch.
fn commits_between(git: &git2::Repository, tip: git2::Oid, base: git2::Oid) -> Vec<git2::Oid> {
    let mut walk = git.revwalk().unwrap();
    walk.push(tip).unwrap();
    walk.hide(base).unwrap();
    walk.map(|id| id.unwrap()).collect()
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
    #[ignore = "e2e tier: real FS + real redb + spawned apg backlog; run via cargo test-e2e"]
    fn a_cli_mutation_and_sync_heal_a_corrupted_index() {
        let (repo, _dir) = scratch_backlog("cli-index-corrupt");
        let path = index_path(&repo.root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not a backlog index").unwrap();

        // A queue edit writes the item file first and then re-derives the
        // disposable index: a corrupted index is discarded and rebuilt rather
        // than refusing the edit.
        backlog_ok(&repo, &["add", "new", "--kind", "feature", "--body", "x"]);
        assert!(
            backlog_item_path(&repo, "new").is_file(),
            "the item file is the source of truth and survives the index heal"
        );
        assert_eq!(reread_item(&repo, "new").body, "x");
        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("new\tfeature\tlater"),
            "the new item is served after the mutation: {list}"
        );

        // `apg backlog sync` heals a corrupted index too, instead of refusing.
        std::fs::write(&path, b"not a backlog index").unwrap();
        let synced = backlog_ok(&repo, &["sync"]);
        assert!(
            synced.contains("1 item(s)"),
            "sync reports the healed count: {synced}"
        );
        let list = backlog_ok(&repo, &["list"]);
        assert!(
            list.contains("new\tfeature\tlater"),
            "the item is still served after sync: {list}"
        );

        testutil::remove(&repo);
    }

    /// `apg init` and `apg upgrade` seed the five default `apg/types/`
    /// definitions — `feature`/`defect`/`chore`/`theme` with `merge: true`
    /// (`theme` carrying `emoji: 📁`) and `spike` with `merge: false` — and
    /// never rewrite a definition that already exists: a fresh init preserves
    /// a definition committed before it byte-for-byte, and an upgrade on an
    /// older layout re-seeds a removed definition into its single healed
    /// commit while an edited one survives byte-for-byte.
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

        for stem in ["feature", "defect", "chore", "theme"] {
            let ty = backlog::types::load_type(&repo.root, stem).unwrap();
            assert!(ty.merge, "a fresh init seeds `{stem}` with merge: true");
            let emoji = if stem == "theme" {
                Some("📁".to_string())
            } else {
                None
            };
            assert_eq!(
                ty.emoji, emoji,
                "a fresh init seeds `{stem}` with emoji: {emoji:?}"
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
        // A fresh init writes all five defaults, `spike` alone not merging and
        // `theme` alone carrying an emoji glyph.
        for (stem, merge, emoji) in [
            ("feature", true, None),
            ("defect", true, None),
            ("chore", true, None),
            ("theme", true, Some("📁")),
            ("spike", false, None),
        ] {
            let ty = backlog::types::load_type(&repo.root, stem).unwrap();
            assert_eq!(
                ty.merge, merge,
                "a fresh init seeds `{stem}` with merge: {merge}"
            );
            assert_eq!(
                ty.emoji.as_deref(),
                emoji,
                "a fresh init seeds `{stem}` with emoji: {emoji:?}"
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

    // ---- `apg backlog` CLI verbs -------------------------------------------

    #[test]
    #[ignore = "e2e tier: real filesystem + spawned apg; run via cargo test-e2e"]
    fn add_and_update_refuse_a_malformed_kind_definition() {
        let repo = cli_repo("cli-malformed-kind");
        repo.write("apg/types/feature.md", "---\nmerge: maybe\n---\n");
        let index = index_path(&repo.root);

        // A malformed definition refuses `add` before anything is written.
        let out = run_backlog(
            &repo,
            &["add", "bad-kind", "--kind", "feature", "--body", "x"],
        );
        assert!(
            !out.status.success(),
            "a malformed kind definition is refused on add"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("reading the backlog type definition")
                && err.contains("apg/types/feature.md"),
            "the refusal names the type-definition parse: {err}"
        );
        assert!(
            !backlog_item_path(&repo, "bad-kind").exists(),
            "a refused add writes no item file"
        );
        assert!(
            !index.exists(),
            "a refused add refreshes no index: {}",
            index.display()
        );

        // The same malformed definition refuses `update --kind`, leaving the
        // item file and the index byte-identical.
        repo.write("apg/types/feature.md", "---\nmerge: true\n---\n");
        backlog_ok(
            &repo,
            &["add", "item", "--kind", "feature", "--body", "original"],
        );
        let _ = backlog_ok(&repo, &["list"]);
        repo.write("apg/types/feature.md", "---\nmerge: maybe\n---\n");
        let item_before = std::fs::read(backlog_item_path(&repo, "item")).unwrap();
        let index_before = std::fs::read(index_path(&repo.root)).unwrap();

        let out = run_backlog(
            &repo,
            &["update", "item", "--kind", "feature", "--body", "revised"],
        );
        assert!(
            !out.status.success(),
            "a malformed kind definition is refused on update"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("reading the backlog type definition")
                && err.contains("apg/types/feature.md"),
            "the refusal names the type-definition parse: {err}"
        );
        assert_eq!(
            std::fs::read(backlog_item_path(&repo, "item")).unwrap(),
            item_before,
            "a refused update leaves the item file byte-identical"
        );
        assert_eq!(
            std::fs::read(index_path(&repo.root)).unwrap(),
            index_before,
            "a refused update leaves the index byte-identical"
        );

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real project-start claim + next-read list/board visibility; run via cargo test-e2e"]
    fn project_claim_is_visible_on_the_next_list_and_board_read() {
        let repo = durable_scanned_repo("phase11-life-merge", "life", "next");

        // Materialise the derived index at the pre-claim state: every read
        // after a lifecycle write must re-derive it, never serve this row.
        let pre_claim = backlog_ok(&repo, &["list"]);
        assert!(
            pre_claim.contains("life\tfeature\tnext\t"),
            "the fixture item seeds as `next`: {pre_claim}"
        );

        apg_ok(&repo, &["project", "start", "life"]);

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
