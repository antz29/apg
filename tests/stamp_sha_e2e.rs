//! e2e tier -- real I/O: every test here builds a scratch git repo under the
//! temp dir and captures its real status walk through libgit2. Each is
//! `#[ignore]`d, so a plain `cargo test` never runs one; the only entry point is
//! the named guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
//!
//! The fixtures below are non-`#[test]` helpers and live at file scope, outside
//! the `e2e` tier, as the layout requires.

mod common;

use apg::artifacts::stamp::identity::{ContentSource, WorktreeContent};
use apg::artifacts::stamp::relevant_set::{
    StampName, node_content_bytes, node_entry_for_path, stamp_sha,
};
use apg::artifacts::stamp::sha::{ResolvedEntry, content_sha};
use apg::git::{RepoStatusSource, StatusCollection, StatusSource};
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo, git2_repo};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The scan's one status capture over a fixture checkout — the `status` half of
/// every [`WorktreeContent`] the tests below build.
fn capture(repo: &git2::Repository) -> StatusCollection {
    RepoStatusSource::scan(repo)
        .capture()
        .expect("the fixture's one status walk must succeed")
}

/// `path`'s working-tree half as the resolved entry a stamp folds.
fn work_entry(content: &WorktreeContent<'_>, path: &str) -> ResolvedEntry {
    ResolvedEntry {
        path: path.to_string(),
        bytes: content
            .working_tree_bytes(path)
            .expect("working_tree_bytes must succeed")
            .unwrap_or_else(|| panic!("`{path}` must have working-tree bytes")),
    }
}

/// Seeds `project`'s real project context — the linked worktree at
/// `<main>/apg/.worktrees/<project>` on branch `<project>` plus its registry row
/// — and returns that worktree's `apg` layout root. The plan store is
/// per-worktree, and `store::save_store` resolves the named project through the
/// registry before its write, so the fixture needs both halves before it can
/// seed a plan.
fn plan_project(repo: &Repo, project: &str) -> PathBuf {
    repo.start_project(project);
    let registry = apg::registry::Registry::open(&apg::registry::registry_path(&repo.root))
        .expect("open the fixture project registry");
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).expect("register the fixture project");
    repo.project_apg_root(project)
}

/// Writes `records` as the project's real split plan store through the store's
/// own writer — `plan_cmd::store::save_store` — so the fixture's buckets are
/// `phase-<n>.jsonl`, `tasks-<n>.jsonl`, `planned.jsonl` and `progress.jsonl`
/// by exactly the bucketing the plan verbs use, never a hand-built layout.
fn write_plan_store(apg_root: &Path, project: &str, records: &[Record]) {
    apg::plan_cmd::store::save_store(apg_root, project, records)
        .expect("the fixture plan store saves");
}

/// The fixture plan store's records: two phases and three phase-01 tasks — a
/// `file_modify`, a rename whose `target` names its destination, and a
/// `file_modify` onto a tracked `apg/logs` path — with the phase edges. Built as
/// real `Record` values, so every line serialises to the canonical JSONL shape.
fn fixture_plan_records(project: &str) -> Vec<Record> {
    use Record::*;
    let phase = |n: u32| format!("{project}/plan.phase-{n:02}");
    let task = |n: u32| format!("{project}/plan.phase-01.task-{n}");
    let phase_record = |n: u32, title: &str| PlanPhase {
        fqn: phase(n),
        number: n,
        title: title.to_string(),
        deliverable: String::new(),
        status: "pending".to_string(),
        completion: None,
    };
    vec![
        phase_record(1, "Phase one"),
        phase_record(2, "Phase two"),
        Gates {
            from: phase(2),
            to: phase(1),
        },
        Task {
            fqn: task(1),
            title: "Touch".to_string(),
            status: "pending".to_string(),
        },
        FileModify {
            from: task(1),
            to: "src/touched.rs".to_string(),
        },
        Task {
            fqn: task(2),
            title: "Rename".to_string(),
            status: "pending".to_string(),
        },
        FileRename {
            from: task(2),
            to: "src/source.rs".to_string(),
        },
        Target {
            from: task(2),
            to: "src/landing.rs".to_string(),
        },
        Task {
            fqn: task(3),
            title: "Log".to_string(),
            status: "pending".to_string(),
        },
        FileModify {
            from: task(3),
            to: "apg/logs/changeset.log".to_string(),
        },
    ]
}

/// Stages one working-tree file into the index — [`Repo`] only ever stages and
/// commits in one act, and the staged-add case needs the stage kept apart from
/// the commit.
fn stage(repo: &git2::Repository, path: &str) {
    let mut index = repo.index().expect("fixture index");
    index.add_path(Path::new(path)).expect("stage path");
    index.write().expect("write fixture index");
}

/// The implementation name's content sha through the one entry point, over a
/// fresh status capture — the movement matrix's probe. The implementation name
/// reads no plan store, so an inert project name suffices.
fn implementation_sha(repo: &Repo, git: &git2::Repository) -> String {
    let status = capture(git);
    let content = WorktreeContent {
        repo: git,
        status: &status,
    };
    stamp_sha(
        StampName::Implementation,
        &repo.apg_root(),
        "proj",
        &content,
        &BTreeMap::new(),
    )
    .expect("the implementation name reads no plan store")
}

mod e2e {
    use super::*;

    /// A committed file's HEAD entry is its HEAD-tree entry — filemode plus blob
    /// oid — and its working-tree bytes are that blob's, because a clean tracked
    /// path has no status entry to read instead. An uncommitted edit is what the
    /// status capture already read: the accessor returns the edited bytes rather
    /// than the HEAD blob, and a `content_sha` folded over the resolved entries
    /// moves with them while the HEAD half stays put.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn committed_file_head_entry_agrees_with_its_head_blob() {
        let repo = Repo::new("head-entry");
        repo.write("src/notes.txt", "committed content\n");
        repo.commit_all("notes");

        let git = git2_repo(&repo);
        let status = capture(&git);
        assert!(
            status.is_clean(),
            "the fixture must be clean right after the commit"
        );
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };

        let (mode, oid) = content
            .head_entry("src/notes.txt")
            .expect("head_entry must succeed")
            .expect("a committed path has a HEAD entry");
        let head = git.head().unwrap().peel_to_commit().unwrap();
        let entry = head
            .tree()
            .unwrap()
            .get_path(std::path::Path::new("src/notes.txt"))
            .unwrap();
        assert_eq!(
            mode,
            entry.filemode() as u32,
            "head_entry carries the HEAD tree entry's filemode"
        );
        assert_eq!(
            mode,
            u32::from(git2::FileMode::Blob),
            "a plain file is a Blob tree entry"
        );
        assert_eq!(
            oid,
            entry.id().to_string(),
            "head_entry carries the HEAD tree entry's blob oid"
        );

        let blob = git.find_blob(entry.id()).unwrap();
        assert_eq!(blob.content(), b"committed content\n");
        assert_eq!(
            content
                .working_tree_bytes("src/notes.txt")
                .expect("working_tree_bytes must succeed")
                .as_deref(),
            Some(blob.content()),
            "a clean tracked path's working-tree bytes are its HEAD blob"
        );

        let before_entry = work_entry(&content, "src/notes.txt");
        assert_eq!(before_entry.bytes, b"committed content\n");
        let before_sha = content_sha(std::slice::from_ref(&before_entry));

        // An UNCOMMITTED working-tree edit: no commit, so HEAD is untouched.
        repo.write("src/notes.txt", "after\n");
        let dirty = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &dirty,
        };
        let after_entry = work_entry(&content, "src/notes.txt");
        assert_eq!(
            after_entry.bytes, b"after\n",
            "an uncommitted edit yields the edited working-tree bytes"
        );
        assert_ne!(
            after_entry.bytes, before_entry.bytes,
            "the same path must yield different bytes before and after the edit"
        );
        let after_sha = content_sha(std::slice::from_ref(&after_entry));
        assert_ne!(
            after_sha, before_sha,
            "the edited entry must move the content sha"
        );
        assert_eq!(
            content
                .head_entry("src/notes.txt")
                .expect("head_entry must succeed"),
            Some((mode, oid)),
            "an uncommitted edit leaves the HEAD entry untouched"
        );
        testutil::remove(&repo);
    }

    /// The plan store is read raw: exactly the concatenated bytes of its content
    /// files — `phase-<n>.jsonl`, then `tasks-<n>.jsonl`, then `planned.jsonl` —
    /// re-read when they change, with `progress.jsonl` excluded (a status is not
    /// plan content) and `None` for a checkout with no store directory.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn plan_store_bytes_returns_the_store_raw_bytes_and_none_for_an_absent_project() {
        let repo = Repo::new("plan-store");
        let project = "proj";
        let apg_root = plan_project(&repo, project);

        // Every task carries a real status, so `progress.jsonl` is written and the
        // exclusion below proves something.
        let mut records = fixture_plan_records(project);
        for record in &mut records {
            if let Record::Task { status, .. } = record {
                *status = "done".to_string();
            }
        }
        write_plan_store(&apg_root, project, &records);

        let store = specs::plan_store_dir(&apg_root);
        assert!(
            store.join("progress.jsonl").exists(),
            "the fixture seeds a status file"
        );
        let content_bytes = || {
            let mut bytes = Vec::new();
            for name in ["phase-1.jsonl", "phase-2.jsonl", "tasks-1.jsonl"] {
                bytes.extend_from_slice(&std::fs::read(store.join(name)).unwrap());
            }
            bytes
        };
        let first = WorktreeContent::plan_store_bytes(&apg_root, project)
            .expect("the fixture carries a plan store");
        assert_eq!(
            first,
            content_bytes(),
            "the store's content files come back unparsed, in projection order"
        );
        assert!(
            !String::from_utf8(first.clone())
                .unwrap()
                .contains("\"status\":\"done\""),
            "a `progress.jsonl` status line is not plan content"
        );
        assert_eq!(
            WorktreeContent::plan_store_bytes(&repo.apg_root(), project),
            None,
            "a checkout with no store directory has no plan-store bytes"
        );

        let added = Record::Task {
            fqn: format!("{project}/plan.phase-01.task-4"),
            title: "Added".to_string(),
            status: "pending".to_string(),
        };
        records.push(added);
        write_plan_store(&apg_root, project, &records);
        let second = WorktreeContent::plan_store_bytes(&apg_root, project)
            .expect("the fixture still carries a plan store");
        assert_ne!(
            second, first,
            "a changed store is re-read, never served from a stale copy"
        );
        assert_eq!(
            second,
            content_bytes(),
            "the re-read buffer is the content files' bytes again"
        );
        testutil::remove(&repo);
    }

    /// The `Implementation` sha moves for exactly the tracked changes: an
    /// uncommitted edit, a commit, a staged add and a working-tree deletion,
    /// plus an `apg/layers/global` edit — never for an untracked-file edit or a
    /// tracked `apg/logs` edit, which are outside the tracked set.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn implementation_sha_moves_for_tracked_changes_only() {
        let repo = Repo::new("implementation-sha");
        let glob = "apg/layers/global/constraint.one.md";
        let log = "apg/logs/changeset.log";
        repo.write(glob, "law v1\n");
        repo.write(log, "log v1\n");
        repo.write("apg/backlog/item.md", "backlog v1\n");
        repo.write("src/a.rs", "a v1\n");
        repo.write("src/b.rs", "b v1\n");
        repo.commit_all("implementation-sha fixture");

        let git = git2_repo(&repo);
        let mut sha = implementation_sha(&repo, &git);

        // An uncommitted working-tree edit moves the work half.
        repo.write("src/a.rs", "a v2\n");
        let next = implementation_sha(&repo, &git);
        assert_ne!(
            next, sha,
            "an uncommitted working-tree edit moves the Implementation sha"
        );
        sha = next;

        // Committing it moves the HEAD half even though the work half is fixed.
        repo.commit_all("commit the edit");
        let next = implementation_sha(&repo, &git);
        assert_ne!(next, sha, "a commit moves the Implementation sha");
        sha = next;

        // A staged add grows the tracked set.
        repo.write("src/e.rs", "e v1\n");
        stage(&git, "src/e.rs");
        let next = implementation_sha(&repo, &git);
        assert_ne!(next, sha, "a staged add moves the Implementation sha");
        sha = next;

        // A working-tree deletion keeps the HEAD entry while the work half goes.
        std::fs::remove_file(repo.root.join("src/b.rs")).unwrap();
        let next = implementation_sha(&repo, &git);
        assert_ne!(
            next, sha,
            "a working-tree deletion moves the Implementation sha"
        );
        sha = next;

        // An untracked file — created or edited — enters no tracked set.
        repo.write("src/untracked.rs", "untracked v1\n");
        let next = implementation_sha(&repo, &git);
        assert_eq!(next, sha, "creating an untracked file moves nothing");
        repo.write("src/untracked.rs", "untracked v2\n");
        let next = implementation_sha(&repo, &git);
        assert_eq!(next, sha, "editing an untracked file moves nothing");
        sha = next;

        // A tracked `apg/logs` edit is excluded from the tracked set.
        repo.write(log, "log v1\nappended\n");
        let next = implementation_sha(&repo, &git);
        assert_eq!(next, sha, "an apg/logs edit moves nothing");
        sha = next;

        // An `apg/layers/global` edit is tracked and moves the sha.
        repo.write(glob, "law v2\n");
        let next = implementation_sha(&repo, &git);
        assert_ne!(
            next, sha,
            "an apg/layers/global edit moves the Implementation sha"
        );
        testutil::remove(&repo);
    }

    /// An absolute path is refused with a named error naming it, while a
    /// repository whose HEAD cannot be read still panics with its named message
    /// rather than folding into an absent entry.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn head_entry_refuses_an_absolute_path_and_panics_on_an_unreadable_repository() {
        let repo = Repo::new("head-entry-refusal");
        repo.write("src/notes.txt", "committed content\n");
        repo.commit_all("notes");

        let git = git2_repo(&repo);
        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };

        let absolute = "/absolute/src/notes.txt";
        let err = content
            .head_entry(absolute)
            .expect_err("an absolute path must be refused");
        let message = format!("{err:#}");
        assert!(
            message.contains(absolute) && message.contains("not a repo-relative path"),
            "the refusal must name the refused path: {message}"
        );

        // Corrupt HEAD so the repository itself cannot be read: libgit2 reports
        // a repository failure, never an absent entry.
        std::fs::write(repo.root.join(".git/HEAD"), "not a valid head\n").unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            content.head_entry("src/notes.txt")
        }))
        .expect_err("an unreadable repository must panic");
        let panic_message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .expect("the panic payload is a string");
        assert!(
            panic_message.starts_with("stamp: HEAD unreadable:"),
            "the panic must keep its named message: {panic_message}"
        );
        testutil::remove(&repo);
    }

    /// With no plan store present the three plan names refuse with a named
    /// error, while the three specification names and `Implementation` — which
    /// read no store — still succeed.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn plan_names_refuse_without_a_store_while_spec_and_implementation_succeed() {
        let repo = Repo::new("no-plan-store");
        let project = "absent";
        let apg_root = repo.apg_root();
        assert_eq!(
            WorktreeContent::plan_store_bytes(&apg_root, project),
            None,
            "the fixture must carry no plan store"
        );

        let git = git2_repo(&repo);
        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };
        let code_paths = BTreeMap::new();

        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanHolistic,
        ] {
            let err = stamp_sha(name, &apg_root, project, &content, &code_paths)
                .expect_err("a plan name refuses without a plan store");
            let message = format!("{err:#}");
            assert!(
                message.contains("no plan store") && message.contains(project),
                "stamp_sha({name:?}) must name the absent store: {message}"
            );
        }
        for name in [
            StampName::Requirements,
            StampName::Domain,
            StampName::Solution,
            StampName::Implementation,
        ] {
            stamp_sha(name, &apg_root, project, &content, &code_paths).unwrap_or_else(|e| {
                panic!("stamp_sha({name:?}) must not need a plan store: {e:#}")
            });
        }
        testutil::remove(&repo);
    }

    /// A committed durable node file at `apg/layers/<layer dir>/<declared node
    /// type>/<name>.json` parses as a `NodeFile` and yields the canonical
    /// structured bytes — exactly `node_content_bytes` of the parsed node,
    /// never the raw file text.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn node_entry_for_path_parses_a_committed_durable_node_file_into_canonical_bytes() {
        let repo = Repo::new("node-entry");
        let path = "apg/layers/requirements/requirement/place-order.json";
        let mut node = testutil::node("requirements", "requirement", "place-order");
        node.body = "place an order".to_string();
        node.properties
            .insert("short".to_string(), "PO".to_string());
        node.out.push(testutil::out_edge(
            "contains",
            "requirements.requirement.other",
        ));
        node.in_edges
            .push(testutil::in_edge("contains", "requirements.group.root"));
        let written =
            apg::layers::write_node(&repo.apg_root(), &node).expect("the durable node file writes");
        assert_eq!(
            written,
            repo.root.join(path),
            "the node file lands at the identity-derived path segments"
        );
        repo.commit_all("durable node");

        let git = git2_repo(&repo);
        let status = capture(&git);
        assert!(
            status.is_clean(),
            "the fixture must be clean right after the commit"
        );
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };

        let raw = std::fs::read_to_string(repo.root.join(path)).expect("the node file is on disk");
        let parsed: apg::layers::NodeFile =
            serde_json::from_str(&raw).expect("the committed durable node file parses as NodeFile");
        assert_eq!(
            parsed, node,
            "the parsed node carries the authored identity"
        );
        assert_eq!(parsed.layer, "requirements");
        assert_eq!(parsed.node_type, "requirement");
        assert_eq!(parsed.name, "place-order");

        let entry = node_entry_for_path(path, &content)
            .expect("a committed durable node file yields a node entry");
        assert_eq!(entry.path, path, "the entry keeps the repo-relative path");
        assert_eq!(
            entry.bytes,
            node_content_bytes(&parsed),
            "the node entry folds the canonical structured bytes of the parsed node"
        );
        assert_ne!(
            entry.bytes,
            raw.into_bytes(),
            "the node entry is structured bytes, never the raw file text"
        );
        testutil::remove(&repo);
    }
}
