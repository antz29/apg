mod common;

use apg::git::*;
use apg::specs;
use apg::testutil::{self, Repo, git2_repo};
use common::wt_commit;
use std::path::Path;

fn fixture_repo(tag: &str) -> Repo {
    Repo::new(tag)
}

/// Registers `project`'s row in the main checkout's registry — the
/// `RegistryEntry` `apg project start` writes, which a raw git2
/// [`Repo::start_project`] fixture never writes and
/// [`testutil::issue_plan_stamps`]'s `load_store` → `project_apg_root`
/// resolution reads.
fn register_fixture_project(repo: &Repo, project: &str) {
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).unwrap();
}

/// Whether the worktree's live session is discoverable (its `/tmp` socket
/// exists and accepts a connection). A connection is opened and dropped
/// immediately; the server ends that empty stream at EOF.
fn live_session_attached(apg_root: &Path) -> bool {
    let identity = apg::git::repo_identity(apg_root).unwrap();
    let project_id = apg::session::project_id(&identity).unwrap();
    apg::session::socket::discover(&identity.main_root, &project_id).is_some()
}

fn open_worktree_sha(wt: &Path) -> String {
    git2::Repository::open(wt)
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id()
        .to_string()
}

/// The live database's own single `Scan` row, as
/// `(git_sha, git_clean, content_key, scanned_at)` — the recorded state the DB
/// accounts for itself. `apg::git::db_recorded_scan` reads the same row; this
/// also exposes the scan's `scanned_at` (a re-anchor must preserve it).
fn db_scan_row(apg: &Path) -> (String, String, String, String) {
    let db = apg::artifacts::ArtifactDb::open(apg).unwrap();
    let conn = db.conn().unwrap();
    let (_, rows) = apg::artifacts::probe::query_rows(
        &conn,
        "MATCH (s:Scan) RETURN s.git_sha, s.git_clean, s.content_key, s.scanned_at",
    )
    .unwrap();
    assert_eq!(rows.len(), 1, "the database carries exactly one Scan row");
    let row = &rows[0];
    (
        apg::artifacts::probe::cell(row, 0),
        apg::artifacts::probe::cell(row, 1),
        apg::artifacts::probe::cell(row, 2),
        apg::artifacts::probe::cell(row, 3),
    )
}

/// Runs a direct `db.lbug` fixture open/write with the worktree's live session
/// drained and closed (the rebuild guard takes `session.lock`), so the direct
/// exclusive handle does not collide with the session's held handle. The guard
/// drops on return, and the next session-routed read lazily starts a fresh
/// session over the updated database.
fn with_session_closed<T>(apg_root: &Path, f: impl FnOnce() -> T) -> T {
    let _guard = apg::session::RebuildGuard::acquire(apg_root).unwrap();
    f()
}

/// e2e tier -- real I/O: every test here creates scratch git repos/DBs
/// under the temp dir, writes files, runs git2/libgit2 operations or spawns
/// the `apg` binary. Each is `#[ignore]`d, so a plain `cargo test` never
/// runs one; the only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    // ------------------------------------------------------------------
    // Lifecycle cleanup helpers (merge self-cleanup / delete): the shared
    // git2 worktree-removal + branch-deletion primitives.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn remove_worktree_unregisters_and_removes_working_dir() {
        let repo = fixture_repo("rm-wt");
        let wt = repo.start_project("foo");
        assert!(wt.is_dir());
        let main_repo = git2_repo(&repo);
        assert!(main_repo.find_worktree("foo").is_ok());

        remove_worktree(&repo.root, "foo").unwrap();

        assert!(!wt.exists(), "the worktree working dir must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the worktree registration must be pruned"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "remove_worktree must leave the branch alone"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn remove_worktree_tolerates_missing_or_unregistered_worktrees() {
        let repo = fixture_repo("rm-wt-gone");
        repo.start_project("foo");
        let main_repo = git2_repo(&repo);
        // Simulate an already-pruned worktree: registration gone, leftover dir
        // (or no dir at all) — both must be safe no-ops. (`valid` is required
        // to prune a still-valid worktree; `working_tree` off keeps the dir.)
        let mut opts = git2::WorktreePruneOptions::new();
        opts.valid(true).working_tree(false);
        main_repo
            .find_worktree("foo")
            .unwrap()
            .prune(Some(&mut opts))
            .unwrap();
        assert!(main_repo.find_worktree("foo").is_err());
        remove_worktree(&repo.root, "foo").unwrap();

        // A name that never existed is also a no-op.
        remove_worktree(&repo.root, "never-existed").unwrap();
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn delete_branch_removes_local_project_branch() {
        let repo = fixture_repo("del-br");
        repo.start_project("foo");
        let main_repo = git2_repo(&repo);
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok()
        );

        // The lifecycle ordering: the worktree is removed FIRST — a branch
        // that is still a linked worktree's HEAD cannot be deleted (libgit2
        // mirrors `git branch -d`) — then the branch.
        remove_worktree(&repo.root, "foo").unwrap();
        delete_branch(&repo.root, "foo").unwrap();

        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the local project branch must be deleted"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn delete_branch_never_touches_the_default_branch() {
        // The never-touch-default-branch law: deleting <default> is a hard
        // refusal, and the main checkout (default branch checked out) must
        // survive untouched.
        let repo = fixture_repo("del-default");
        let err = delete_branch(&repo.root, "main").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("refused"), "{msg}");
        assert!(msg.contains("default branch"), "{msg}");
        assert!(
            git2_repo(&repo)
                .find_branch("main", git2::BranchType::Local)
                .is_ok(),
            "the default branch must survive"
        );
        assert!(repo.root.is_dir(), "the main checkout must survive");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn delete_branch_tolerates_an_already_deleted_branch() {
        let repo = fixture_repo("del-br-gone");
        repo.start_project("foo");
        let main_repo = git2_repo(&repo);
        // Lifecycle ordering again: remove the worktree first so the branch is
        // deletable, then delete it out from under the helper.
        remove_worktree(&repo.root, "foo").unwrap();
        let mut branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        branch.delete().unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err()
        );
        delete_branch(&repo.root, "foo").unwrap();
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Auto-commit (R8)
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn auto_commit_makes_one_commit_with_single_file_diff() {
        let repo = fixture_repo("autocommit");
        repo.start_project("foo");
        let wt = repo.project_worktree_dir("foo");
        // A mutation-style file change inside the worktree (spec JSONL).
        let rel = "apg/specs/foo.jsonl";
        let path = wt.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"type\":\"spec\"}\n").unwrap();
        let sha0 = open_worktree_sha(&wt);
        let Some(new_sha) = auto_commit(&wt.join("apg"), &path).unwrap() else {
            panic!("expected a commit");
        };
        assert_ne!(sha0, new_sha);
        // Exactly one commit ahead of the main checkout's branch tip...
        let main_repo = git2_repo(&repo);
        let branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        let branch_commit = branch.get().peel_to_commit().unwrap();
        assert_eq!(branch_commit.id().to_string(), new_sha);
        // ...whose tree diff is exactly the one file (single-file diff).
        let parent = branch_commit.parent(0).unwrap();
        let diff = main_repo
            .diff_tree_to_tree(
                Some(&parent.tree().unwrap()),
                Some(&branch_commit.tree().unwrap()),
                None,
            )
            .unwrap();
        assert_eq!(
            diff.deltas().len(),
            1,
            "auto-commit must be a single-file diff"
        );
        let delta = diff.deltas().next().unwrap();
        assert_eq!(delta.new_file().path().unwrap(), Path::new(rel));
        // A second auto_commit over content that already matches HEAD is a
        // no-op: no new commit is created.
        assert_eq!(
            auto_commit(&wt.join("apg"), &path).unwrap(),
            None,
            "content matching HEAD must not create another commit"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn commit_file_commits_with_custom_message() {
        let repo = fixture_repo("commitfile");
        repo.start_project("foo");
        let wt = repo.project_worktree_dir("foo");
        // The start-flow self-heal uses commit_file for its .gitignore
        // scaffold commit — same mechanics, caller-supplied message.
        let path = wt.join(".gitignore");
        std::fs::write(&path, "apg/.trans/\napg/.worktrees/\n# extra\n").unwrap();
        let sha0 = open_worktree_sha(&wt);
        let Some(new_sha) =
            commit_file(&wt.join("apg"), &path, "apg: scaffold .gitignore entries").unwrap()
        else {
            panic!("expected a commit");
        };
        assert_ne!(sha0, new_sha);
        let wt_repo = git2::Repository::open(&wt).unwrap();
        let head = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            head.message().unwrap(),
            "apg: scaffold .gitignore entries",
            "commit_file must use the caller's message"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn commit_files_commits_all_paths_in_one_commit() {
        let repo = fixture_repo("commitfiles");
        repo.start_project("foo");
        let wt = repo.project_worktree_dir("foo");
        let a = wt.join("apg/layers/requirements/requirement/a.json");
        let b = wt.join("apg/layers/domain/entity/b.json");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        let sha0 = open_worktree_sha(&wt);
        let Some(new_sha) = commit_files(
            &wt.join("apg"),
            &[a.as_path(), b.as_path()],
            &[],
            "apg: graph mutation (apg/layers/...)",
        )
        .unwrap() else {
            panic!("expected a commit");
        };
        assert_ne!(sha0, new_sha);
        // Exactly one commit ahead of the branch tip, whose tree diff is
        // exactly the two files — one commit carrying all affected paths.
        let main_repo = git2_repo(&repo);
        let branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        let branch_commit = branch.get().peel_to_commit().unwrap();
        assert_eq!(branch_commit.id().to_string(), new_sha);
        let parent = branch_commit.parent(0).unwrap();
        let diff = main_repo
            .diff_tree_to_tree(
                Some(&parent.tree().unwrap()),
                Some(&branch_commit.tree().unwrap()),
                None,
            )
            .unwrap();
        assert_eq!(
            diff.deltas().len(),
            2,
            "commit_files must commit all paths in one commit"
        );
        testutil::remove(&repo);
    }

    /// `commit_files` stages a removed path as a deletion (`remove_path`), not
    /// an `add_path` — the latter stats the gone file and fails with a libgit2
    /// NotFound, which is why a `node rm` used to roll back inside a real repo.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn commit_files_stages_a_deletion() {
        let repo = fixture_repo("commitfiles-delete");
        repo.start_project("foo");
        let wt = repo.project_worktree_dir("foo");
        let rel = "apg/layers/requirements/requirement/gone.json";
        let path = wt.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "gone\n").unwrap();
        let sha0 = wt_commit(&wt, &[rel], "seed");
        // Remove it from disk and commit the deletion.
        std::fs::remove_file(&path).unwrap();
        let Some(new_sha) =
            commit_files(&wt.join("apg"), &[], &[path.as_path()], "apg: rm").unwrap()
        else {
            panic!("expected a deletion commit");
        };
        assert_ne!(sha0, new_sha);
        let wt_repo = git2::Repository::open(&wt).unwrap();
        let head = wt_repo.head().unwrap().peel_to_commit().unwrap();
        let parent = head.parent(0).unwrap();
        let diff = wt_repo
            .diff_tree_to_tree(
                Some(&parent.tree().unwrap()),
                Some(&head.tree().unwrap()),
                None,
            )
            .unwrap();
        let deleted: Vec<&str> = diff
            .deltas()
            .filter(|d| d.status() == git2::Delta::Deleted)
            .map(|d| d.old_file().path().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            deleted,
            vec![rel],
            "the removed path must be staged as a deletion"
        );
        testutil::remove(&repo);
    }

    /// A durable commit re-anchors the staleness gate's recorded state: the
    /// database's own `Scan` row is rewritten to the post-commit git state
    /// (sha, clean, content-identity key), while the scan's `scanned_at` is
    /// preserved — a re-anchor never re-scans.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn reanchor_rewrites_the_database_scan_row() {
        let repo = fixture_repo("reanchor");
        repo.start_project("foo");
        let apg = repo.project_apg_root("foo");
        let sha0 = repo.head_sha();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha0), true, "2026-09-07T00:00:00Z");
        let (_, _, _, scanned_at) = db_scan_row(&apg);
        let new_sha = "abcd1234";
        reanchor_scan_meta(
            &apg,
            &GitState {
                sha: Some(new_sha.to_string()),
                clean: false,
                content_key: Some("reanchored-key".to_string()),
            },
        )
        .unwrap();
        let (sha, clean, key, at) = db_scan_row(&apg);
        assert_eq!(sha, new_sha, "the row records the re-anchored sha");
        assert_eq!(
            clean, "false",
            "the row records the re-anchored clean state"
        );
        assert_eq!(
            key, "reanchored-key",
            "the content-identity key is rewritten across the re-anchor"
        );
        assert_eq!(at, scanned_at, "a re-anchor preserves the scan's timestamp");
        // The recorded state now matches the new state → fresh.
        assert_eq!(
            db_recorded_scan(&apg),
            Some(RecordedScan {
                sha: new_sha.to_string(),
                clean: false,
                content_key: Some("reanchored-key".to_string()),
            })
        );
        testutil::remove(&repo);
    }

    /// Under the live-session contract a run of durable node/edge mutations is
    /// a run of `--durable` write requests to the worktree's one lazily-started
    /// live session: the session applies each change to its held database and
    /// returns only after its durable step writes the node files, makes exactly
    /// ONE durable commit and refreshes the Scan row. Every commit stages
    /// durable files only, never `apg/.trans` (the gitignored transient store).
    /// A fresh query invocation attaches to the same live session and observes
    /// each committed write.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn acceptance_one_logical_mutation_is_exactly_one_durable_commit() {
        use apg::layers::{self, Layer};

        let (repo, wt, wt_apg) = testutil::project_with_db("accept-one-commit");
        // The phase-2 write gate's predecessor issuance resolves the project
        // through the main checkout's registry — the `foo` row `apg project
        // start` writes, which the raw git2 fixture never does.
        register_fixture_project(&repo, "foo");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let run = |args: &[&str]| {
            let out = testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        // The paths the HEAD commit's tree diff touched.
        let head_diff_paths = || -> Vec<String> {
            let r = git2::Repository::open(&wt).unwrap();
            let head = r.head().unwrap().peel_to_commit().unwrap();
            let parent = head.parent(0).unwrap();
            let diff = r
                .diff_tree_to_tree(
                    Some(&parent.tree().unwrap()),
                    Some(&head.tree().unwrap()),
                    None,
                )
                .unwrap();
            diff.deltas()
                .map(|d| d.new_file().path().unwrap().to_string_lossy().into_owned())
                .collect()
        };

        // One logical mutation = one `--durable` session write = exactly ONE
        // durable commit, staging durable files only. The durable step lands
        // before the next request is sent, so a later failure can never be
        // masked by a buffered set.
        let mut expected = testutil::commit_count(&wt);
        let mut mutate = |args: &[&str]| -> Vec<String> {
            // Each earlier write stales the tier name the next gated write
            // needs, so the predecessor issuance runs immediately ahead of every
            // mutating invocation. It appends to the transient
            // `apg/.trans/stamp.redb` alone, never to the durable commit.
            testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
            let mut durable: Vec<&str> = args.to_vec();
            durable.push("--durable");
            run(&durable);
            expected += 1;
            assert_eq!(
                testutil::commit_count(&wt),
                expected,
                "{durable:?} must make exactly one durable commit"
            );
            let paths = head_diff_paths();
            assert!(
                !paths.is_empty(),
                "the commit must stage the durable files: {durable:?}"
            );
            for p in &paths {
                assert!(p.starts_with("apg/layers/"), "durable only: {p}");
                assert!(!p.starts_with("apg/.trans/"), "never .trans: {p}");
            }
            paths
        };

        // Logical mutations 1 + 2: each is its own durable session write. A
        // Stakeholder `requires` a Requirement is the minimal whole-model-valid
        // pair/edge (SPEC §8.1).
        let paths = mutate(&["node", "add", "requirements", "stakeholder", "one-a"]);
        assert!(
            paths
                .iter()
                .any(|p| p == "apg/layers/requirements/stakeholder/one-a.json"),
            "the first write's commit must stage one-a: {paths:?}"
        );
        let paths = mutate(&["node", "add", "requirements", "requirement", "one-b"]);
        assert!(
            paths
                .iter()
                .any(|p| p == "apg/layers/requirements/requirement/one-b.json"),
            "the second write's commit must stage one-b: {paths:?}"
        );
        // Logical mutation 3: the edge add rewrites BOTH endpoint files in its
        // one commit.
        let paths = mutate(&[
            "edge",
            "add",
            "requires",
            "requirements.stakeholder.one-a",
            "requirements.requirement.one-b",
        ]);
        for needle in [
            "apg/layers/requirements/stakeholder/one-a.json",
            "apg/layers/requirements/requirement/one-b.json",
        ] {
            assert!(
                paths.iter().any(|p| p == needle),
                "the edge write's commit must stage {needle}: {paths:?}"
            );
        }
        // Complete the whole-model minimums the new §3.4/§6 coverage rules
        // require (SPEC §8.1): the Requirement needs a driving Service, the
        // Service a leaf Group + realising Component, the Component a Role.
        mutate(&["node", "add", "domain", "service", "one-c"]);
        mutate(&["node", "add", "domain", "group", "one-d"]);
        mutate(&["node", "add", "solution", "component", "one-e"]);
        mutate(&[
            "node",
            "add",
            "solution",
            "role",
            "one-f",
            "--property",
            "applies-to=component",
        ]);
        mutate(&[
            "edge",
            "add",
            "driven-by",
            "domain.service.one-c",
            "requirements.requirement.one-b",
        ]);
        mutate(&[
            "edge",
            "add",
            "contains",
            "domain.group.one-d",
            "domain.service.one-c",
        ]);
        mutate(&[
            "edge",
            "add",
            "realises",
            "solution.component.one-e",
            "domain.service.one-c",
        ]);
        mutate(&[
            "edge",
            "add",
            "is-role",
            "solution.component.one-e",
            "solution.role.one-f",
        ]);

        // Each durable write completed its node file before returning; no
        // pending set survives that a later save would have to flush.
        for (layer, node_type, name) in [
            (Layer::Requirements, "stakeholder", "one-a"),
            (Layer::Requirements, "requirement", "one-b"),
        ] {
            assert!(
                layers::node_file_path(&wt_apg, layer, node_type, name).exists(),
                "each durable session write lands the `{name}` node file"
            );
        }

        // A fresh query invocation attaches to the live session and observes
        // the committed state (read-your-writes) with no save and no scan.
        let read = run(&[
            "query",
            "MATCH (n:Stakeholder {fqn: 'requirements.stakeholder.one-a'}) RETURN count(n)",
        ]);
        assert_eq!(
            String::from_utf8_lossy(&read.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "a query invocation must see the committed write through the live session"
        );
        // The worktree's live session stays live and discoverable after the
        // writes; there is no session to end.
        assert!(
            live_session_attached(&wt_apg),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // R6 VI: the git CLI is never shelled out to anywhere in the apg binary
    // (git2, default-features = false; push/tag remain human-approved acts).
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn no_git_cli_shellouts_remain_in_src() {
        let root = testutil::invoking_checkout_root();
        let src = root.join("src");
        let mut checked = 0usize;
        for entry in std::fs::read_dir(&src).unwrap().flatten() {
            let path = entry.path();
            // Only the apg binary's own flat top-level src/*.rs files
            // (read_dir yields direct children, so the vendored frontend
            // projects under src/*lib/ are never included).
            if !path.is_file() || path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path).unwrap();
            assert!(
                !content.contains("Command::new(\"git\")"),
                "{} shells out to the git CLI (R6: git2 only; push/tag remain human-approved acts)",
                path.display()
            );
            checked += 1;
        }
        assert!(
            checked >= 10,
            "expected the flat src/*.rs set, checked {checked}"
        );
    }

    // ------------------------------------------------------------------
    // Structural claim boundary: the gitignore predicate is the ingestor's
    // share of the walk's claim boundary (apg-0.17.0 phase-01 task-21).
    // ------------------------------------------------------------------

    /// A TRACKED path is never reported ignored (Git's ignore rules apply to
    /// untracked content only; the walk emits every tracked file, so a
    /// tracked file matching an ignore glob must stay in the graph), while
    /// an untracked ignored path still is — in both repo-relative and
    /// absolute spellings. The checkout-identity use (an untracked worktree
    /// probe) is unaffected.
    #[test]
    #[ignore = "e2e tier: real git I/O (scratch repo); run via cargo test-e2e"]
    fn path_is_ignored_declines_tracked_and_reports_untracked() {
        let repo = fixture_repo("gitignore-boundary");
        // Commit the file FIRST, then ignore its name: it is tracked, so
        // the ignore rule never covers it.
        repo.write("secrets.env", "TRACKED=1\n");
        repo.commit_all("track secrets.env");
        repo.write(
            ".gitignore",
            "apg/.trans/\napg/.worktrees/\nsecrets.env\nbuild-out/\n",
        );
        repo.commit_all("ignore secrets.env and build-out");

        assert!(
            !path_is_ignored(&repo.root, Path::new("secrets.env")),
            "a tracked path must never read as ignored"
        );
        assert!(
            !path_is_ignored(&repo.root, &repo.root.join("secrets.env")),
            "the absolute spelling of a tracked path must never read as ignored"
        );
        assert!(
            !path_is_ignored(&repo.root, Path::new(".gitignore")),
            "an ordinary tracked path must not read as ignored"
        );

        // An untracked path matching an ignore rule is ignored.
        repo.write("build-out/leak.txt", "leak\n");
        assert!(
            path_is_ignored(&repo.root, Path::new("build-out/leak.txt")),
            "an untracked ignored path must read as ignored"
        );

        testutil::remove(&repo);
    }

    /// Scan-level verdicts for the ignore predicate: the real candidate binary
    /// (`init` then `scan` on a scratch `/tmp` repo with an isolated HOME),
    /// asserting on its own `apg/.trans/db.lbug` File rows. A tracked file
    /// matching an ignore glob stays graphed (Git's ignore rules cover untracked
    /// content only); an untracked, unignored file stays graphed; an untracked
    /// ignored file at a non-pruned path is dropped (the verdict-bearing arm —
    /// a bare `ingest` fixture would pass even if the predicate were inverted);
    /// and an ignored `target/` tree is dropped through the structural walk's
    /// own prune (end-to-end composition only).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/isolated HOME/spawned apg/db.lbug); run via cargo test-e2e"]
    fn scan_keeps_tracked_and_unignored_drops_ignored_files() {
        let repo = fixture_repo("scan-ignore-verdict");
        // `Repo::new` seeds a committed `apg/config.json`; the fresh-only
        // `apg init` refuses a config-bearing layout, so strip it first and
        // leave the config-less partial `apg/` the fresh path heals.
        repo.strip_fixture_config();
        // Isolated HOME with the suite dependency dir pre-created so `apg init`
        // never shells out to `bun install` and never touches the developer's
        // real `~/.config/opencode`.
        let home = std::env::temp_dir().join(format!(
            "apg-home-{}-scan-ignore-verdict",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();

        // Commit the file FIRST, then ignore its name: tracked content is
        // outside Git's ignore rules, so the scan must keep it.
        repo.write("tracked.md", "# tracked\n");
        repo.commit_all("track tracked.md");
        repo.write(
            ".gitignore",
            "apg/.trans/\napg/.worktrees/\napg/.scratch/\ntracked.md\nbuild-out/\ntarget/\n",
        );
        repo.commit_all("ignore tracked.md and build trees");

        // Untracked: unignored (kept), ignored at a non-pruned path (dropped by
        // the ignore predicate), ignored `target/` tree (dropped by the
        // structural walk's prune).
        repo.write("kept.md", "# kept\n");
        repo.write("build-out/dropped.md", "# dropped\n");
        repo.write("target/dropped.md", "# dropped\n");

        let home_s = home.to_str().unwrap();
        let run = |args: &[&str]| {
            let out = testutil::ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                repo.root.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "."]);
        run(&["scan", "."]);

        let db = apg::artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
        let conn = db.conn().unwrap();
        let (_, rows) =
            apg::artifacts::probe::query_rows(&conn, "MATCH (f:File) RETURN f.fqn").unwrap();
        let files: Vec<String> = rows
            .iter()
            .map(|r| apg::artifacts::probe::cell(r, 0))
            .collect();
        assert!(
            files.iter().any(|f| f == "tracked.md"),
            "a tracked file matching an ignore glob must stay graphed: {files:?}"
        );
        assert!(
            files.iter().any(|f| f == "kept.md"),
            "an untracked, unignored file must stay graphed: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f == "build-out/dropped.md"),
            "an untracked ignored file at a non-pruned path must be dropped: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f == "target/dropped.md"),
            "an ignored `target/` tree must be dropped: {files:?}"
        );

        let _ = std::fs::remove_dir_all(&home);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Phase-09 task-4, converted to the per-invocation session contract: the
    // two fail-closed freshness arms cited here are
    // `retired_session_socket_artifact_is_not_a_freshness_input` (the
    // replacement for the retired dead-socket arm: the read-only session's
    // committed database facts decide, never a socket) and
    // `db_scan_row_diverging_from_the_worktree_git_state_is_unfresh` (the DB
    // `Scan` row against the worktree git state).
    // Retained coverage (NOT duplicated here):
    //   * `dirty_tree_at_same_sha_is_stale` — the dirty-tree arm;
    //   * `content_identity_byte_edit_invalidates` — the changed-bytes arm;
    //   * `is_fresh_requires_the_live_db` — absent DB / a DB with no `Scan`
    //     row / a blank row.
    // ------------------------------------------------------------------

    /// Freshness is judged from the per-invocation read-only session's
    /// **committed** database facts — its own `Scan` row against the worktree's
    /// git state — and never from a socket: those facts agree throughout, so a
    /// leftover `session.sock` artifact path under `apg/.trans` (the shape the
    /// retired daemon's unclean exit used to leave) is not a freshness input at
    /// all. The graph stays FRESH, and removing the artifact changes nothing.
    /// This is the per-invocation replacement for the retired dead-socket arm,
    /// which has no counterpart now that no socket precondition exists.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/db.lbug); run via cargo test-e2e"]
    #[cfg(unix)]
    fn retired_session_socket_artifact_is_not_a_freshness_input() {
        let repo = fixture_repo("fresh-dead-socket");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the agreeing row starts fresh");

        // A leftover artifact path from the retired daemon — a plain file under
        // `apg/.trans`, with no process behind it — is not a freshness input.
        let socket = apg.join(specs::TRANS).join("session.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, b"retired daemon artifact").unwrap();
        assert!(
            socket.exists(),
            "the stray daemon artifact path must persist"
        );
        assert!(
            is_fresh(&apg),
            "a stray socket artifact is not a freshness input: the committed facts decide"
        );
        assert!(
            !is_stale(&apg),
            "the gate must not refuse on a stray socket path"
        );
        assert!(refusal_message(&apg).is_none());

        std::fs::remove_file(&socket).unwrap();
        assert!(
            is_fresh(&apg),
            "removing the artifact changes nothing (it was never an input)"
        );
        assert!(!is_stale(&apg));
        testutil::remove(&repo);
    }

    /// The recorded-row divergence arm is fail-closed: a DB whose own `Scan`
    /// row carries a content key the worktree does not have makes `is_fresh`
    /// false and `is_stale` true, and re-anchoring the row to the tree restores
    /// freshness. The recorded raw sha is display-only under content identity: a
    /// foreign sha with the worktree's matching key stays fresh. No authored
    /// rows are involved, so the authored-digest arm is covered by the
    /// full-store assembly tests.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/db.lbug); run via cargo test-e2e"]
    fn db_scan_row_diverging_from_the_worktree_git_state_is_unfresh() {
        let repo = fixture_repo("fresh-db-export");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the agreeing row starts fresh");

        // Re-anchor the row to a content key the worktree does not have.
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.refresh_scan_row(Some(&sha), Some(true), Some("diverged-content-key"))
                .unwrap();
        });
        assert!(
            !is_fresh(&apg),
            "a DB content key that disagrees with the worktree git state must not be fresh"
        );
        assert!(is_stale(&apg));

        // Re-anchor the row again: the worktree's key with a foreign sha. The
        // raw sha is not a verdict input, so the content-identical tree stays
        // fresh.
        let key = git_state(&apg).content_key;
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.refresh_scan_row(
                Some("0000000000000000000000000000000000000000"),
                Some(true),
                key.as_deref(),
            )
            .unwrap();
        });
        assert!(
            is_fresh(&apg),
            "a DB sha that disagrees but a content key that agrees is content-identical → fresh"
        );
        assert!(!is_stale(&apg));

        // Re-anchoring the row to the worktree's state restores freshness.
        with_session_closed(&apg, || {
            testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        });
        assert!(is_fresh(&apg), "an agreeing row is fresh again");
        assert!(!is_stale(&apg));
        testutil::remove(&repo);
    }

    /// The presence probe's error arm: a metadata error other than `NotFound`
    /// (here `EACCES`, induced by denying search permission on the parent
    /// `.trans` directory) is a named read failure, not a silent absence. It
    /// reaches `freshness_differences` as `Contended` naming `db.lbug` with a
    /// zero wait/budget (the probe never retries), reaches `staleness_line` as
    /// `CONTENDED` naming the path and never `no scan yet`, and makes
    /// `is_fresh` fail closed — distinct from the absent arm, where `is_stale`
    /// is also false but for the opposite (N/A) reason. `refusal_message`
    /// names the database and the underlying permission cause and makes **no**
    /// contention claim: no waited/budget pair, no "another process", no
    /// retry-the-other-process advice. `is_stale` stays false because
    /// contention is never a stale verdict.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs); run via cargo test-e2e"]
    #[cfg(unix)]
    fn presence_probe_metadata_error_is_named_contention() {
        use std::os::unix::fs::PermissionsExt;

        let repo = fixture_repo("freshness-presence-eacces");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the agreeing scan starts fresh");

        let trans = apg.join(specs::TRANS);
        let db_path = trans.join("db.lbug");
        let state = git_state(&apg);
        let original = std::fs::metadata(&trans).unwrap().permissions();

        // `stat` of `db.lbug` needs search permission on `.trans`, so denying it
        // makes the presence probe fail with `EACCES` — a non-`NotFound`
        // metadata error. (chmod on `db.lbug` itself never affects `stat`.)
        std::fs::set_permissions(&trans, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Permissions are not enforced for root: the probe still succeeds and
        // this arm cannot be exercised, so restore and skip with a reason.
        if db_presence(&apg).is_ok() {
            std::fs::set_permissions(&trans, original).unwrap();
            println!("skipping metadata-error arm: permissions not enforced for this user");
            testutil::remove(&repo);
            return;
        }

        // Capture every projection while `.trans` is unreadable, restoring the
        // directory mode even if a capture panics, so the fixture always
        // cleans up.
        let captured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let snapshot = freshness_differences(&apg, &state);
            let refusal = refusal_message(&apg);
            let line = staleness_line(&apg, &state);
            let fresh = is_fresh(&apg);
            let stale = is_stale(&apg);
            (snapshot, refusal, line, fresh, stale)
        }));
        std::fs::set_permissions(&trans, original).unwrap();
        let (snapshot, refusal, line, fresh, stale) = match captured {
            Ok(captured) => captured,
            Err(payload) => std::panic::resume_unwind(payload),
        };

        match snapshot {
            FreshnessSnapshot::Contended {
                database,
                waited,
                budget,
                cause,
                ..
            } => {
                assert_eq!(
                    database, db_path,
                    "the contention snapshot must name the db.lbug the probe could not stat"
                );
                assert_eq!(
                    waited,
                    std::time::Duration::ZERO,
                    "the presence probe never retries, so the snapshot carries no wait"
                );
                assert_eq!(
                    budget,
                    std::time::Duration::ZERO,
                    "the presence probe spends no retry budget, so the snapshot carries none"
                );
                assert!(
                    !cause.is_empty(),
                    "the snapshot must carry the underlying permission cause"
                );
            }
            other => {
                panic!("a non-NotFound metadata error must read Contended, got {other:?}")
            }
        }

        let db_display = db_path.display().to_string();
        let msg = refusal.expect("a presence read failure must refuse, not read as absent");
        assert!(
            msg.contains(&db_display),
            "the refusal must name the database path: {msg}"
        );
        assert!(
            msg.contains("unreadable"),
            "the refusal must say unreadable: {msg}"
        );
        let lower = msg.to_lowercase();
        assert!(
            lower.contains("permission denied"),
            "the refusal must name the underlying permission cause: {msg}"
        );
        for forbidden in [
            "waited",
            "budget",
            "contention",
            "another process",
            "retry once the other process",
        ] {
            assert!(
                !lower.contains(forbidden),
                "a no-retry presence failure must not claim `{forbidden}`: {msg}"
            );
        }
        assert!(
            !msg.contains("graph is stale"),
            "a presence failure is never a stale verdict: {msg}"
        );

        assert!(
            line.contains("CONTENDED"),
            "the staleness line must name contention: {line}"
        );
        assert!(
            line.contains(&db_display),
            "the contention line must name the database path: {line}"
        );
        assert!(
            !line.contains("no scan yet"),
            "a read failure is not an absent scan: {line}"
        );

        assert!(
            !fresh,
            "is_fresh must fail closed on a presence read error, not read the database as absent"
        );
        assert!(!stale, "contention is never a stale verdict: {stale}");
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Lock-order refusal out of the freshness gather (phase-05 task-73)
    // ------------------------------------------------------------------

    /// With this root's `specs.lock` held in this process and no live session,
    /// a session-backed freshness probe (the `Scan` row read) refuses on lock
    /// order: the fallible gather returns the distinguished
    /// `LockOrderRefusal` as its outermost error (not wrapped, not retried as
    /// contention). The infallible-wrapper `Contended` render of that refusal
    /// (zero waited and budget, the refusal text as cause, the database named)
    /// is pinned purely by `src/git/tests.rs`'s
    /// `contended_snapshot_carries_the_presence_probe_discriminator`,
    /// `staleness_line_from_snapshot_keys_the_presence_shape_on_the_discriminator`
    /// and `freshness_render_table_over_one_snapshot`. A corrupt database with
    /// no `specs.lock` held stays the ordinary terminal `Contended` (`Ok`,
    /// waited zero, a non-empty cause) rather than a refusal. Finally, on a
    /// scratch apg root with no `db.lbug` (the ensure ping is skipped),
    /// `with_session_before_spec_lock` re-runs its fenced body once on a direct
    /// refusal: the closure runs twice, holding the re-taken `specs.lock` each
    /// time (so the guard was dropped and the lock re-taken between the runs),
    /// and the helper returns the second run's `Ok(())`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn lock_order_refusal_propagates_out_of_the_freshness_gather() {
        // ---- specs.lock held, no live session: the distinguished refusal ---
        // The fixture tags avoid the word `lock` in the scratch path: a failed
        // session request renders that path in its error text, and
        // `is_transient_read_error` would classify the word as contention.
        let repo = fixture_repo("freshness-guard-held");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let state = git_state(&apg);

        let lock = apg::artifacts::acquire_spec_lock(&apg).expect("acquire specs.lock");
        let err = freshness_differences_with_result(&apg, &state)
            .expect_err("specs.lock held with no live session must be the lock-order refusal");
        let refusal = err
            .downcast_ref::<apg::session::LockOrderRefusal>()
            .unwrap_or_else(|| {
                panic!("the outermost error must be the distinguished LockOrderRefusal: {err:#}")
            });
        assert_eq!(refusal, &apg::session::LockOrderRefusal::new(&apg));
        assert!(
            err.downcast_ref::<FreshnessReadFailure>().is_none(),
            "the refusal must not be wrapped in FreshnessReadFailure: {err:#}"
        );
        drop(lock);
        testutil::remove(&repo);

        // ---- corrupt db, no specs.lock held: ordinary terminal Contended ---
        let repo = fixture_repo("freshness-corrupt-db");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db_path = apg.join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for suffix in ["wal", "shm"] {
            let _ = std::fs::remove_file(format!("{}.{suffix}", db_path.display()));
        }
        let state = git_state(&apg);
        let snapshot = freshness_differences_with_result(&apg, &state).unwrap_or_else(|err| {
            panic!(
                "a corrupt database with specs.lock free must be an ordinary Contended, not a refusal: {err:#}"
            )
        });
        match snapshot {
            FreshnessSnapshot::Contended {
                database,
                waited,
                cause,
                ..
            } => {
                assert_eq!(database, db_path, "the contention snapshot names db.lbug");
                assert_eq!(
                    waited,
                    std::time::Duration::ZERO,
                    "a corrupt database fails on the first read (no retry)"
                );
                assert!(
                    !cause.is_empty(),
                    "the terminal Contended carries the underlying read failure"
                );
            }
            other => panic!(
                "a corrupt database must read Contended, never Stale or a refusal wrapper: {other:?}"
            ),
        }
        testutil::remove(&repo);

        // ---- with_session_before_spec_lock re-runs a direct refusal --------
        let repo = fixture_repo("freshness-guard-retry");
        let apg_root = repo.apg_root();
        assert!(
            !apg_root.join(specs::TRANS).join("db.lbug").exists(),
            "the retry root has no db.lbug, so the ensure ping is skipped"
        );
        let mut calls = 0;
        let mut lock_held_during_run = Vec::new();
        let result: anyhow::Result<()> =
            apg::session::with_session_before_spec_lock(&apg_root, || {
                calls += 1;
                lock_held_during_run.push(apg::artifacts::db::spec_lock_held(&apg_root));
                if calls == 1 {
                    Err(anyhow::Error::new(apg::session::LockOrderRefusal::new(
                        &apg_root,
                    )))
                } else {
                    Ok(())
                }
            });
        result.unwrap_or_else(|err| {
            panic!(
                "with_session_before_spec_lock must re-run the fenced body on a direct LockOrderRefusal and return Ok(()): {err:#}"
            )
        });
        assert_eq!(
            calls, 2,
            "a direct LockOrderRefusal re-runs the fenced body once"
        );
        assert_eq!(
            lock_held_during_run,
            vec![true, true],
            "specs.lock is held on both runs: the guard was dropped and re-taken between them"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // One status collection threads the snapshot file map
    // ------------------------------------------------------------------

    /// One captured [`StatusCollection`] threads the snapshot file map: on a
    /// fixed full-state fixture (a committed rename beside a worktree
    /// addition, a worktree deletion of a tracked file and a worktree
    /// modification) the file-map entries [`Manifest::from_status`] builds
    /// from the collection equal the standalone [`Manifest::build`]
    /// reference — and both equal a hard-coded golden file map pinning
    /// today's path -> blob-OID output. The collection-fed entry takes the
    /// `&StatusCollection` itself (no `StatusSource` argument); the closing
    /// arm proves it consumes that captured state rather than re-walking
    /// status — after the tree gains ANOTHER untracked file the
    /// already-captured collection still yields the golden file map, while a
    /// fresh standalone build sees the new addition.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn one_status_collection_threads_a_delta_equal_to_the_standalone_golden() {
        use apg::cache::{Manifest, blob_oid_of_bytes};
        use std::collections::{BTreeMap, BTreeSet};

        let repo = fixture_repo("manifest-one-collection");
        let git = git2_repo(&repo);

        // Fixed full-state base: one file to modify, one to delete in the
        // worktree, one to rename in a commit.
        repo.write("base/keep.txt", "keep\n");
        repo.write("base/remove.txt", "remove\n");
        repo.write("base/rename-old.txt", "rename me\n");
        repo.commit_all("base files");

        // A COMMITTED rename (status rename detection stays off): identical
        // bytes at the new path.
        let old = std::fs::read(repo.root.join("base/rename-old.txt")).unwrap();
        std::fs::remove_file(repo.root.join("base/rename-old.txt")).unwrap();
        std::fs::write(repo.root.join("base/rename-new.txt"), old).unwrap();
        repo.commit_all("rename base/rename-old.txt -> base/rename-new.txt");

        // The working-tree half at HEAD: an untracked addition, a tracked
        // deletion and a tracked modification.
        repo.write("added.txt", "added\n");
        std::fs::remove_file(repo.root.join("base/remove.txt")).unwrap();
        repo.write("base/keep.txt", "keep, modified\n");

        // ONE collection — the scan's single capture.
        let source = RepoStatusSource::scan(&git);
        let collection = source
            .capture()
            .expect("the fixture's one status walk must succeed");
        assert!(
            collection.renames.is_empty(),
            "rename detection is off: a committed rename is not a status rename"
        );
        let status_paths: BTreeSet<&str> =
            collection.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            status_paths,
            BTreeSet::from(["added.txt", "base/keep.txt", "base/remove.txt"]),
            "the one capture must carry exactly the working-tree half"
        );

        // The collection-fed manifest and the standalone Manifest::build
        // reference yield the same file-map entries.
        let threaded = Manifest::from_status(&repo.root, &collection);
        let standalone = Manifest::build(&repo.root);
        assert_eq!(
            threaded.entries, standalone.entries,
            "the collection-fed file map must equal the standalone build"
        );

        // The hard-coded golden file map for this fixed fixture: the seed's
        // `.gitignore` and `apg/config.json` (hashed from their seeded bytes,
        // so the binary-managed version does not pin this golden), the
        // untracked addition, the modified tracked file's new content
        // identity, and the committed rename at its new path; the deleted
        // tracked file and the rename's old path are absent.
        let fixture_oid =
            |rel: &str| blob_oid_of_bytes(&std::fs::read(repo.root.join(rel)).unwrap());
        let golden = BTreeMap::from([
            (".gitignore".to_string(), fixture_oid(".gitignore")),
            ("added.txt".to_string(), blob_oid_of_bytes(b"added\n")),
            (
                "apg/config.json".to_string(),
                fixture_oid("apg/config.json"),
            ),
            (
                "base/keep.txt".to_string(),
                blob_oid_of_bytes(b"keep, modified\n"),
            ),
            (
                "base/rename-new.txt".to_string(),
                blob_oid_of_bytes(b"rename me\n"),
            ),
        ]);
        assert_eq!(
            threaded.entries, golden,
            "the collection-fed entries must match the hard-coded golden file map"
        );
        assert_eq!(
            standalone.entries, golden,
            "the standalone build entries must match the same hard-coded golden file map"
        );

        // No second status walk: a later untracked file is invisible to the
        // already-captured collection (Manifest::from_status has no source to
        // capture from), while a fresh standalone build sees it.
        repo.write("late.txt", "late\n");
        let threaded_stale = Manifest::from_status(&repo.root, &collection);
        assert_eq!(
            threaded_stale.entries, golden,
            "the collection-fed entry consumes the passed collection, never a fresh walk"
        );
        let fresh = Manifest::build(&repo.root);
        assert!(
            fresh.entries.contains_key("late.txt"),
            "a fresh standalone build must see the later untracked file: {:?}",
            fresh.entries
        );
        assert_ne!(
            fresh.entries, golden,
            "a fresh standalone build must not still yield the stale golden file map"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Release script prints the annotated tag's object SHA and target SHA
    // ------------------------------------------------------------------

    /// The real `scripts/release.sh` (copied into a scratch `/tmp` repo with a
    /// no-op `scripts/gate.sh` stub) creates the annotated release tag at the
    /// release HEAD and prints two 40-hex SHAs: the tag object
    /// (`git rev-parse refs/tags/vX.Y.Z`) and the commit it targets
    /// (`git rev-parse vX.Y.Z^{commit}`). For an annotated tag the object and
    /// the target commit differ, and the target is the release HEAD, not the
    /// later formula-revisions commit.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn release_script_prints_tag_object_and_target_sha() {
        use std::os::unix::fs::PermissionsExt;

        const VERSION: &str = "9.8.7";
        let repo = fixture_repo("release-tag-sha");
        let source = testutil::invoking_checkout_root();
        repo.write(
            "scripts/release.sh",
            &std::fs::read_to_string(source.join("scripts/release.sh")).unwrap(),
        );
        // The script runs the full repo gate; the scratch fixture has no gate.
        repo.write("scripts/gate.sh", "#!/usr/bin/env bash\nexit 0\n");
        for script in ["scripts/release.sh", "scripts/gate.sh"] {
            let path = repo.root.join(script);
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        repo.write(
            "Cargo.toml",
            &format!("[package]\nname = \"release-fixture\"\nversion = \"{VERSION}\"\n"),
        );
        repo.write(
            "Formula/fixture.rb",
            "class Fixture < Formula\n  url \"https://example.invalid/apg.git\",\n      tag:      \"v0.0.1\",\n      revision: \"0000000000000000000000000000000000000000\"\n  bottle do\n    root_url \"https://github.com/antz29/apg/releases/download/v0.0.1\"\n    rebuild 1\n  end\nend\n",
        );
        let release_head = repo.commit_all("release content");

        let out = std::process::Command::new("bash")
            .current_dir(&repo.root)
            .args(["scripts/release.sh", VERSION])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn bash scripts/release.sh");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "scripts/release.sh failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );

        let git = git2_repo(&repo);
        let tag_object = git
            .refname_to_id(&format!("refs/tags/v{VERSION}"))
            .expect("the script creates the annotated release tag");
        let tag = git
            .find_tag(tag_object)
            .expect("the release tag is annotated, not lightweight");
        let target_commit = tag.target_id();
        assert_eq!(
            target_commit.to_string(),
            release_head,
            "the tag targets the release HEAD, not the later formula-revisions commit"
        );
        assert_ne!(
            tag_object, target_commit,
            "an annotated tag object is distinct from the commit it targets"
        );

        let printed = |label: &str| -> String {
            let prefix = format!("==> {label}: ");
            let line = stdout
                .lines()
                .find_map(|l| l.strip_prefix(&prefix))
                .unwrap_or_else(|| panic!("stdout must carry `{prefix}<sha>`:\n{stdout}"));
            assert!(
                line.len() == 40
                    && line
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "`{prefix}` must be one lowercase 40-hex SHA, got `{line}`"
            );
            line.to_string()
        };
        let printed_tag = printed("Tag object SHA");
        let printed_commit = printed("Tag target commit SHA");
        assert_eq!(
            printed_tag,
            tag_object.to_string(),
            "the printed tag object SHA must be the annotated tag object"
        );
        assert_eq!(
            printed_commit,
            target_commit.to_string(),
            "the printed target commit SHA must be the commit the tag points at"
        );
        assert_ne!(
            printed_tag, printed_commit,
            "the annotated tag object SHA and its target commit SHA differ"
        );

        testutil::remove(&repo);
    }
}
