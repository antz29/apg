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
    let (_, rows) = apg::splice::seed::query_rows(
        &conn,
        "MATCH (s:Scan) RETURN s.git_sha, s.git_clean, s.content_key, s.scanned_at",
    )
    .unwrap();
    assert_eq!(rows.len(), 1, "the database carries exactly one Scan row");
    let row = &rows[0];
    (
        apg::splice::seed::cell(row, 0),
        apg::splice::seed::cell(row, 1),
        apg::splice::seed::cell(row, 2),
        apg::splice::seed::cell(row, 3),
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

/// A fixture repo in durable backlog mode: the committed `apg/config.json`
/// carries `durable: true` and a hand-written committed `apg/backlog/**`
/// `ignore` entry — fixture data, not a rule `apg init` adds — and
/// `apg/backlog/` is not gitignored, so item files written under it are
/// tracked exactly as durable mode keeps them. Backlog markdown stays out of
/// the scan because the tool-owned top-level `apg/` layout is pruned, not
/// because of that entry.
fn durable_backlog_repo(tag: &str) -> Repo {
    let repo = Repo::new(tag);
    repo.write(
        "apg/config.json",
        &format!(
            "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\",\n  \
             \"durable\": true,\n  \"ignore\": [\"apg/backlog/**\"]\n}}\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    repo.commit_all("durable backlog config");
    repo
}

/// e2e tier -- real I/O: every test here creates scratch git repos/DBs
/// under the temp dir, writes files, runs git2/libgit2 operations or spawns
/// the `apg` binary. Each is `#[ignore]`d, so a plain `cargo test` never
/// runs one; the only entry point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    // ------------------------------------------------------------------
    // Staleness (git2-based reads; pure-git2 fixtures — no git CLI)
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn same_sha_and_clean_is_fresh() {
        let repo = fixture_repo("fresh");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(
            !is_stale(&apg),
            "clean tree at the recorded sha must be fresh"
        );
        assert!(refusal_message(&apg).is_none());
        let cur = git_state(&apg);
        assert_eq!(
            staleness_line(&apg, &cur),
            format!("Git state: recorded {sha}@true vs current {sha}@true → FRESH")
        );
        testutil::remove(&repo);
    }

    /// A non-backlog commit changes the tracked content identity, so the DB is
    /// stale — the backlog filter must not mask ordinary divergence. Under
    /// content identity a message-only commit (same tree) is fresh; this
    /// fixture commits a real byte change.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn non_backlog_commit_reads_stale() {
        let repo = fixture_repo("sha");
        let sha0 = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha0), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));
        repo.write("src/second.txt", "second\n");
        let sha1 = repo.commit_all("second");
        assert_ne!(sha0, sha1);
        assert!(
            is_stale(&apg),
            "a non-backlog commit must make the DB stale"
        );
        let msg = refusal_message(&apg).unwrap();
        assert!(
            msg.contains(&format!("recorded {sha0}@true, current {sha1}@true")),
            "refusal message: {msg}"
        );
        assert!(
            msg.contains("differing: content key"),
            "the changed tracked content is the differing input: {msg}"
        );
        assert!(msg.contains("run `apg scan` before mutating"), "{msg}");
        assert!(staleness_line(&apg, &git_state(&apg)).contains("→ STALE"));
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn dirty_tree_at_same_sha_is_stale() {
        let repo = fixture_repo("dirty");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(!is_stale(&apg));
        // Same sha, but the tree moved: the scan did not see this content.
        repo.write(".gitignore", "apg/.trans/\n# dirty after scan\n");
        assert!(!git_state(&apg).clean);
        assert!(
            is_stale(&apg),
            "a dirty tree at the same sha must be stale (recorded clean=true)"
        );
        assert!(
            refusal_message(&apg)
                .unwrap()
                .contains(&format!("recorded {sha}@true")),
            "dirty-state message should name the recorded clean state"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn recorded_dirty_matching_dirty_tree_is_fresh() {
        // A scan over an already-dirty tree records clean=false; the same dirty
        // tree at the same sha is (by design) indistinguishable from it, so the
        // DB stays fresh until the tree changes again.
        let repo = fixture_repo("dirtyrec");
        repo.write("dirty.txt", "x");
        assert!(!git_state(&repo.root).clean);
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), false, "2026-09-07T00:00:00Z");
        assert!(!is_stale(&apg));
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn no_recorded_scan_meta_is_stale() {
        let repo = fixture_repo("norec");
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        // DB exists in a git repo, but its own `Scan` row records no scan:
        // freshness cannot be verified.
        assert!(is_stale(&apg));
        let msg = refusal_message(&apg).unwrap();
        assert!(msg.contains("recorded -@-"), "{msg}");
        assert!(msg.contains("run `apg scan` before mutating"), "{msg}");
        // A blank `Scan` row (empty sha) is the same absent record.
        testutil::write_scan_meta_keyed(&apg, None, false, "2026-09-07T00:00:00Z", None);
        assert!(is_stale(&apg), "a blank Scan row records no scan");
        assert!(
            refusal_message(&apg).unwrap().contains("recorded -@-"),
            "a blank row still reads as no recorded state"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn non_git_repo_is_never_stale() {
        // A DB whose scan was not in a git repo, plus no git repo now → N/A.
        let dir = std::env::temp_dir().join(format!("apg-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let apg = dir.join("apg");
        // A real (schema-carrying) DB, so the recorded scan's DB half can be
        // materialized; is_fresh still short-circuits on "not a git repo".
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, None, false, "2026-09-07T00:00:00Z");
        assert!(!is_stale(&apg));
        // The gate is N/A, but the fast-path is NOT fresh: is_stale != !is_fresh.
        assert!(!is_fresh(&apg), "not a git repo → nothing to reuse");
        assert!(refusal_message(&apg).is_none());
        assert_eq!(
            staleness_line(&apg, &git_state(&apg)),
            "Git state: N/A (not a git repo)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn no_db_is_never_stale() {
        let repo = fixture_repo("nodb");
        let apg = repo.apg_root();
        // There is no DB to carry a `Scan` row, so no recorded state can
        // disagree with the tree.
        assert!(!is_stale(&apg));
        // No DB → the fast-path is NOT fresh (nothing to reuse): is_stale !=
        // !is_fresh for this N/A gate case.
        assert!(!is_fresh(&apg));
        assert_eq!(
            staleness_line(&apg, &git_state(&apg)),
            format!("Git state: no scan yet (current {}@true)", repo.head_sha())
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Phase-01 task-9: content-identity freshness (win A)
    // ------------------------------------------------------------------

    /// The DB-existence precondition: with no `db.lbug` the fast-path is NOT
    /// fresh (there is nothing to reuse) — even when a scan would otherwise
    /// agree. With the DB present it must ALSO carry the agreeing `Scan` row
    /// (`db_recorded_scan`); an absent or blank row records no scan.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn is_fresh_requires_the_live_db() {
        let repo = fixture_repo("freshdb");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        // No DB → not fresh (nothing to reuse); the gate is N/A without a DB
        // (is_stale != !is_fresh).
        assert!(!is_fresh(&apg), "no db.lbug → not fresh");
        assert!(
            !is_stale(&apg),
            "the gate is N/A without a DB (is_stale != !is_fresh)"
        );
        // A DB that does not carry the agreeing Scan row is still not fresh.
        testutil::touch_db(&apg);
        assert!(
            !is_fresh(&apg),
            "a DB with no Scan row records no scan → not fresh"
        );
        // The preceding is_fresh lazily started the live session holding
        // db.lbug; close it under the rebuild guard for each direct Scan-row
        // write, and the next is_fresh lazily starts a fresh session over the
        // written row.
        with_session_closed(&apg, || {
            testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        });
        assert!(is_fresh(&apg), "matching recorded state + DB → fresh");
        assert!(!is_stale(&apg));
        // A blank Scan row (empty sha) records no scan → not fresh.
        with_session_closed(&apg, || {
            testutil::write_scan_meta_keyed(&apg, None, false, "2026-09-07T00:00:00Z", None);
        });
        assert!(!is_fresh(&apg), "no recorded scan → not fresh");
        assert!(is_stale(&apg), "DB in a repo with no recorded scan → stale");
        testutil::remove(&repo);
    }

    /// A pre-hardening `Scan` row (no content-identity key) cannot be verified:
    /// it is NOT fresh and the gate treats it as stale.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn pre_hardening_scan_meta_is_not_fresh() {
        let repo = fixture_repo("prehard");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta_keyed(&apg, Some(&sha), true, "2026-09-07T00:00:00Z", None);
        assert!(
            !is_fresh(&apg),
            "missing key → freshness cannot be verified"
        );
        assert!(is_stale(&apg));
        testutil::remove(&repo);
    }

    /// mtime is never consulted: touching a tracked file forward without
    /// changing a byte keeps the DB fresh.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn touch_without_byte_change_stays_fresh() {
        let repo = fixture_repo("touch");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));
        // Bump the mtime far into the future — bytes unchanged.
        let p = repo.root.join("apg/config.json");
        let before = std::fs::read(&p).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        drop(f);
        assert_eq!(
            std::fs::read(&p).unwrap(),
            before,
            "bytes must be unchanged"
        );
        assert!(
            is_fresh(&apg),
            "a touch without a byte change must stay fresh"
        );
        assert!(!is_stale(&apg));
        testutil::remove(&repo);
    }

    /// A byte edit at the same sha changes the content identity: the DB is not
    /// fresh and the gate is stale.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn content_identity_byte_edit_invalidates() {
        let repo = fixture_repo("byteedit");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));
        repo.write(
            "apg/config.json",
            "{\n  \"default\": \"edited\",\n  \"types\": []\n}\n",
        );
        assert!(!is_fresh(&apg), "a byte edit must invalidate freshness");
        assert!(is_stale(&apg));
        assert!(staleness_line(&apg, &git_state(&apg)).contains("→ STALE"));
        testutil::remove(&repo);
    }

    /// Gitignored content is outside the freshness verdict: adding an ignored
    /// file after the recorded scan, then editing it, changes no tracked or
    /// untracked-unignored byte — Git still reports the tree clean, the content
    /// identity is unchanged, and the DB stays fresh (never a false STALE).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn ignored_file_add_and_edit_stay_fresh() {
        let repo = fixture_repo("ignoredfresh");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let baseline = git_state(&apg);
        assert!(baseline.clean);
        assert!(is_fresh(&apg));

        // A NEW file in the gitignored scratch tree (`apg/.scratch/` is in the
        // fixture's `.gitignore`): Git reports nothing at all.
        let ignored = "apg/.scratch/ignored-note.md";
        repo.write(ignored, "# ignored note\n");
        assert!(
            path_is_ignored(&repo.root, Path::new(ignored)),
            "the scratch note must actually be gitignored"
        );
        let after_add = git_state(&apg);
        assert!(after_add.clean, "an ignored file must not dirty the tree");
        assert_eq!(
            after_add.content_key, baseline.content_key,
            "an ignored file must not move the content key"
        );
        assert!(is_fresh(&apg), "adding an ignored file must stay fresh");
        assert!(!is_stale(&apg), "an ignored file is never stale");
        let line = staleness_line(&apg, &after_add);
        assert!(
            line.ends_with("→ FRESH"),
            "an ignored file must print FRESH: {line}"
        );

        // Editing it (different bytes) is still outside the verdict.
        repo.write(ignored, "# ignored note, edited\n");
        let after_edit = git_state(&apg);
        assert!(
            after_edit.clean,
            "editing an ignored file must not dirty the tree"
        );
        assert_eq!(
            after_edit.content_key, baseline.content_key,
            "editing an ignored file must not move the content key"
        );
        assert!(is_fresh(&apg), "editing an ignored file must stay fresh");
        assert!(!is_stale(&apg), "an ignored file is never stale");
        let line = staleness_line(&apg, &after_edit);
        assert!(
            line.ends_with("→ FRESH"),
            "an edited ignored file must print FRESH: {line}"
        );
        testutil::remove(&repo);
    }

    /// A tracked byte change is inside the verdict: editing the tracked
    /// `apg/config.json` at the recorded sha moves the content identity, so the
    /// DB is not fresh and the gate reads stale naming the changed content.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn tracked_byte_change_reads_stale() {
        let repo = fixture_repo("trackedstale");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));
        repo.write(
            "apg/config.json",
            "{\n  \"default\": \"edited\",\n  \"types\": []\n}\n",
        );
        assert!(
            !is_fresh(&apg),
            "a tracked byte edit must invalidate freshness"
        );
        assert!(is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ STALE"), "{line}");
        assert!(line.contains("differing: content key"), "{line}");
        testutil::remove(&repo);
    }

    /// An untracked, unignored file is inside the verdict: a new root-level
    /// file at the recorded sha moves the content identity and dirties the
    /// tree, so the DB is not fresh and the gate reads stale.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn untracked_unignored_file_reads_stale() {
        let repo = fixture_repo("untrackedstale");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));
        repo.write("untracked.txt", "new content\n");
        assert!(
            !path_is_ignored(&repo.root, Path::new("untracked.txt")),
            "the new file must be unignored"
        );
        assert!(
            !is_fresh(&apg),
            "an untracked, unignored file must invalidate freshness"
        );
        assert!(is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ STALE"), "{line}");
        assert!(line.contains("differing: content key"), "{line}");
        testutil::remove(&repo);
    }

    /// A durable-mode commit that touches only `apg/backlog/**` is outside the
    /// scan freshness key: the tracked content identity excludes the backlog, so
    /// the graph stays fresh even though HEAD moved.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn backlog_only_commit_leaves_the_graph_fresh() {
        let repo = durable_backlog_repo("backlog-commit-fresh");
        repo.write("apg/backlog/item-1.md", "# item one\n");
        repo.commit_all("seed backlog item");
        let sha0 = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha0), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));

        // A commit that touches only the tracked backlog item(s).
        repo.write("apg/backlog/item-1.md", "# item one\n\nedited body\n");
        repo.write("apg/backlog/item-2.md", "# item two\n");
        let sha1 = repo.commit_all("backlog-only commit");
        assert_ne!(sha0, sha1, "the backlog-only commit moved HEAD");
        assert!(
            repo.is_clean(),
            "the backlog-only commit leaves a clean tree"
        );
        assert!(
            is_fresh(&apg),
            "a backlog-only commit must leave the graph fresh"
        );
        assert!(!is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ FRESH"), "printed line: {line}");
        assert!(
            !line.contains("differing:"),
            "a backlog-only commit names no differing input: {line}"
        );
        testutil::remove(&repo);
    }

    /// A durable-mode working-tree edit confined to a tracked `apg/backlog/**`
    /// item is filtered out of the working-tree status fold, so the graph stays
    /// fresh though the raw checkout is dirty — while a non-backlog working-tree
    /// change in the same tree still reads stale (the filter is narrow).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn backlog_only_working_tree_change_leaves_the_graph_fresh() {
        let repo = durable_backlog_repo("backlog-edit-fresh");
        repo.write("apg/backlog/item-1.md", "# item one\n");
        let sha = repo.commit_all("seed backlog item");
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));

        // Working-tree-only edit of the tracked item: the raw checkout is
        // dirty, but the graph-relevant content is unchanged.
        repo.write("apg/backlog/item-1.md", "# item one\n\nedited body\n");
        assert!(!git_state(&apg).clean, "the raw checkout is dirty");
        assert!(
            is_fresh(&apg),
            "a backlog-only working-tree edit must leave the graph fresh"
        );
        assert!(!is_stale(&apg));

        // A non-backlog working-tree change in the same tree still stales.
        repo.write("src/feature.txt", "fn feature() {}\n");
        assert!(
            is_stale(&apg),
            "a non-backlog working-tree change must still read stale"
        );
        assert!(
            refusal_message(&apg)
                .unwrap()
                .contains("differing: content key"),
            "the non-backlog change is the differing input"
        );
        testutil::remove(&repo);
    }

    /// A commit that touches only `apg/logs/**` — the change-set log store, the
    /// second excluded prefix — is outside the scan freshness key exactly as a
    /// backlog-only commit is: the tracked content identity excludes it, so the
    /// graph stays fresh though HEAD moved — while a non-log commit in the same
    /// repo still moves the key and reads stale (the filter is narrow).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn logs_only_commit_leaves_the_graph_fresh() {
        let repo = fixture_repo("logs-commit-fresh");
        repo.write("apg/logs/run-1.log", "scan started\n");
        let sha0 = repo.commit_all("seed change-set log");
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha0), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));

        // A commit that touches only the tracked log store.
        repo.write("apg/logs/run-1.log", "scan started\nscan done\n");
        repo.write("apg/logs/run-2.log", "second run\n");
        let sha1 = repo.commit_all("logs-only commit");
        assert_ne!(sha0, sha1, "the logs-only commit moved HEAD");
        assert!(repo.is_clean(), "the logs-only commit leaves a clean tree");
        assert!(
            is_fresh(&apg),
            "a logs-only commit must leave the graph fresh"
        );
        assert!(!is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ FRESH"), "printed line: {line}");
        assert!(
            !line.contains("differing:"),
            "a logs-only commit names no differing input: {line}"
        );

        // The filter is narrow: an ordinary source commit still stales.
        repo.write("src/feature.txt", "fn feature() {}\n");
        repo.commit_all("source commit");
        assert!(is_stale(&apg), "a non-log commit must still read stale");
        testutil::remove(&repo);
    }

    /// A working-tree edit confined to `apg/logs/**` is filtered out of the
    /// working-tree status fold, so the graph stays fresh though the raw
    /// checkout is dirty — while a non-log working-tree change in the same tree
    /// still reads stale (the filter is narrow).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn logs_only_working_tree_change_leaves_the_graph_fresh() {
        let repo = fixture_repo("logs-edit-fresh");
        repo.write("apg/logs/run-1.log", "scan started\n");
        let sha = repo.commit_all("seed change-set log");
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));

        // Working-tree-only edit of the tracked log: the raw checkout is dirty,
        // but the graph-relevant content is unchanged.
        repo.write("apg/logs/run-1.log", "scan started\nscan done\n");
        assert!(!git_state(&apg).clean, "the raw checkout is dirty");
        assert!(
            is_fresh(&apg),
            "a logs-only working-tree edit must leave the graph fresh"
        );
        assert!(!is_stale(&apg));

        // An untracked log file joins the same filtered prefix.
        repo.write("apg/logs/run-2.log", "second run\n");
        assert!(
            is_fresh(&apg),
            "an untracked log file is also filtered out of the key"
        );

        // A non-log working-tree change in the same tree still stales.
        repo.write("src/feature.txt", "fn feature() {}\n");
        assert!(
            is_stale(&apg),
            "a non-log working-tree change must still read stale"
        );
        assert!(
            refusal_message(&apg)
                .unwrap()
                .contains("differing: content key"),
            "the non-log change is the differing input"
        );
        testutil::remove(&repo);
    }

    /// `project_start_at` seeds main's scan without a rescan when the only
    /// change since the scan is a backlog-only commit: the freshness gate is
    /// blind to it, so start copies main's DB into the branch instead of
    /// refusing for a stale graph.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/worktree); run via cargo test-e2e"]
    fn project_start_needs_no_rescan_after_a_backlog_only_commit() {
        let repo = durable_backlog_repo("start-backlog-fresh");
        // A conforming sibling item: `project start` loads and parses the whole
        // queue, so every item in it must carry the `---` metadata fence.
        repo.write(
            "apg/backlog/item-1.md",
            "---\nstate: next\nrank: 20\n---\n# item one\n",
        );
        // `project start demo` claims the item whose id is the project name.
        repo.write(
            "apg/backlog/demo.md",
            "---\nstate: next\nrank: 10\n---\ndemo body\n",
        );
        repo.commit_all("seed backlog item");
        let sha0 = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha0), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));

        // A backlog-only commit since the last scan. The main checkout stays
        // clean, so start's dirty-check passes; only freshness could refuse.
        repo.write(
            "apg/backlog/item-1.md",
            "---\nstate: next\nrank: 20\n---\n# item one\n\nedited body\n",
        );
        repo.commit_all("backlog-only commit");
        assert!(repo.is_clean());
        assert!(is_fresh(&apg));

        // start seeds main's scan into the branch — no frontend rescan.
        let wt = apg::project_cmd::project_start_at(&apg, "demo").unwrap();
        assert!(wt.is_dir(), "project start created the worktree");
        assert!(
            wt.join(specs::LAYOUT)
                .join(specs::TRANS)
                .join("db.lbug")
                .exists(),
            "the branch DB was seeded from main's scan"
        );
        testutil::remove(&repo);
    }

    /// `is_fresh_with_state` consumes the caller's captured `GitState`: on the
    /// same state it agrees with `is_fresh` in both directions (fresh, a
    /// byte-identical touch, a one-byte edit), and a state captured before the
    /// tree moved keeps its recorded verdict even after the tree dirties —
    /// proving the predicate uses its argument rather than re-reading the tree.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn is_fresh_with_state_consumes_the_captured_state() {
        let repo = fixture_repo("state-agree");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");

        // Fresh agreement: the captured state is exactly what is_fresh reads.
        let fresh = git_state(&apg);
        assert!(
            is_fresh(&apg) && is_fresh_with_state(&apg, &fresh),
            "a fresh tree must read fresh through both entry points"
        );
        // The collect-all captured-state entry point agrees with the fast-path
        // predicate on the SAME state: consuming `fresh` yields Fresh, never a
        // differing input.
        assert_eq!(
            is_fresh_with_state(&apg, &fresh),
            matches!(
                freshness_differences_with(&apg, &fresh),
                FreshnessSnapshot::Fresh { .. }
            ),
            "the two captured-state entry points must agree on the fresh verdict"
        );

        // Byte-identical touch: mtime is never consulted — both stay fresh.
        let p = repo.root.join("apg/config.json");
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        drop(f);
        let touched = git_state(&apg);
        assert!(
            is_fresh(&apg) && is_fresh_with_state(&apg, &touched),
            "a touch without a byte change must stay fresh through both entry points"
        );

        // Divergent-state discriminator: capture the state while fresh, then
        // dirty the tree with an untracked file. The captured state still
        // matches the recorded scan, while is_fresh re-reads the dirty tree.
        let s1 = git_state(&apg);
        repo.write("untracked-after-capture.txt", "x");
        assert!(
            !git_state(&apg).clean,
            "the untracked file must dirty the tree"
        );
        assert!(
            is_fresh_with_state(&apg, &s1),
            "the predicate must consume the captured state, not re-read the tree"
        );
        assert!(
            !is_fresh(&apg),
            "is_fresh re-reads the dirty tree and reads stale"
        );
        testutil::remove(&repo);

        // Stale agreement: one byte edited in a tracked file — both false.
        let repo = fixture_repo("state-stale");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg));
        repo.write(
            "apg/config.json",
            "{\n  \"default\": \"edited\",\n  \"types\": []\n}\n",
        );
        let edited = git_state(&apg);
        assert!(
            !is_fresh(&apg) && !is_fresh_with_state(&apg, &edited),
            "a one-byte edit at the same sha must read stale through both entry points"
        );
        // Both directions agree on the SAME captured state: the collect-all
        // verdict is Stale naming the content key, and the fast-path predicate
        // reads stale too.
        let differing = match freshness_differences_with(&apg, &edited) {
            FreshnessSnapshot::Stale { differing, .. } => differing,
            FreshnessSnapshot::Fresh { .. } => panic!("an edit must read stale, not fresh"),
            FreshnessSnapshot::NotApplicable { .. } => {
                panic!("a fixture with a database and a HEAD sha is never not-applicable")
            }
            FreshnessSnapshot::Contended { .. } => {
                panic!("a readable fixture must never read contended")
            }
        };
        assert!(
            differing.contains(&"content key"),
            "the stale captured-state verdict must name the content key: {differing:?}"
        );
        assert_eq!(
            is_fresh_with_state(&apg, &edited),
            matches!(
                freshness_differences_with(&apg, &edited),
                FreshnessSnapshot::Fresh { .. }
            ),
            "the two captured-state entry points must agree on the stale verdict"
        );
        testutil::remove(&repo);
    }

    /// A recorded DIRTY tree matched by content stays fresh; a content change
    /// of that same dirty tree at the same sha invalidates it (recorded
    /// `clean=false` alone is not enough — the digest must match too).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn recorded_dirty_content_change_invalidates() {
        let repo = fixture_repo("dirtykey");
        repo.write("scratch.txt", "one");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), false, "2026-09-07T00:00:00Z");
        assert!(
            is_fresh(&apg),
            "same dirty content at the same sha is fresh"
        );
        // Same sha, still dirty — but the dirty content changed.
        repo.write("scratch.txt", "two");
        assert!(!is_fresh(&apg), "changed dirty content must invalidate");
        assert!(is_stale(&apg));
        testutil::remove(&repo);
    }

    /// `staleness_line` prints the SAME verdict `is_fresh` returns — in both
    /// directions. A recorded-dirty tree whose content digest changed at the
    /// same sha prints STALE from BOTH (never FRESH followed by a full run).
    /// The pending-state (dirty row, pending-removal ledger) and table-shape
    /// arms each start from an otherwise-fresh DB and flip exactly one input,
    /// so each reads fresh if its production check is removed. A final arm
    /// flips TWO inputs at once (a foreign content key AND a pending-removal
    /// identity) on an otherwise-fresh fixture and pins that
    /// `freshness_differences` collects both in its single result and
    /// `staleness_line` names both — pinning collect-all on the scan-preamble
    /// path.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn staleness_line_agrees_with_is_fresh() {
        let repo = fixture_repo("verdict");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        // FRESH baseline: an empty pending set and a matching table shape.
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(
            is_fresh(&apg),
            "an empty pending set and a matching shape is fresh"
        );
        assert!(
            staleness_line(&apg, &git_state(&apg)).contains("→ FRESH"),
            "the baseline line must print FRESH"
        );
        assert_eq!(
            is_fresh(&apg),
            staleness_line(&apg, &git_state(&apg)).contains("→ FRESH")
        );
        // Recorded DIRTY tree, then its dirty content changes at the same sha.
        repo.write("scratch.txt", "one");
        with_session_closed(&apg, || {
            testutil::write_scan_meta(&apg, Some(&sha), false, "2026-09-07T00:00:00Z");
        });
        assert!(is_fresh(&apg));
        repo.write("scratch.txt", "two");
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(!is_fresh(&apg), "content digest changed at the same sha");
        assert!(line.contains("→ STALE"), "printed line: {line}");
        assert!(!line.contains("→ FRESH"), "printed line: {line}");
        assert_eq!(is_fresh(&apg), line.contains("→ FRESH"));
        testutil::remove(&repo);

        // A dirty durable row on an otherwise-fresh scanned worktree: the
        // authored digest does not project `updated`, so the mark is the only
        // cause of the verdict. Without the pending-state check the DB would
        // read fresh (Scan row, content key and authored digest all agree).
        let repo = fixture_repo("fresh-dirty-row");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload("fixture.mod", "/abs/store.go", &["Store"]),
        );
        repo.commit_all("scan fixture");
        // The scanned worktree is a real linked worktree on its own branch:
        // `seed_valid_model` writes through the project-context path, which
        // hard-requires the worktree's database, and its issuance resolves the
        // project through the main checkout's registry — the row `project
        // start` writes, which the raw git2 fixture never does. Seed the
        // minimal recorded state first (the phase-8 task-17/20 convention); the
        // scan below rebuilds the database from the tree.
        let wt = repo.start_project("fresh-dirty-row");
        register_fixture_project(&repo, "fresh-dirty-row");
        let apg = wt.join(apg::specs::LAYOUT);
        testutil::touch_db(&apg);
        testutil::write_scan_meta(
            &apg,
            Some(&open_worktree_sha(&wt)),
            true,
            "2026-09-07T00:00:00Z",
        );
        testutil::seed_valid_model(&apg, "fresh-dirty-row");
        testutil::scan_checkout(&wt).unwrap();
        assert!(is_fresh(&apg), "the scanned worktree starts fresh");
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.conn()
                .unwrap()
                .query(
                    "MATCH (n:Requirement {fqn: 'requirements.requirement.place-order'}) \
                     SET n.updated = 1",
                )
                .unwrap();
        });
        assert!(!is_fresh(&apg), "a dirty durable row must never read fresh");
        assert!(is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ STALE"), "printed line: {line}");
        assert_eq!(is_fresh(&apg), line.contains("→ FRESH"));
        testutil::remove(&repo);

        // A pending-removal ledger identity, with no other input flipped:
        // PendingRemoval is outside the authored-digest tables, so the ledger
        // entry alone is the cause (the Scan row and the tree digest still
        // agree).
        let repo = fixture_repo("fresh-ledger");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the ledger fixture starts fresh");
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.record_pending_removal("requirements.requirement.refund")
                .unwrap();
        });
        assert!(
            !is_fresh(&apg),
            "a pending-removal identity must never read fresh"
        );
        assert!(is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ STALE"), "printed line: {line}");
        assert_eq!(is_fresh(&apg), line.contains("→ FRESH"));
        testutil::remove(&repo);

        // An unrecognised table shape: an extra node table leaves the Scan row
        // and the authored digest in agreement, so only the shape comparison
        // can make the DB unfresh.
        let repo = fixture_repo("fresh-shape");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the shape fixture starts fresh");
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.conn()
                .unwrap()
                .query("CREATE NODE TABLE FreshnessProbeExtra(fqn STRING, PRIMARY KEY(fqn))")
                .unwrap();
        });
        assert!(
            !is_fresh(&apg),
            "a table shape this binary does not recognise must never read fresh"
        );
        assert!(is_stale(&apg));
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(line.contains("→ STALE"), "printed line: {line}");
        assert_eq!(is_fresh(&apg), line.contains("→ FRESH"));
        testutil::remove(&repo);

        // DUAL FLIP on an otherwise-fresh fixture: the recorded scan differs in
        // TWO inputs at once — a foreign content key AND a pending-removal
        // ledger entry (the recorded raw sha/clean are display-only and never a
        // verdict input). `freshness_differences` must collect BOTH in its
        // single result (never short-circuiting one away), and `staleness_line`
        // must print both.
        let repo = fixture_repo("fresh-dual-flip");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the dual-flip fixture starts fresh");
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.refresh_scan_row(Some(&sha), Some(true), Some("diverged-content-key"))
                .unwrap();
            db.record_pending_removal("requirements.requirement.refund")
                .unwrap();
        });
        let state = git_state(&apg);
        let differing = match freshness_differences(&apg, &state) {
            FreshnessSnapshot::Stale { differing, .. } => differing,
            FreshnessSnapshot::NotApplicable { .. } => {
                panic!("a fixture with a database and a HEAD sha is never not-applicable")
            }
            FreshnessSnapshot::Fresh { .. } => {
                panic!("two differing inputs must never read fresh")
            }
            FreshnessSnapshot::Contended { .. } => {
                panic!("a readable fixture must never read contended")
            }
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );
        assert_eq!(
            differing,
            vec!["pending state", "content key"],
            "collect-all must report BOTH differing inputs in its single result"
        );
        let line = staleness_line(&apg, &state);
        assert!(
            line.contains("differing: pending state, content key"),
            "printed line: {line}"
        );
        assert_eq!(is_fresh(&apg), line.contains("→ FRESH"));
        testutil::remove(&repo);
    }

    /// `refusal_message` names every differing freshness input: each arm starts
    /// from an otherwise-fresh fixture DB, flips exactly ONE input, and asserts
    /// the refusal reports that input's stable label — and only it — in the
    /// `differing:` list. A final arm flips TWO inputs at once and pins that the
    /// single refusal message names both. The two inputs that instead make
    /// `refusal_message` return `None` (no `db.lbug` at all, and no git HEAD
    /// sha) stay covered by `no_db_is_never_stale` and
    /// `non_git_repo_is_never_stale`. The recorded raw sha and cleanliness are
    /// display-only under content identity: a foreign recorded sha, or a
    /// recorded-dirty tree whose content key still matches, is FRESH (asserted
    /// below) rather than a differing input. The retired daemon's socket input
    /// has no per-invocation counterpart, so its arm asserts the replacement
    /// guarantee instead: a stray socket artifact is not a freshness input, and
    /// the read-only session's committed database facts decide the verdict.
    #[cfg(unix)]
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn refusal_message_names_each_differing_freshness_input() {
        // One flipped input ⇒ exactly that label in the refusal's `differing:`
        // list, and the verdict never reads fresh.
        let assert_names = |apg: &Path, label: &str| {
            let state = git_state(apg);
            let differing = match freshness_differences(apg, &state) {
                FreshnessSnapshot::Stale { differing, .. } => differing,
                FreshnessSnapshot::NotApplicable { .. } => {
                    panic!("a flipped input must never be not-applicable")
                }
                FreshnessSnapshot::Fresh { .. } => {
                    panic!("a differing input must never read fresh")
                }
                FreshnessSnapshot::Contended { .. } => {
                    panic!("a readable fixture must never read contended")
                }
            };
            assert!(
                !differing.is_empty(),
                "a stale verdict always names at least one differing input"
            );
            assert_eq!(
                differing,
                vec![label],
                "one flipped input must be the only difference"
            );
            let msg = refusal_message(apg).expect("a differing input must refuse");
            assert!(
                msg.contains(&format!("differing: {label})")),
                "the refusal must name `{label}`: {msg}"
            );
            assert!(msg.contains("run `apg scan` before mutating"), "{msg}");
        };

        // Per-invocation freshness: a leftover socket path from the retired
        // daemon is not a freshness input at all. The verdict comes from the
        // read-only session's **committed** database facts (here the `Scan` row,
        // the content key and the tree all agree), so the graph still reads
        // FRESH and no refusal is issued — the socket arm this replaces has no
        // per-invocation counterpart.
        let repo = fixture_repo("refuse-socket-artifact");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let socket = apg.join(specs::TRANS).join("session.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, b"retired daemon artifact").unwrap();
        assert!(
            is_fresh(&apg),
            "a stray socket artifact is not a freshness input: the committed facts decide"
        );
        assert!(
            refusal_message(&apg).is_none(),
            "a fresh committed state must never refuse"
        );
        testutil::remove(&repo);

        // `recorded scan`: a DB whose own `Scan` row records no scan.
        let repo = fixture_repo("refuse-norec");
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta_keyed(&apg, None, false, "2026-09-07T00:00:00Z", None);
        assert_names(&apg, "recorded scan");
        testutil::remove(&repo);

        // `pending state`: a pending-removal identity, with no other input
        // flipped. The ledger is outside the authored-digest tables, so the mark
        // is the only cause.
        let repo = fixture_repo("refuse-pending");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.record_pending_removal("requirements.requirement.refund")
            .unwrap();
        drop(db);
        assert_names(&apg, "pending state");
        testutil::remove(&repo);

        // `schema`: an extra node table this binary does not recognise (the
        // authored digest still agrees, so only the shape differs).
        let repo = fixture_repo("refuse-schema");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.conn()
            .unwrap()
            .query("CREATE NODE TABLE FreshnessRefusalProbe(fqn STRING, PRIMARY KEY(fqn))")
            .unwrap();
        drop(db);
        assert_names(&apg, "schema");
        testutil::remove(&repo);

        // `authored digest`: the DB carries an authored row the tree does not.
        // The insert leaves `updated` NULL, so the pending-state mark stays
        // clear and the digest alone differs.
        let repo = fixture_repo("refuse-authored");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.conn()
            .unwrap()
            .query(
                "CREATE (:Requirement {fqn: 'requirements.requirement.ghost', \
                 id: 'ghost', title: 'ghost', body: 'ghost', feature: ''})",
            )
            .unwrap();
        drop(db);
        assert_names(&apg, "authored digest");
        testutil::remove(&repo);

        // `content key`: the recorded content identity is a foreign key.
        let repo = fixture_repo("refuse-key");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.refresh_scan_row(Some(&sha), Some(true), Some("diverged-content-key"))
            .unwrap();
        drop(db);
        assert_names(&apg, "content key");
        testutil::remove(&repo);

        // `sha`: a foreign recorded HEAD sha is display-only under content
        // identity — with the current tree's content key beside it the graph
        // still reads FRESH. A commit that moves only the sha, not the
        // non-backlog content, is not a divergence.
        let repo = fixture_repo("refuse-sha");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let key = git_state(&apg).content_key;
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.refresh_scan_row(
            Some("0000000000000000000000000000000000000000"),
            Some(true),
            key.as_deref(),
        )
        .unwrap();
        drop(db);
        assert!(
            is_fresh(&apg),
            "a foreign sha with a matching content key is content-identical → fresh"
        );
        assert!(refusal_message(&apg).is_none());
        testutil::remove(&repo);

        // `cleanliness`: a clean tree recorded as dirty is likewise
        // display-only; the content key still matches, so the graph reads FRESH.
        let repo = fixture_repo("refuse-clean");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(refusal_message(&apg).is_none(), "the baseline is fresh");
        // The baseline refusal check lazily started the live session; close it
        // under the rebuild guard for the direct Scan-row write.
        with_session_closed(&apg, || {
            testutil::write_scan_meta(&apg, Some(&sha), false, "2026-09-07T00:00:00Z");
        });
        assert!(
            is_fresh(&apg),
            "a recorded-dirty tree whose content key matches is content-identical → fresh"
        );
        assert!(refusal_message(&apg).is_none());
        testutil::remove(&repo);

        // DUAL FLIP on an otherwise-fresh fixture: the recorded scan differs in
        // TWO inputs at once — a foreign content key AND a pending-removal
        // ledger entry — and the one refusal message names both in the same
        // `differing:` list.
        let repo = fixture_repo("refuse-dual");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(refusal_message(&apg).is_none(), "the baseline is fresh");
        with_session_closed(&apg, || {
            let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
            db.refresh_scan_row(Some(&sha), Some(true), Some("diverged-content-key"))
                .unwrap();
            db.record_pending_removal("requirements.requirement.refund")
                .unwrap();
        });
        let state = git_state(&apg);
        let differing = match freshness_differences(&apg, &state) {
            FreshnessSnapshot::Stale { differing, .. } => differing,
            FreshnessSnapshot::NotApplicable { .. } => {
                panic!("a fixture with a database and a HEAD sha is never not-applicable")
            }
            FreshnessSnapshot::Fresh { .. } => {
                panic!("two differing inputs must never read fresh")
            }
            FreshnessSnapshot::Contended { .. } => {
                panic!("a readable fixture must never read contended")
            }
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );
        assert_eq!(
            differing,
            vec!["pending state", "content key"],
            "collect-all must report BOTH differing inputs in its single result"
        );
        assert_eq!(
            refusal_message(&apg).unwrap(),
            format!(
                "graph is stale (recorded {sha}@true, current {sha}@true; \
                 differing: pending state, content key) — run `apg scan` before mutating"
            )
        );
        testutil::remove(&repo);
    }

    /// The stale refusal's `apg scan` remedy presumes a scan of the checkout
    /// can succeed: it is emitted only when the checkout's authored-ingest
    /// probe (`tree_authored_identity`) succeeds. When that probe errors (here
    /// a malformed `apg/layers` node file), the refusal omits the remedy while
    /// still naming every differing input — on the normal path beside the
    /// existing labels, and on the `recorded scan` short-circuit beside
    /// `recorded scan`. Contention wording (an unreadable database) is
    /// unchanged: the database and its cause are named, never a stale shape and
    /// never the scan remedy.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn refusal_message_names_apg_scan_only_where_a_scan_succeeds() {
        const REMEDY: &str = " — run `apg scan` before mutating";
        let stale_differing = |apg: &Path| -> Vec<&'static str> {
            match freshness_differences(apg, &git_state(apg)) {
                FreshnessSnapshot::Stale { differing, .. } => differing,
                other => panic!("expected a Stale verdict, got {other:?}"),
            }
        };

        // ---- probe succeeds: the stale refusal keeps the remedy ------------
        let repo = fixture_repo("refuse-scan-remedy-ok");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        repo.write("src/second.txt", "second\n");
        let current_sha = repo.commit_all("second");
        assert!(
            apg::splice::seed::tree_authored_identity(&apg).is_ok(),
            "the authored-ingest probe must succeed for the remedy arm"
        );
        assert_eq!(
            stale_differing(&apg),
            vec!["content key"],
            "only the content key differs"
        );
        assert_eq!(
            refusal_message(&apg).expect("a stale verdict must refuse"),
            format!(
                "graph is stale (recorded {sha}@true, current {current_sha}@true; \
                 differing: content key){REMEDY}"
            ),
            "a succeeding scan probe keeps the remedy"
        );
        testutil::remove(&repo);

        // ---- probe errors on the normal path: every differing input named,
        // no remedy. The malformed layers file is uncommitted and the scan row
        // is recorded against the dirty tree, so the content key still matches
        // while the probe's error leaves `authored digest` and `authored
        // ingest` differing.
        let repo = fixture_repo("refuse-scan-remedy-ingest");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        repo.write(
            "apg/layers/requirements/requirement/malformed.json",
            "{ not json\n",
        );
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), false, "2026-09-07T00:00:00Z");
        assert!(
            apg::splice::seed::tree_authored_identity(&apg).is_err(),
            "a malformed layers node file must fail the authored-ingest probe"
        );
        let differing = stale_differing(&apg);
        assert!(
            differing.contains(&"authored ingest"),
            "the failed probe must be named `authored ingest`: {differing:?}"
        );
        let msg = refusal_message(&apg).expect("a stale verdict must refuse");
        for label in &differing {
            assert!(
                msg.contains(*label),
                "the refusal must name `{label}`: {msg}"
            );
        }
        assert!(
            !msg.contains("apg scan"),
            "a failed authored-ingest probe must omit the scan remedy: {msg}"
        );
        assert!(
            msg.ends_with(&format!("differing: {})", differing.join(", "))),
            "the message ends after the differing labels: {msg}"
        );
        testutil::remove(&repo);

        // ---- recorded-scan short-circuit: malformed layers node file plus no
        // readable Scan row → differing is `recorded scan` + `authored ingest`,
        // and still no remedy.
        let repo = fixture_repo("refuse-scan-remedy-recorded");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        repo.write(
            "apg/layers/requirements/requirement/malformed.json",
            "{ not json\n",
        );
        testutil::touch_db(&apg);
        testutil::write_scan_meta_keyed(&apg, None, false, "2026-09-07T00:00:00Z", None);
        assert!(
            apg::splice::seed::tree_authored_identity(&apg).is_err(),
            "a malformed layers node file must fail the authored-ingest probe"
        );
        assert_eq!(
            stale_differing(&apg),
            vec!["recorded scan", "authored ingest"],
            "the recorded-scan short-circuit carries the probe failure beside `recorded scan`"
        );
        assert!(!git_state(&apg).clean, "the malformed file is uncommitted");
        let msg = refusal_message(&apg).expect("a stale verdict must refuse");
        assert_eq!(
            msg,
            format!(
                "graph is stale (recorded -@-, current {sha}@false; \
                 differing: recorded scan, authored ingest)"
            ),
            "the recorded-scan arm omits the remedy and names both inputs"
        );
        testutil::remove(&repo);

        // ---- contention wording unchanged: an unreadable database still names
        // the database and cause, never a stale shape and never the scan remedy.
        let repo = fixture_repo("refuse-scan-remedy-contended");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db_path = apg.join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for suffix in ["wal", "shm"] {
            let _ = std::fs::remove_file(format!("{}.{suffix}", db_path.display()));
        }
        let cause = match freshness_snapshot(&apg) {
            FreshnessSnapshot::Contended {
                waited,
                budget,
                cause,
                ..
            } => {
                assert!(
                    waited.is_zero() && budget.is_zero(),
                    "a corrupt database fails terminally on the first read"
                );
                cause
            }
            other => panic!("an unreadable database must read Contended, got {other:?}"),
        };
        let msg = refusal_message(&apg).expect("contended must refuse");
        assert_eq!(
            msg,
            format!("database `{}` is unreadable: {cause}", db_path.display()),
            "contention wording is unchanged and carries no scan remedy"
        );
        assert!(!msg.contains("apg scan"), "{msg}");
        testutil::remove(&repo);
    }

    /// `freshness_snapshot`, `is_stale` and `refusal_message` are one
    /// evaluation on real fixtures: `is_stale` is exactly the snapshot's
    /// `Stale` arm, a refusal is issued exactly when the verdict is stale, a
    /// stale verdict always names at least one differing input (and the
    /// message's list is exactly the snapshot's), and the N/A cases are never
    /// stale.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn stale_verdict_and_refusal_agree_on_one_snapshot() {
        // The agreement every arm pins: `is_stale` is exactly the snapshot's
        // `Stale` arm, and a refusal is issued exactly when it is stale.
        let assert_agrees = |apg: &Path, want_stale: bool| {
            assert_eq!(
                is_stale(apg),
                matches!(freshness_snapshot(apg), FreshnessSnapshot::Stale { .. }),
                "is_stale must be exactly the snapshot's Stale verdict"
            );
            assert_eq!(
                refusal_message(apg).is_some(),
                is_stale(apg),
                "a refusal is issued exactly when the verdict is stale"
            );
            assert_eq!(is_stale(apg), want_stale, "unexpected verdict");
        };
        // The `differing: <labels>)` text of a refusal — the labels the one
        // evaluation named.
        fn differing_text(msg: &str) -> &str {
            msg.split_once("differing: ")
                .expect("a refusal names its differing inputs")
                .1
                .split_once(") — run `apg scan` before mutating")
                .expect("the differing list precedes the guidance")
                .0
        }

        // FRESH: a DB whose scan row matches the clean HEAD.
        let repo = fixture_repo("snapshot-agree");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(matches!(
            freshness_snapshot(&apg),
            FreshnessSnapshot::Fresh { .. }
        ));
        assert!(refusal_message(&apg).is_none());
        assert_agrees(&apg, false);

        // STALE: a non-backlog commit changes the tracked content identity. The
        // stale verdict must name the `content key` input, and the refusal
        // renders exactly that same list — the verdict and the reasons are one
        // evaluation's.
        repo.write("src/second.txt", "second\n");
        let sha1 = repo.commit_all("second");
        assert_ne!(sha, sha1);
        let FreshnessSnapshot::Stale { differing, .. } = freshness_snapshot(&apg) else {
            panic!("a non-backlog commit must make the snapshot stale");
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );
        assert!(
            differing.contains(&"content key"),
            "the non-backlog commit must be named as a differing `content key`: {differing:?}"
        );
        assert_agrees(&apg, true);
        let msg = refusal_message(&apg).expect("a stale verdict must refuse");
        assert_eq!(
            differing_text(&msg),
            differing.join(", "),
            "the refusal must name exactly the snapshot's differing inputs: {msg}"
        );
        testutil::remove(&repo);

        // N/A (no DB): nothing can be stale without a recorded scan.
        let repo = fixture_repo("snapshot-agree-nodb");
        let apg = repo.apg_root();
        assert!(matches!(
            freshness_snapshot(&apg),
            FreshnessSnapshot::NotApplicable { .. }
        ));
        assert!(refusal_message(&apg).is_none());
        assert_agrees(&apg, false);
        testutil::remove(&repo);

        // N/A (not a git repo): a real schema DB recording a non-git scan.
        let dir = std::env::temp_dir().join(format!("apg-snapshot-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let apg = dir.join("apg");
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, None, false, "2026-09-07T00:00:00Z");
        assert!(matches!(
            freshness_snapshot(&apg),
            FreshnessSnapshot::NotApplicable { .. }
        ));
        assert!(refusal_message(&apg).is_none());
        assert_agrees(&apg, false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `staleness_line` names every differing freshness input the predicate
    /// reports, and its FRESH line stays bare. Each arm starts from an
    /// otherwise-fresh fixture DB, flips exactly ONE input, and asserts the
    /// printed line's `differing:` list is the SAME list
    /// [`freshness_differences`] returns; a dual-flip arm pins that two differing
    /// inputs are named together. The `database` and `git sha` inputs never reach
    /// the STALE arm (`staleness_line` prints `no scan yet` / `N/A` instead) and
    /// stay covered by `no_db_is_never_stale` and `non_git_repo_is_never_stale`.
    /// The recorded raw sha and cleanliness are display-only under content
    /// identity: a foreign recorded sha, or a recorded-dirty tree whose content
    /// key still matches, prints the bare FRESH line (asserted below). The
    /// retired daemon's socket input has no per-invocation counterpart, so its
    /// arm pins the replacement guarantee: a stray socket artifact adds no
    /// differing label, because the committed database facts decide.
    #[cfg(unix)]
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn staleness_line_names_each_differing_freshness_input() {
        // The printed STALE line's `differing:` list is exactly the predicate's
        // list: the same inputs, in the same order, joined by `, `.
        let assert_line_names = |apg: &Path, labels: &[&'static str]| {
            let state = git_state(apg);
            let differing = match freshness_differences(apg, &state) {
                FreshnessSnapshot::Stale { differing, .. } => differing,
                FreshnessSnapshot::NotApplicable { .. } => {
                    panic!("a flipped input must never be not-applicable")
                }
                FreshnessSnapshot::Fresh { .. } => {
                    panic!("a differing input must never read fresh")
                }
                FreshnessSnapshot::Contended { .. } => {
                    panic!("a readable fixture must never read contended")
                }
            };
            assert!(
                !differing.is_empty(),
                "a stale verdict always names at least one differing input"
            );
            assert_eq!(
                differing,
                labels.to_vec(),
                "the predicate must report exactly the flipped inputs"
            );
            let line = staleness_line(apg, &state);
            assert!(
                line.contains(&format!("→ STALE (differing: {})", labels.join(", "))),
                "the printed STALE line must name the same inputs the predicate reports: {line}"
            );
            assert!(
                !line.contains("→ FRESH"),
                "a line naming a differing input must never read FRESH: {line}"
            );
        };

        // FRESH stays bare: the byte-identical pre-collect-all line, no
        // parenthetical.
        let repo = fixture_repo("stale-line-fresh");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert_eq!(
            staleness_line(&apg, &git_state(&apg)),
            format!("Git state: recorded {sha}@true vs current {sha}@true → FRESH"),
            "FRESH must stay bare (no differing parenthetical)"
        );
        testutil::remove(&repo);

        // Per-invocation freshness: a leftover socket path from the retired
        // daemon adds no differing label — the committed database facts decide,
        // so the printed line stays the bare FRESH line (no parenthetical).
        let repo = fixture_repo("stale-line-socket-artifact");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let socket = apg.join(specs::TRANS).join("session.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, b"retired daemon artifact").unwrap();
        assert_eq!(
            staleness_line(&apg, &git_state(&apg)),
            format!("Git state: recorded {sha}@true vs current {sha}@true → FRESH"),
            "a stray socket artifact must not add a differing label"
        );
        testutil::remove(&repo);

        // `recorded scan`: a DB whose own `Scan` row records no scan (printed
        // with a `-@-` recorded side).
        let repo = fixture_repo("stale-line-norec");
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta_keyed(&apg, None, false, "2026-09-07T00:00:00Z", None);
        assert_line_names(&apg, &["recorded scan"]);
        testutil::remove(&repo);

        // `pending state`: a pending-removal identity, with no other input
        // flipped. The ledger is outside the authored-digest tables, so the mark
        // is the only cause.
        let repo = fixture_repo("stale-line-pending");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.record_pending_removal("requirements.requirement.refund")
            .unwrap();
        drop(db);
        assert_line_names(&apg, &["pending state"]);
        testutil::remove(&repo);

        // `schema`: an extra node table this binary does not recognise (the
        // authored digest still agrees, so only the shape differs).
        let repo = fixture_repo("stale-line-schema");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.conn()
            .unwrap()
            .query("CREATE NODE TABLE StalenessLineProbe(fqn STRING, PRIMARY KEY(fqn))")
            .unwrap();
        drop(db);
        assert_line_names(&apg, &["schema"]);
        testutil::remove(&repo);

        // `authored digest`: the DB carries an authored row the tree does not.
        // The insert leaves `updated` NULL, so pending state stays clear and the
        // digest alone differs.
        let repo = fixture_repo("stale-line-authored");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.conn()
            .unwrap()
            .query(
                "CREATE (:Requirement {fqn: 'requirements.requirement.ghost', \
                 id: 'ghost', title: 'ghost', body: 'ghost', feature: ''})",
            )
            .unwrap();
        drop(db);
        assert_line_names(&apg, &["authored digest"]);
        testutil::remove(&repo);

        // `content key`: the recorded content identity is a foreign key.
        let repo = fixture_repo("stale-line-key");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.refresh_scan_row(Some(&sha), Some(true), Some("diverged-content-key"))
            .unwrap();
        drop(db);
        assert_line_names(&apg, &["content key"]);
        testutil::remove(&repo);

        // `sha`: a foreign recorded HEAD sha is display-only under content
        // identity — with the current tree's content key beside it the line
        // stays the bare FRESH line.
        let repo = fixture_repo("stale-line-sha");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let key = git_state(&apg).content_key;
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.refresh_scan_row(
            Some("0000000000000000000000000000000000000000"),
            Some(true),
            key.as_deref(),
        )
        .unwrap();
        drop(db);
        assert!(is_fresh(&apg), "a foreign sha with a matching key is fresh");
        assert!(
            staleness_line(&apg, &git_state(&apg)).ends_with("→ FRESH"),
            "a foreign sha with a matching key prints FRESH"
        );
        testutil::remove(&repo);

        // `cleanliness`: a clean tree recorded as dirty is likewise
        // display-only; the content key matches, so the line stays FRESH.
        let repo = fixture_repo("stale-line-clean");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        testutil::write_scan_meta(&apg, Some(&sha), false, "2026-09-07T00:00:00Z");
        assert!(
            is_fresh(&apg),
            "a recorded-dirty tree with a matching key is fresh"
        );
        assert!(
            staleness_line(&apg, &git_state(&apg)).ends_with("→ FRESH"),
            "a recorded-dirty tree with a matching key prints FRESH"
        );
        testutil::remove(&repo);

        // DUAL FLIP: a foreign content key AND a pending-removal ledger entry
        // differ at once, so the printed line names both in the predicate's
        // order.
        let repo = fixture_repo("stale-line-dual");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        let db = apg::artifacts::ArtifactDb::open(&apg).unwrap();
        db.refresh_scan_row(Some(&sha), Some(true), Some("diverged-content-key"))
            .unwrap();
        db.record_pending_removal("requirements.requirement.refund")
            .unwrap();
        drop(db);
        assert_line_names(&apg, &["pending state", "content key"]);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Identity (R7): worktree vs main, default branch, the layout invariant
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn identity_in_main_checkout() {
        let repo = fixture_repo("ident-main");
        let apg = repo.apg_root();
        let id = repo_identity(&apg).unwrap();
        assert_eq!(id.main_root, id.checkout_root);
        assert!(!id.is_worktree);
        assert_eq!(id.branch.as_deref(), Some("main"));
        assert_eq!(id.default_branch.as_deref(), Some("main"));
        assert_eq!(id.head_sha.as_deref(), Some(repo.head_sha().as_str()));
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn identity_in_project_worktree() {
        let repo = fixture_repo("ident-wt");
        let wt = repo.start_project("foo");
        let apg = wt.join(specs::LAYOUT);
        let id = repo_identity(&apg).unwrap();
        assert_eq!(
            id.checkout_root,
            repo.project_worktree_dir("foo").canonicalize().unwrap()
        );
        assert_eq!(id.main_root, repo.root.canonicalize().unwrap());
        assert!(id.is_worktree);
        assert_eq!(id.branch.as_deref(), Some("foo"));
        // The DEFAULT branch is the repo's default (origin/HEAD when present,
        // else the main checkout's symbolic HEAD) — never the worktree's
        // branch. The fixture has no origin, so the fallback applies: main.
        assert_eq!(id.default_branch.as_deref(), Some("main"));
        assert!(id.head_sha.is_some());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn identity_divergence_errors_when_layout_outside_checkout() {
        // An apg/ layout that git does not contain: the invariant errors.
        let dir = std::env::temp_dir().join(format!("apg-divergence-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = fixture_repo("divergence");
        let outside = dir.join("apg");
        std::fs::create_dir_all(outside.join(specs::TRANS)).unwrap();
        let err = repo_identity(&outside).unwrap_err();
        assert!(
            format!("{err:#}").contains("divergence"),
            "divergence message: {err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Membership (R3/R4)
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn membership_passes_in_project_worktree_on_project_branch() {
        let repo = fixture_repo("member-ok");
        repo.start_project("foo");
        let apg = repo.project_apg_root("foo");
        require_membership(&apg, "foo").unwrap();
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn membership_refuses_on_default_branch_naming_branch_half() {
        let repo = fixture_repo("member-main");
        let apg = repo.apg_root();
        let err = require_membership(&apg, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("half 1 (branch)"), "{msg}");
        assert!(msg.contains("branch `main`"), "{msg}");
        assert!(msg.contains("default branch"), "{msg}");
        assert!(msg.contains("apg project start foo"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn membership_refuses_wrong_project_from_another_worktree() {
        let repo = fixture_repo("member-wrong");
        repo.start_project("foo");
        repo.start_project("bar");
        let apg_bar = repo.project_apg_root("bar");
        let err = require_membership(&apg_bar, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("half 1 (branch)"), "{msg}");
        assert!(msg.contains("branch `bar`"), "{msg}");
        assert!(msg.contains("branch `foo`"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn bootstrap_branch_in_main_checkout_is_a_project_context() {
        // R20 bootstrap carve-out: a project branch that IS the main
        // checkout's HEAD (branch-without-worktree — git cannot host the
        // branch anywhere else) is a valid mutation context. The default
        // branch is not — and the default is resolved from origin/HEAD, so it
        // stays `main` even while the main checkout holds the project branch.
        let repo = fixture_repo("member-bootstrap");
        let main_repo = git2_repo(&repo);
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        // origin/HEAD → main (like a real remote-backed repo).
        main_repo
            .reference("refs/remotes/origin/main", head.id(), true, "origin main")
            .unwrap();
        main_repo
            .reference_symbolic(
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
                true,
                "origin head",
            )
            .unwrap();
        // The main checkout switches to the project branch (bootstrap state).
        main_repo.branch("apg-feature", &head, false).unwrap();
        main_repo.set_head("refs/heads/apg-feature").unwrap();
        assert_eq!(
            repo_identity(&repo.apg_root())
                .unwrap()
                .default_branch
                .as_deref(),
            Some("main")
        );
        // The bootstrap project context passes membership...
        require_membership(&repo.apg_root(), "apg-feature").unwrap();
        // ...and the default branch itself never does, even under its own name.
        main_repo.set_head("refs/heads/main").unwrap();
        let err = require_membership(&repo.apg_root(), "main").unwrap_err();
        assert!(
            format!("{err:#}").contains("default branch is never a mutation place"),
            "{err:#}"
        );
        // Back on main, the project branch refuses via the branch half.
        let err = require_membership(&repo.apg_root(), "apg-feature").unwrap_err();
        assert!(format!("{err:#}").contains("half 1 (branch)"), "{err:#}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn universal_context_refuses_outside_any_project() {
        let repo = fixture_repo("member-universal");
        // Main checkout on main: no project context.
        let err = require_project_context(&repo.apg_root()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("refused"), "{msg}");
        assert!(msg.contains("default branch"), "{msg}");
        // Inside a project worktree: universal mutations are fine.
        repo.start_project("foo");
        require_project_context(&repo.project_apg_root("foo")).unwrap();
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn non_git_dir_refuses_membership_with_git_guidance() {
        let dir = std::env::temp_dir().join(format!("apg-nongit-m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("apg").join(specs::TRANS)).unwrap();
        let err = require_membership(&dir.join("apg"), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not inside a git repository"), "{msg}");
        assert!(msg.contains("apg init"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The project-context wording: every refusal states the
    /// current branch (or that the checkout holds none) and carries exactly one
    /// `Fix:` line naming `apg project start` and the move into the worktree.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn project_context_refusal_names_branch_or_absence_with_one_fix() {
        let assert_fix = |msg: &str| {
            assert_eq!(msg.matches("Fix:").count(), 1, "one Fix line: {msg}");
            assert!(msg.starts_with("mutation refused — "), "{msg}");
            assert!(msg.contains("apg project start"), "{msg}");
            assert!(msg.contains("work inside its worktree"), "{msg}");
        };

        // Detached HEAD: the checkout holds no branch.
        let repo = fixture_repo("ctx-detached");
        let git = git2_repo(&repo);
        let oid = git.head().unwrap().peel_to_commit().unwrap().id();
        git.set_head_detached(oid).unwrap();
        let msg = format!(
            "{:#}",
            require_project_context(&repo.apg_root()).unwrap_err()
        );
        assert!(msg.contains("holds no branch"), "{msg}");
        assert!(!msg.contains("branch `"), "{msg}");
        assert_fix(&msg);
        testutil::remove(&repo);

        // The main checkout: names `main` and the default-branch rule.
        let repo = fixture_repo("ctx-main");
        let msg = format!(
            "{:#}",
            require_project_context(&repo.apg_root()).unwrap_err()
        );
        assert!(msg.contains("branch `main`"), "{msg}");
        assert!(msg.contains("the repo's default branch"), "{msg}");
        assert!(
            msg.contains("default branch is never a mutation place"),
            "{msg}"
        );
        assert_fix(&msg);
        testutil::remove(&repo);

        // Not a git repository: the checkout holds no branch either.
        let dir = std::env::temp_dir().join(format!("apg-ctx-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("apg").join(specs::TRANS)).unwrap();
        let msg = format!(
            "{:#}",
            require_project_context(&dir.join("apg")).unwrap_err()
        );
        assert!(msg.contains("holds no branch"), "{msg}");
        assert!(msg.contains("not inside a git repository"), "{msg}");
        assert!(msg.contains("git init"), "{msg}");
        assert!(msg.contains("apg init"), "{msg}");
        assert_fix(&msg);
        let _ = std::fs::remove_dir_all(&dir);
    }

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
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/process); run via cargo test-e2e"]
    fn auto_commit_is_a_noop_when_content_matches_head() {
        let repo = fixture_repo("autocommit-noop");
        repo.start_project("foo");
        let wt = repo.project_worktree_dir("foo");
        let path = wt.join("apg/specs/foo.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x\n").unwrap();
        // Commit the file on the worktree's branch (git2 — the same mechanics
        // auto_commit uses), so HEAD already carries this content.
        wt_commit(&wt, &["apg/specs/foo.jsonl"], "seed");
        assert_eq!(auto_commit(&wt.join("apg"), &path).unwrap(), None);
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
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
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
            apg::splice::seed::query_rows(&conn, "MATCH (f:File) RETURN f.fqn").unwrap();
        let files: Vec<String> = rows.iter().map(|r| apg::splice::seed::cell(r, 0)).collect();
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
    //     row / a blank row;
    //   * `diverged_authored_rows_are_not_fast_pathed` (tests/splice_e2e.rs) —
    //     the DB↔tree authored-digest arm.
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
    /// rows are involved, so the authored-digest arm stays with
    /// `diverged_authored_rows_are_not_fast_pathed`.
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

    /// A database made unreadable is **named contention** — the database path,
    /// and the waited/budget pair only when the read actually retried — never a
    /// stale verdict naming a differing input, while a genuine difference in a
    /// separate fixture still reads `Stale` and names its labels. The two
    /// fixtures keep the contention split from swallowing the genuine-difference
    /// arm. The corrupt-DB arm fails terminally on the first read, so its
    /// refusal names only the database and the underlying cause — no
    /// waited/budget pair and no contention wording.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git/db.lbug); run via cargo test-e2e"]
    fn contended_database_is_named_contention_never_stale() {
        // ---- Contended arm: db.lbug is present but unreadable -------------
        let repo = fixture_repo("freshness-contended");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");

        // Keep the file in place (its absence is the `"database"` N/A arm) and
        // overwrite it with bytes no engine can parse: the session-backed
        // freshness read's first query fails terminally (no transient lock/busy
        // error, so no retry), so this is contention, never a missing DB. Any
        // WAL/shm sidecar the fixture's last write left is dropped so the
        // corrupt main file is all the open can see.
        let db_path = apg.join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for suffix in ["wal", "shm"] {
            let _ = std::fs::remove_file(format!("{}.{suffix}", db_path.display()));
        }

        let (waited, budget, cause) = match freshness_snapshot(&apg) {
            FreshnessSnapshot::Contended {
                database,
                waited,
                budget,
                cause,
                ..
            } => {
                assert_eq!(
                    database, db_path,
                    "the contention snapshot must name the database it could not read"
                );
                (waited, budget, cause)
            }
            other => panic!("an unreadable database must read Contended, got {other:?}"),
        };
        assert_eq!(
            waited,
            std::time::Duration::ZERO,
            "a corrupt database fails terminally on the first session read (no retry)"
        );
        assert_eq!(
            budget, FRESHNESS_READ_BUDGET,
            "the session-backed freshness probe reports its 500ms retry budget even on a terminal first read"
        );
        assert!(
            !cause.is_empty(),
            "the snapshot must carry the underlying read failure"
        );
        assert!(
            !is_stale(&apg),
            "contention is never stale — an unreadable database names no differing input"
        );

        let db_display = db_path.display().to_string();
        let msg = refusal_message(&apg).expect("contended must refuse, not pass as fresh");
        assert!(
            msg.contains(&db_display),
            "the contention refusal must name the database path: {msg}"
        );
        assert!(
            msg.contains("unreadable"),
            "the contention refusal must say unreadable: {msg}"
        );
        assert!(
            msg.contains(&cause),
            "the refusal must name the underlying cause: {msg}"
        );
        for forbidden in ["waited", "budget", "contention", "another process"] {
            assert!(
                !msg.to_lowercase().contains(forbidden),
                "a terminal first read must not claim `{forbidden}`: {msg}"
            );
        }
        assert!(
            !msg.contains("graph is stale"),
            "contention must never read as a stale verdict: {msg}"
        );
        assert!(
            !msg.contains("run `apg scan` before mutating"),
            "a scan is not the contention fix: {msg}"
        );

        let line = staleness_line(&apg, &git_state(&apg));
        assert!(
            line.contains(&db_display),
            "the terminal line must name the database path: {line}"
        );
        assert!(
            line.contains("unreadable"),
            "the terminal line must say the database is unreadable: {line}"
        );
        assert!(
            line.contains(&cause),
            "the terminal line must name the underlying cause: {line}"
        );
        for forbidden in ["CONTENDED", "waited", "budget"] {
            assert!(
                !line.contains(forbidden),
                "a terminal first read must not claim `{forbidden}`: {line}"
            );
        }
        assert!(
            !line.contains("STALE"),
            "the terminal line must never print STALE: {line}"
        );
        testutil::remove(&repo);

        // ---- Genuine-difference arm: a non-backlog commit after the scan row -
        let repo = fixture_repo("freshness-contended-diff");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        repo.write("src/second.txt", "second\n");
        repo.commit_all("second");

        let differing = match freshness_snapshot(&apg) {
            FreshnessSnapshot::Stale { differing, .. } => differing,
            other => {
                panic!("a readable database with a differing input must read Stale, got {other:?}")
            }
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );

        let msg = refusal_message(&apg).expect("a stale verdict must refuse");
        assert!(
            msg.contains("graph is stale"),
            "a genuine difference must read stale: {msg}"
        );
        for label in &differing {
            assert!(
                msg.contains(*label),
                "the refusal message must name `{label}`: {msg}"
            );
        }
        let line = staleness_line(&apg, &git_state(&apg));
        assert!(
            line.contains("→ STALE (differing: "),
            "a genuine difference must print the stale line: {line}"
        );
        assert!(
            !line.contains("CONTENDED"),
            "a genuine difference is never contention: {line}"
        );
        for label in &differing {
            assert!(
                line.contains(*label),
                "the staleness line must name `{label}`: {line}"
            );
        }
        testutil::remove(&repo);
    }

    /// The presence probe's absent arm: a missing `db.lbug` is `NotFound`, so it
    /// is the `"database"` NotApplicable precondition — never a read failure —
    /// and both the collect-all snapshot and the scan preamble report it as an
    /// absent scan, not contention. `is_fresh` is false (nothing to reuse) while
    /// `is_stale` is false (the gate is N/A), the discriminator that this is the
    /// absence arm and not the fail-closed error arm.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs); run via cargo test-e2e"]
    fn presence_probe_absent_is_the_database_precondition() {
        let repo = fixture_repo("freshness-presence-absent");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        let state = git_state(&apg);

        match freshness_differences(&apg, &state) {
            FreshnessSnapshot::NotApplicable { differing, .. } => assert_eq!(
                differing,
                vec!["database"],
                "a missing db.lbug is the single `database` precondition, not a read failure"
            ),
            other => panic!("a missing db.lbug must read NotApplicable, got {other:?}"),
        }

        let line = staleness_line(&apg, &state);
        assert!(
            line.contains("no scan yet"),
            "an absent database reads as no scan yet: {line}"
        );
        assert!(
            line.contains(&format!("current {sha}@true")),
            "the absence line still names the current state: {line}"
        );
        assert!(
            !line.contains("CONTENDED"),
            "an absent database is not contention: {line}"
        );

        assert!(!is_fresh(&apg), "no db.lbug → not fresh (nothing to reuse)");
        assert!(
            !is_stale(&apg),
            "the gate is N/A without a db.lbug (is_stale != !is_fresh)"
        );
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

    /// The freshness read runs over the worktree's **live session**, which holds
    /// the database's read-write handle. A read-only reader held beside that
    /// writer (the engine admits the concurrent read) must not turn the
    /// session-backed freshness read into a contended or stale refusal: an
    /// agreeing scan still reads `Fresh` and the refusal projection is `None`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/db.lbug); run via cargo test-e2e"]
    fn locked_database_read_stays_fresh_beside_a_held_writer() {
        let repo = fixture_repo("fresh-held-writer");
        let sha = repo.head_sha();
        let apg = repo.apg_root();
        testutil::touch_db(&apg);
        testutil::write_scan_meta(&apg, Some(&sha), true, "2026-09-07T00:00:00Z");
        assert!(is_fresh(&apg), "the agreeing scan starts fresh");

        // `is_fresh` lazily started the live session holding db.lbug
        // read-write; hold a read-only reader beside that writer for the whole
        // evaluation.
        let reader = apg::artifacts::ArtifactDb::open_read_only(&apg)
            .expect("hold a read-only fixture database beside the live session");

        match freshness_snapshot(&apg) {
            FreshnessSnapshot::Fresh { .. } => {}
            other => panic!(
                "a held reader beside the session's writer must not make the freshness read contended or stale: {other:?}"
            ),
        }
        assert!(
            refusal_message(&apg).is_none(),
            "a held reader beside the session's writer must produce no refusal claim"
        );

        drop(reader);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // Lock-order refusal out of the freshness gather (phase-05 task-73)
    // ------------------------------------------------------------------

    /// With `specs.lock` held in this process and no live session, a
    /// session-backed freshness probe (the `Scan` row read) refuses on lock
    /// order: the fallible gather returns the distinguished
    /// `LockOrderRefusal` as its outermost error (not wrapped, not retried as
    /// contention), while the infallible wrapper renders the same refusal as
    /// `Contended` — never `Stale`, waited zero, the refusal text as the cause.
    /// A corrupt database with no `specs.lock` held stays the ordinary
    /// terminal `Contended` (`Ok`, waited zero, a non-empty cause) rather than
    /// a refusal. Finally, on a scratch apg root with no `db.lbug` (the ensure
    /// ping is skipped), `with_session_before_spec_lock` re-runs its fenced
    /// body once on a direct refusal: the closure runs twice, holding the
    /// re-taken `specs.lock` each time (so the guard was dropped and the lock
    /// re-taken between the runs), and the helper returns the second run's
    /// `Ok(())`.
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

        match freshness_differences_with(&apg, &state) {
            FreshnessSnapshot::Contended {
                database,
                waited,
                budget,
                cause,
                ..
            } => {
                assert_eq!(
                    database,
                    apg.join(specs::TRANS).join("db.lbug"),
                    "the contention snapshot names the database the probe targeted"
                );
                assert_eq!(
                    waited,
                    std::time::Duration::ZERO,
                    "a refusal is never retried, so the snapshot waited zero"
                );
                assert_eq!(
                    budget,
                    std::time::Duration::ZERO,
                    "a refusal renders with zero budget"
                );
                assert_eq!(
                    cause,
                    apg::session::LockOrderRefusal::new(&apg).to_string(),
                    "the contention cause names the lock-order refusal"
                );
            }
            other => panic!(
                "a lock-order refusal read through the infallible wrapper must be Contended, never Stale: {other:?}"
            ),
        }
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
        let mut attempts = 0;
        let snapshot = loop {
            attempts += 1;
            match freshness_differences_with_result(&apg, &state) {
                Ok(snapshot) => break snapshot,
                // The process-wide specs.lock probe is not per-worktree, so a
                // sibling test's momentary in-process lock reads as a refusal
                // here; wait it out and retry.
                Err(err)
                    if err
                        .downcast_ref::<apg::session::LockOrderRefusal>()
                        .is_some()
                        && attempts < 1000 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!(
                    "a corrupt database with specs.lock free must be an ordinary Contended, not a refusal: {err:#}"
                ),
            }
        };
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
        let mut attempts = 0;
        loop {
            attempts += 1;
            let mut calls = 0;
            let mut lock_held_during_run = Vec::new();
            let result: anyhow::Result<()> =
                apg::session::with_session_before_spec_lock(&apg_root, || {
                    calls += 1;
                    lock_held_during_run.push(apg::artifacts::db::spec_lock_held());
                    if calls == 1 {
                        Err(anyhow::Error::new(apg::session::LockOrderRefusal::new(
                            &apg_root,
                        )))
                    } else {
                        Ok(())
                    }
                });
            match result {
                Ok(()) => {
                    assert_eq!(
                        calls, 2,
                        "a direct LockOrderRefusal re-runs the fenced body once"
                    );
                    assert_eq!(
                        lock_held_during_run,
                        vec![true, true],
                        "specs.lock is held on both runs: the guard was dropped and re-taken between them"
                    );
                    break;
                }
                // A sibling test's momentary in-process specs.lock reads on the
                // process-wide probe and defers the retry to the outer holder's
                // return; start this scenario again while it clears.
                Err(err)
                    if calls == 1
                        && err
                            .downcast_ref::<apg::session::LockOrderRefusal>()
                            .is_some()
                        && attempts < 1000 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!(
                    "with_session_before_spec_lock must re-run the fenced body on a direct LockOrderRefusal and return Ok(()): {err:#}"
                ),
            }
        }
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // One status collection threads the delta (phase-05 task-8)
    // ------------------------------------------------------------------

    /// One captured [`StatusCollection`] threads the delta: on a fixed
    /// full-state fixture (a committed rename beside a worktree addition, a
    /// worktree deletion of a tracked file and a worktree modification) the
    /// delta computed through the collection-fed entry equals the standalone
    /// [`apg::delta::compute`] — and both equal a hard-coded golden [`Delta`]
    /// pinning today's added/removed/modified/renamed output. The
    /// collection-fed entry takes the `&StatusCollection` itself (no
    /// `StatusSource` argument); the closing arm proves it consumes that
    /// captured state rather than re-walking status — after the tree gains
    /// ANOTHER untracked file the already-captured collection still yields the
    /// golden delta, while a fresh standalone capture sees the new addition.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn one_status_collection_threads_a_delta_equal_to_the_standalone_golden() {
        use apg::delta::{Delta, compute, compute_with_status};
        use std::collections::BTreeSet;

        let repo = fixture_repo("delta-one-collection");
        let git = git2_repo(&repo);

        // Fixed full-state base: one file to modify, one to delete in the
        // worktree, one to rename in a commit.
        repo.write("base/keep.txt", "keep\n");
        repo.write("base/remove.txt", "remove\n");
        repo.write("base/rename-old.txt", "rename me\n");
        let base = repo.commit_all("base files");

        // A COMMITTED rename, detected on the diff half (status rename
        // detection stays off): identical bytes at the new path.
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

        // The collection-fed delta and the standalone one-collection reference.
        let threaded = compute_with_status(&repo.root, &base, &collection)
            .expect("the collection-fed delta must compute");
        let standalone = compute(&repo.root, &base).expect("the standalone delta must compute");
        assert_eq!(
            threaded, standalone,
            "the collection-threaded delta must equal the standalone capture"
        );

        // The hard-coded golden Delta for this fixed fixture: today's output,
        // working-tree-wins normalization included.
        let golden = Delta {
            added: BTreeSet::from(["added.txt".to_string()]),
            modified: BTreeSet::from(["base/keep.txt".to_string()]),
            removed: BTreeSet::from(["base/remove.txt".to_string()]),
            renamed: vec![(
                "base/rename-old.txt".to_string(),
                "base/rename-new.txt".to_string(),
            )],
        };
        assert_eq!(
            threaded, golden,
            "the threaded delta must match the hard-coded golden Delta"
        );
        assert_eq!(
            standalone, golden,
            "the standalone delta must match the same hard-coded golden Delta"
        );

        // No second status walk: a later untracked file is invisible to the
        // already-captured collection (compute_with_status has no source to
        // capture from), while a fresh standalone capture sees it.
        repo.write("late.txt", "late\n");
        let threaded_stale = compute_with_status(&repo.root, &base, &collection)
            .expect("the stale collection still computes");
        assert_eq!(
            threaded_stale, golden,
            "the collection-fed entry consumes the passed collection, never a fresh walk"
        );
        let fresh = compute(&repo.root, &base).expect("a fresh standalone delta computes");
        assert!(
            fresh.added.contains("late.txt"),
            "a fresh standalone capture must see the later untracked file: {fresh:?}"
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
        let source = Path::new(env!("CARGO_MANIFEST_DIR"));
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
