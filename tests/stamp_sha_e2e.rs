//! e2e tier -- real I/O: every test here builds a scratch git repo under the
//! temp dir and captures its real status walk through libgit2. Each is
//! `#[ignore]`d, so a plain `cargo test` never runs one; the only entry point is
//! the named guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
//!
//! The fixtures below are non-`#[test]` helpers and live at file scope, outside
//! the `e2e` tier, as the layout requires.

mod common;

use apg::artifacts::ArtifactDb;
use apg::artifacts::stamp::identity::WorktreeContent;
use apg::artifacts::stamp::relevant_set::{
    StampName, branch_code_paths, entry_for_path, node_content_bytes, node_entry_for_path,
    parse_plan_records, resolve_implementation_set, resolve_plan_relevant_set,
    resolve_relevant_set, stamp_sha,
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

/// The three spec-name content shas over one status capture, in
/// `[Requirements, Domain, Solution]` order — the movement matrix's probe.
fn spec_shas(repo: &git2::Repository, status: &StatusCollection) -> [String; 3] {
    let content = WorktreeContent { repo, status };
    [
        content_sha(
            &resolve_relevant_set(StampName::Requirements, &content)
                .expect("the spec resolver must succeed"),
        ),
        content_sha(
            &resolve_relevant_set(StampName::Domain, &content)
                .expect("the spec resolver must succeed"),
        ),
        content_sha(
            &resolve_relevant_set(StampName::Solution, &content)
                .expect("the spec resolver must succeed"),
        ),
    ]
}

/// The repo-relative paths one spec name's relevant set resolves to.
fn resolved_paths(name: StampName, content: &WorktreeContent<'_>) -> Vec<String> {
    resolve_relevant_set(name, content)
        .expect("the spec resolver must succeed")
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

/// One plan name's resolved entries: the fixture's real plan store read through
/// [`WorktreeContent::plan_store_bytes`] and parsed by `parse_plan_records`,
/// then folded by the plan resolver with no scanned code paths (every fixture
/// operation names a file FQN, which resolves to its own path).
fn plan_entries(
    name: StampName,
    project: &str,
    content: &WorktreeContent<'_>,
    apg_root: &Path,
) -> Vec<ResolvedEntry> {
    let bytes = WorktreeContent::plan_store_bytes(apg_root, project)
        .expect("the fixture must carry a plan store");
    let text = String::from_utf8(bytes).expect("the plan store is UTF-8");
    let records = parse_plan_records(&text).expect("the fixture plan store parses");
    resolve_plan_relevant_set(name, project, content, &records, &BTreeMap::new())
        .expect("the plan resolver must succeed")
}

/// The four plan names' content shas over one status capture, in
/// `[skeleton, phase-01, phase-02, holistic]` order — the movement matrix's
/// probe.
fn plan_shas(repo: &Repo, project: &str) -> [String; 4] {
    let git = git2_repo(repo);
    let status = capture(&git);
    let content = WorktreeContent {
        repo: &git,
        status: &status,
    };
    let apg_root = repo.project_apg_root(project);
    [
        StampName::PlanSkeleton,
        StampName::PlanPhase(1),
        StampName::PlanPhase(2),
        StampName::PlanHolistic,
    ]
    .map(|name| content_sha(&plan_entries(name, project, &content, &apg_root)))
}

/// One plan name's resolved entry paths at the fixture's current state.
fn plan_paths(repo: &Repo, project: &str, name: StampName) -> Vec<String> {
    let git = git2_repo(repo);
    let status = capture(&git);
    let content = WorktreeContent {
        repo: &git,
        status: &status,
    };
    plan_entries(name, project, &content, &repo.project_apg_root(project))
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

/// Asserts the movement matrix `[skeleton, phase-01, phase-02, holistic]`: each
/// plan name moved exactly where `moved` says, compared across `before`/`after`.
fn assert_moved(before: &[String; 4], after: &[String; 4], moved: [bool; 4], what: &str) {
    for (i, name) in [
        "plan.skeleton",
        "plan.phase-01",
        "plan.phase-02",
        "plan.holistic",
    ]
    .iter()
    .enumerate()
    {
        if moved[i] {
            assert_ne!(after[i], before[i], "`{what}` must move {name}");
        } else {
            assert_eq!(after[i], before[i], "`{what}` must not move {name}");
        }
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

/// One resolved path's folded bytes inside a resolver's relevant set — the
/// movement matrix's per-path probe.
fn entry_bytes(entries: &[ResolvedEntry], path: &str) -> Vec<u8> {
    entries
        .iter()
        .find(|entry| entry.path == path)
        .unwrap_or_else(|| panic!("`{path}` must be in the resolved set"))
        .bytes
        .clone()
}

/// The documented raw HEAD-work entry encoding a non-node path keeps: the head
/// half (`0x00` absent, else `0x01` + filemode `u32` + oid length `u64` + oid
/// hex) followed by the working-tree half (`0x00` absent, `0x01` empty, else
/// `0x02` + length `u64` + bytes).
fn raw_entry_bytes(content: &WorktreeContent<'_>, path: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    match content.head_entry(path).expect("head_entry must succeed") {
        None => bytes.push(0x00),
        Some((mode, oid)) => {
            bytes.push(0x01);
            bytes.extend_from_slice(&mode.to_le_bytes());
            bytes.extend_from_slice(&(oid.len() as u64).to_le_bytes());
            bytes.extend_from_slice(oid.as_bytes());
        }
    }
    match content
        .working_tree_bytes(path)
        .expect("working_tree_bytes must succeed")
    {
        None => bytes.push(0x00),
        Some(work) if work.is_empty() => bytes.push(0x01),
        Some(work) => {
            bytes.push(0x02);
            bytes.extend_from_slice(&(work.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&work);
        }
    }
    bytes
}

mod e2e {
    use super::*;

    /// A committed file's HEAD entry is its HEAD-tree entry — filemode plus blob
    /// oid — and its working-tree bytes are that blob's, because a clean tracked
    /// path has no status entry to read instead.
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
        testutil::remove(&repo);
    }

    /// An uncommitted edit is what the status capture already read: the accessor
    /// returns the edited bytes rather than the HEAD blob, and a `content_sha`
    /// folded over the resolved entries moves with them while the HEAD half
    /// stays put.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn uncommitted_edit_moves_working_tree_bytes_and_the_content_sha() {
        let repo = Repo::new("edit");
        repo.write("src/notes.txt", "before\n");
        repo.commit_all("notes");

        let git = git2_repo(&repo);
        let clean = capture(&git);
        let (head_before, before_entry) = {
            let content = WorktreeContent {
                repo: &git,
                status: &clean,
            };
            (
                content
                    .head_entry("src/notes.txt")
                    .expect("head_entry must succeed"),
                work_entry(&content, "src/notes.txt"),
            )
        };
        assert_eq!(before_entry.bytes, b"before\n");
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
            head_before,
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

    /// A path neither committed nor changed is absent from both halves — `None`,
    /// never an empty blob.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn absent_path_yields_none_from_both_accessors() {
        let repo = Repo::new("absent");
        repo.write("src/notes.txt", "committed\n");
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

        assert_eq!(
            content
                .head_entry("src/missing.txt")
                .expect("head_entry must succeed"),
            None,
            "an uncommitted path has no HEAD entry"
        );
        assert_eq!(
            content
                .working_tree_bytes("src/missing.txt")
                .expect("working_tree_bytes must succeed"),
            None,
            "an absent path has no working-tree bytes"
        );
        testutil::remove(&repo);
    }

    /// The name fold end to end: each spec name's content sha moves for exactly
    /// the layers that name covers, one working-tree edit at a time (no commit,
    /// so every step compares against the capture before it).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn spec_name_fold_moves_only_the_layers_each_name_covers() {
        let repo = Repo::new("name-fold");
        let req = "apg/layers/requirements/requirement.capture.md";
        let dom = "apg/layers/domain/service.capture.md";
        let sol = "apg/layers/solution/component.capture.md";
        let glob = "apg/layers/global/constraint.law.md";
        let outside = "src/notes.txt";
        repo.write(req, "requirement body\n");
        repo.write(dom, "service body\n");
        repo.write(sol, "component body\n");
        repo.write(glob, "law body\n");
        repo.write(outside, "outside the layers\n");
        repo.commit_all("spec nodes");

        let git = git2_repo(&repo);
        let status = capture(&git);
        assert!(
            status.is_clean(),
            "the fixture must be clean right after the commit"
        );

        // The entry sets, checked where a movement alone would stay silent:
        // each narrower name omits the layer suffixes below it, and no set
        // reaches a path outside apg/layers — while `global` is in all three.
        {
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            let requirements = resolved_paths(StampName::Requirements, &content);
            assert!(
                requirements.iter().any(|p| p == req),
                "the Requirements set holds its own layer"
            );
            assert!(
                !requirements.iter().any(|p| p == dom),
                "the domain path is absent from the Requirements set"
            );
            assert!(
                !requirements.iter().any(|p| p == sol),
                "the solution path is absent from the Requirements set"
            );
            let domain = resolved_paths(StampName::Domain, &content);
            assert!(
                domain.iter().any(|p| p == dom),
                "the Domain set holds the domain layer"
            );
            assert!(
                !domain.iter().any(|p| p == sol),
                "the solution path is absent from the Domain set"
            );
            let solution = resolved_paths(StampName::Solution, &content);
            assert!(
                solution.iter().any(|p| p == sol),
                "the Solution set holds the solution layer"
            );
            for name in [
                StampName::Requirements,
                StampName::Domain,
                StampName::Solution,
            ] {
                let paths = resolved_paths(name, &content);
                assert!(
                    paths.iter().any(|p| p == glob),
                    "the global layer is in every spec-name set"
                );
                assert!(
                    !paths.iter().any(|p| p == outside),
                    "a path outside apg/layers is in no spec-name set"
                );
            }
        }

        let [mut requirements, mut domain, mut solution] = spec_shas(&git, &status);

        // A requirements-layer edit moves all three: every name covers it.
        repo.write(req, "requirement body, revised\n");
        {
            let [r, d, s] = spec_shas(&git, &capture(&git));
            assert_ne!(
                r, requirements,
                "a requirements edit moves the Requirements sha"
            );
            assert_ne!(d, domain, "a requirements edit moves the Domain sha");
            assert_ne!(s, solution, "a requirements edit moves the Solution sha");
            [requirements, domain, solution] = [r, d, s];
        }

        // A domain-layer edit moves Domain and Solution, never Requirements.
        repo.write(dom, "service body, revised\n");
        {
            let [r, d, s] = spec_shas(&git, &capture(&git));
            assert_eq!(
                r, requirements,
                "a domain edit leaves the Requirements sha where it was"
            );
            assert_ne!(d, domain, "a domain edit moves the Domain sha");
            assert_ne!(s, solution, "a domain edit moves the Solution sha");
            [requirements, domain, solution] = [r, d, s];
        }

        // A solution-layer edit moves only Solution.
        repo.write(sol, "component body, revised\n");
        {
            let [r, d, s] = spec_shas(&git, &capture(&git));
            assert_eq!(
                r, requirements,
                "a solution edit leaves the Requirements sha where it was"
            );
            assert_eq!(
                d, domain,
                "a solution edit leaves the Domain sha where it was"
            );
            assert_ne!(s, solution, "a solution edit moves the Solution sha");
            [requirements, domain, solution] = [r, d, s];
        }

        // A global-layer edit moves all three: `global` is in every set.
        repo.write(glob, "law body, revised\n");
        {
            let [r, d, s] = spec_shas(&git, &capture(&git));
            assert_ne!(r, requirements, "a global edit moves the Requirements sha");
            assert_ne!(d, domain, "a global edit moves the Domain sha");
            assert_ne!(s, solution, "a global edit moves the Solution sha");
            [requirements, domain, solution] = [r, d, s];
        }

        // An edit outside apg/layers moves nothing.
        repo.write(outside, "outside the layers, revised\n");
        {
            let [r, d, s] = spec_shas(&git, &capture(&git));
            assert_eq!(
                r, requirements,
                "a non-apg/layers edit moves no spec-name sha"
            );
            assert_eq!(d, domain, "a non-apg/layers edit moves no spec-name sha");
            assert_eq!(s, solution, "a non-apg/layers edit moves no spec-name sha");
        }
        testutil::remove(&repo);
    }

    /// The plan-name fold end to end: the fixture's real split plan store is read
    /// through `plan_store_bytes` → `parse_plan_records` → the plan resolver, and
    /// each plan name's content sha moves for exactly the definition and
    /// touched-file changes that name covers — one working-tree edit at a time,
    /// against the capture before it. A status-only `progress.jsonl` flip moves
    /// none of them.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn plan_name_fold_moves_definitions_and_touched_files_only() {
        let repo = Repo::new("plan-name-fold");
        let project = "proj";
        let glob = "apg/layers/global/constraint.fixture.md";
        let sol = "apg/layers/solution/component.fixture.md";
        let log = "apg/logs/changeset.log";
        let task1 = format!("{project}/plan.phase-01.task-1");
        repo.write("src/touched.rs", "touched v1\n");
        repo.write("src/source.rs", "source v1\n");
        repo.write("src/landing.rs", "landing v1\n");
        repo.write(log, "change-set log v1\n");
        repo.write(glob, "law v1\n");
        repo.write(sol, "component v1\n");
        repo.commit_all("plan-name fixture");

        let apg_root = plan_project(&repo, project);
        let mut records = fixture_plan_records(project);
        write_plan_store(&apg_root, project, &records);

        // The entry sets, checked where a movement alone stays silent: every
        // plan name covers the full spec (global included), a phase carries
        // exactly its tasks' files, an excluded `apg/logs` path never enters,
        // and the skeleton touches no code at all.
        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanPhase(2),
            StampName::PlanHolistic,
        ] {
            let paths = plan_paths(&repo, project, name);
            assert!(
                paths.iter().any(|p| p == glob),
                "the global layer is in every plan-name set"
            );
            assert!(
                !paths.iter().any(|p| p == log),
                "an excluded apg/logs path is in no plan-name set"
            );
        }
        let phase1 = plan_paths(&repo, project, StampName::PlanPhase(1));
        for path in ["src/touched.rs", "src/source.rs", "src/landing.rs"] {
            assert!(
                phase1.iter().any(|p| p == path),
                "phase-01 touches `{path}`"
            );
        }
        for name in [StampName::PlanPhase(2), StampName::PlanSkeleton] {
            assert!(
                !plan_paths(&repo, project, name)
                    .iter()
                    .any(|p| p.starts_with("src/")),
                "a taskless name touches no code path"
            );
        }

        // The definition entry is the padded plan FQN, never an unpadded form.
        for (name, entry) in [
            (StampName::PlanSkeleton, "proj/plan.skeleton"),
            (StampName::PlanPhase(1), "proj/plan.phase-01"),
            (StampName::PlanPhase(2), "proj/plan.phase-02"),
            (StampName::PlanHolistic, "proj/plan.holistic"),
        ] {
            assert!(
                plan_paths(&repo, project, name).iter().any(|p| p == entry),
                "the definition entry is `{entry}`"
            );
        }
        assert!(
            !plan_paths(&repo, project, StampName::PlanPhase(1))
                .iter()
                .any(|p| p == "proj/plan.phase-1"),
            "the definition entry is zero-padded, never `plan.phase-1`"
        );

        let mut shas = plan_shas(&repo, project);

        // Authoring a task moves its phase and the holistic plan, never the
        // skeleton (which holds no task) and never the other phase.
        let task4 = format!("{project}/plan.phase-01.task-4");
        records.push(Record::Task {
            fqn: task4.clone(),
            title: "Added".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::FileModify {
            from: task4,
            to: "src/source.rs".to_string(),
        });
        write_plan_store(&apg_root, project, &records);
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, true, false, true],
            "authoring a task",
        );
        shas = after;

        // A phase title edit moves every name that holds the phase record.
        for record in &mut records {
            if let Record::PlanPhase {
                number: 1, title, ..
            } = record
            {
                *title = "Phase one, revised".to_string();
            }
        }
        write_plan_store(&apg_root, project, &records);
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [true, true, false, true],
            "a phase title edit",
        );
        shas = after;

        // A task title edit moves its phase and the holistic plan only.
        for record in &mut records {
            if let Record::Task { fqn, title, .. } = record
                && *fqn == task1
            {
                *title = "Touch, revised".to_string();
            }
        }
        write_plan_store(&apg_root, project, &records);
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a task title edit",
        );
        shas = after;

        // An operation-edge edit moves its phase and the holistic plan only.
        for record in &mut records {
            if let Record::FileModify { from, to } = record
                && *from == task1
            {
                *to = "src/source.rs".to_string();
            }
        }
        write_plan_store(&apg_root, project, &records);
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a task operation-edge edit",
        );
        shas = after;

        // The definition projection masks a phase's `status` and `completion`
        // beside a task's `status`, and progress lives in `progress.jsonl`,
        // which the store read excludes: a phase/task status flip moves no plan
        // name.
        for record in &mut records {
            match record {
                Record::PlanPhase { status, .. } => *status = "done".to_string(),
                Record::Task { status, .. } => *status = "done".to_string(),
                _ => {}
            }
        }
        write_plan_store(&apg_root, project, &records);
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, false, false, false],
            "a phase/task status flip",
        );
        shas = after;

        // A file a task's `file_modify` edge names moves that phase (and the
        // holistic plan) only.
        repo.write("src/source.rs", "source v2\n");
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a touched-file edit",
        );
        shas = after;

        // A rename/move destination moves that phase and the holistic plan.
        repo.write("src/landing.rs", "landing v2\n");
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a rename destination edit",
        );
        shas = after;

        // A layer edit moves every plan name: every name covers the full spec.
        for path in [sol, glob] {
            let previous = std::fs::read_to_string(repo.root.join(path)).unwrap();
            repo.write(path, &format!("{previous}revised\n"));
            let after = plan_shas(&repo, project);
            assert_moved(&shas, &after, [true, true, true, true], "a layer edit");
            shas = after;
        }

        // Appending to a tracked `apg/logs/<changeset>.log` moves nothing: the
        // excluded prefix never enters a plan name.
        repo.write(log, "change-set log v1\nappended\n");
        let after = plan_shas(&repo, project);
        assert_moved(
            &shas,
            &after,
            [false, false, false, false],
            "an apg/logs append",
        );
        testutil::remove(&repo);
    }

    /// Flipping a phase's completion latch in the real split plan store moves no
    /// plan-name content sha: the phase owns a non-empty task set, every task
    /// goes `done` or `cancelled`, its issued `review:implementation-phase-1`
    /// stamp stays current over the stored phase, and zero open Feedback reviews
    /// the phase or its tasks — so the store's own `save_store` derives the
    /// latch over all four conditions and writes it into the phase file — and
    /// the skeleton, per-phase and holistic definition projections clear it
    /// beside status, exactly as they already do for a status flip.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn plan_name_fold_is_invariant_under_a_stored_completion_latch() {
        let repo = Repo::new("plan-latch-fold");
        let project = "proj";
        repo.write("src/touched.rs", "touched v1\n");
        repo.write("src/source.rs", "source v1\n");
        repo.write("src/landing.rs", "landing v1\n");
        repo.write("apg/layers/global/constraint.fixture.md", "law v1\n");
        repo.commit_all("plan-latch fixture");

        let apg_root = plan_project(&repo, project);
        let mut records = fixture_plan_records(project);
        // A phase's task set is its `contains` edges — the fixture builder
        // declares the tasks but leaves the containment to the authoring
        // surface, so phase 1 gains one edge per task it owns.
        for task in 1..=3 {
            records.push(Record::Contains {
                from: format!("{project}/plan.phase-01"),
                to: format!("{project}/plan.phase-01.task-{task}"),
                properties: BTreeMap::new(),
            });
        }
        // Every task starts, so the verdict is incomplete and the store writes
        // no latch. The store must declare phase 1 first, so this save lands the
        // phase file the implementation-phase stamp is issued over.
        for record in &mut records {
            if let Record::Task { fqn, status, .. } = record
                && fqn.starts_with(&format!("{project}/plan.phase-01."))
            {
                *status = "started".to_string();
            }
        }
        write_plan_store(&apg_root, project, &records);
        // The phases' implementation-phase review stamps are one of the four
        // conditions the latch derives over — with a non-empty task set, every
        // task `done` or `cancelled`, and zero open Feedback reviewing the phase
        // or its tasks. The stamp log lives in the worktree's gitignored
        // `.trans`, so issuing it moves neither the tracked tree nor any
        // plan-name sha the no-move assertion below compares.
        apg::testutil::issue_implementation_phase_stamps(&apg_root, project)
            .expect("the fixture issues the phases' implementation-phase stamps");

        // Phase 1's stored latch, read back through the store's own reader.
        let latch = |apg_root: &Path| -> Option<bool> {
            apg::plan_cmd::store::load_store(apg_root, project)
                .expect("the fixture plan store loads")
                .into_iter()
                .find_map(|record| match record {
                    Record::PlanPhase {
                        number: 1,
                        completion,
                        ..
                    } => Some(completion),
                    _ => None,
                })
                .expect("phase 1 is in the store")
        };
        assert_eq!(
            latch(&apg_root),
            None,
            "a started task leaves phase 1 derived-incomplete and unlatched"
        );
        let before = plan_shas(&repo, project);

        // The flip: a non-empty task set with every task `done` or `cancelled`,
        // the phase's implementation-phase stamp current, and zero open Feedback
        // reviewing the phase or its tasks, so the same store write derives the
        // latch over all four conditions and persists it — a real completion
        // verdict, never a hand-written field.
        for record in &mut records {
            if let Record::Task { fqn, status, .. } = record
                && fqn.starts_with(&format!("{project}/plan.phase-01."))
            {
                *status = "done".to_string();
            }
        }
        write_plan_store(&apg_root, project, &records);
        assert_eq!(
            latch(&apg_root),
            Some(true),
            "the store derives and persists phase 1's completion latch"
        );
        assert_moved(
            &before,
            &plan_shas(&repo, project),
            [false, false, false, false],
            "a phase completion-latch flip",
        );
        testutil::remove(&repo);
    }

    /// `branch_code_paths` over a `touch_db` fixture: a `File` maps to itself, a
    /// located `Struct`/`Function` to its `path`, a `Module` to the files it
    /// contains — and a planned placeholder or a location-less row is left out.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs/git); run via cargo test-e2e"]
    fn branch_code_paths_maps_scanned_code_and_omits_planned_placeholders() {
        testutil::install_fixture_db_config();
        let repo = Repo::new("code-paths");
        let apg_root = repo.apg_root();
        testutil::touch_db(&apg_root);
        {
            let db = ArtifactDb::open(&apg_root).unwrap();
            let conn = db.conn().unwrap();
            for statement in [
                "CREATE (f:File {fqn: 'src/real.rs', start_line: 1, end_line: 9, code_type: 'src', status: ''})",
                "CREATE (f:File {fqn: 'src/other.rs', start_line: 1, end_line: 9, code_type: 'src', status: ''})",
                "CREATE (f:File {fqn: 'src/planned.rs', start_line: 1, end_line: 9, code_type: 'src', status: 'planned'})",
                "CREATE (s:Struct {fqn: 'rust.fixture.Real', path: 'src/real.rs', status: ''})",
                "CREATE (s:Struct {fqn: 'rust.fixture.Planned', path: '', status: 'planned'})",
                "CREATE (s:Struct {fqn: 'rust.fixture.Less', path: '', status: ''})",
                "CREATE (f:Function {fqn: 'rust.fixture.Real.run', path: 'src/real.rs', status: ''})",
                "CREATE (f:Function {fqn: 'rust.fixture.Less.run', path: '', status: ''})",
                "CREATE (m:Module {fqn: 'rust.fixture', status: ''})",
                "MATCH (m:Module {fqn: 'rust.fixture'}), (f:File {fqn: 'src/real.rs'}) CREATE (m)-[:Contains {properties: '{}'}]->(f)",
                "MATCH (m:Module {fqn: 'rust.fixture'}), (f:File {fqn: 'src/other.rs'}) CREATE (m)-[:Contains {properties: '{}'}]->(f)",
            ] {
                conn.query(statement)
                    .unwrap_or_else(|e| panic!("fixture statement failed: {e}\n{statement}"));
            }
        }

        let db = ArtifactDb::open(&apg_root).unwrap();
        let paths = branch_code_paths(&db).unwrap();
        assert_eq!(
            paths.get("src/real.rs"),
            Some(&vec!["src/real.rs".to_string()]),
            "a File FQN maps to itself"
        );
        assert_eq!(
            paths.get("rust.fixture.Real"),
            Some(&vec!["src/real.rs".to_string()]),
            "a located Struct maps to its path"
        );
        assert_eq!(
            paths.get("rust.fixture.Real.run"),
            Some(&vec!["src/real.rs".to_string()]),
            "a located Function maps to its path"
        );
        let mut files = paths
            .get("rust.fixture")
            .expect("a Module maps to the files it contains")
            .clone();
        files.sort();
        assert_eq!(
            files,
            vec!["src/other.rs".to_string(), "src/real.rs".to_string()],
            "a Module maps to its contained files"
        );
        for planned in [
            "src/planned.rs",
            "rust.fixture.Planned",
            "rust.fixture.Less",
            "rust.fixture.Less.run",
        ] {
            assert!(
                !paths.contains_key(planned),
                "a planned or location-less node `{planned}` is omitted"
            );
        }
        testutil::remove(&repo);
    }

    /// The tracked set is the index unioned with the HEAD tree: an index-only
    /// staged path is in, a HEAD-only path survives a **staged deletion** (still
    /// committed while gone from the index), an untracked file is out, and the
    /// excluded `apg/backlog/**` / `apg/logs/**` prefixes never enter.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn tracked_paths_unions_index_and_head_and_drops_excluded_and_untracked() {
        let repo = Repo::new("tracked-set");
        let backlog = "apg/backlog/item.md";
        let log = "apg/logs/changeset.log";
        let committed = "src/committed.rs";
        let deleted = "src/deleted.rs";
        let staged = "src/staged.rs";
        let untracked = "src/untracked.rs";
        repo.write(backlog, "backlog item\n");
        repo.write(log, "log v1\n");
        repo.write(committed, "committed\n");
        repo.write(deleted, "deleted\n");
        repo.commit_all("tracked-set fixture");

        // An index-only path: written and staged, never committed.
        let git = git2_repo(&repo);
        repo.write(staged, "staged\n");
        stage(&git, staged);

        // A HEAD-only path after a staged deletion: removed from the index and
        // the working tree while its blob still lives in the HEAD tree.
        std::fs::remove_file(repo.root.join(deleted)).unwrap();
        {
            let mut index = git.index().unwrap();
            index.remove_path(Path::new(deleted)).unwrap();
            index.write().unwrap();
        }

        // An untracked path: written, never staged.
        repo.write(untracked, "untracked\n");

        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };
        let tracked = content.tracked_paths();

        assert!(
            tracked.iter().any(|p| p == staged),
            "an index-only path is in the tracked set"
        );
        assert!(
            tracked.iter().any(|p| p == deleted),
            "a staged deletion's HEAD-only path stays in the tracked set"
        );
        assert!(
            tracked.iter().any(|p| p == committed),
            "a committed path is in the tracked set"
        );
        assert!(
            !tracked.iter().any(|p| p == untracked),
            "an untracked file is in no tracked set"
        );
        assert!(
            !tracked.iter().any(|p| p.starts_with("apg/backlog/")),
            "apg/backlog/** never enters the tracked set"
        );
        assert!(
            !tracked.iter().any(|p| p.starts_with("apg/logs/")),
            "apg/logs/** never enters the tracked set"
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

    /// The one entry point agrees with each name's resolver: the seven names'
    /// `stamp_sha` equals `content_sha` over the entries the name's resolver
    /// yields — the spec names and `Implementation` folded directly, the plan
    /// names through the store bytes the entry point itself reads.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn stamp_sha_agrees_with_every_names_resolver() {
        let repo = Repo::new("stamp-agrees");
        let project = "proj";
        repo.write("apg/layers/requirements/requirement.one.md", "req\n");
        repo.write("apg/layers/domain/service.one.md", "svc\n");
        repo.write("apg/layers/solution/component.one.md", "cmp\n");
        repo.write("apg/layers/global/constraint.one.md", "law\n");
        repo.write("src/touched.rs", "touched\n");
        repo.write("src/source.rs", "source\n");
        repo.write("src/landing.rs", "landing\n");
        repo.write("src/module.rs", "module\n");
        repo.write("apg/logs/changeset.log", "log\n");
        repo.commit_all("stamp-agrees fixture");

        let apg_root = plan_project(&repo, project);
        let mut records = fixture_plan_records(project);
        let task4 = format!("{project}/plan.phase-01.task-4");
        records.push(Record::Task {
            fqn: task4.clone(),
            title: "Module".to_string(),
            status: "pending".to_string(),
        });
        records.push(Record::ModuleModify {
            from: task4,
            to: "rust.fixture.Module".to_string(),
        });
        write_plan_store(&apg_root, project, &records);

        // The supplied scanned-code map a module operation edge resolves
        // through; the entry point must forward it unchanged.
        let code_paths = BTreeMap::from([(
            "rust.fixture.Module".to_string(),
            vec!["src/module.rs".to_string()],
        )]);

        let git = git2_repo(&repo);
        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };

        // The three specification names and the implementation name fold their
        // own resolver's entries, built independently of the entry point.
        for name in [
            StampName::Requirements,
            StampName::Domain,
            StampName::Solution,
        ] {
            let expected = content_sha(
                &resolve_relevant_set(name, &content).expect("the spec resolver must succeed"),
            );
            let actual = stamp_sha(name, &apg_root, project, &content, &code_paths)
                .expect("a specification name reads no plan store");
            assert_eq!(
                actual, expected,
                "stamp_sha({name:?}) must be resolve_relevant_set's fold"
            );
        }
        let expected = content_sha(
            &resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed"),
        );
        let actual = stamp_sha(
            StampName::Implementation,
            &apg_root,
            project,
            &content,
            &code_paths,
        )
        .expect("the implementation name reads no plan store");
        assert_eq!(
            actual, expected,
            "stamp_sha(Implementation) must be resolve_implementation_set's fold"
        );

        // The three plan names are the entry point's composed store read: build
        // the expected value from the same store bytes through
        // plan_store_bytes -> parse_plan_records, so the equality proves
        // delegation rather than a second hash.
        let store = WorktreeContent::plan_store_bytes(&apg_root, project)
            .expect("the fixture wrote a plan store");
        let parsed = parse_plan_records(std::str::from_utf8(&store).expect("store is UTF-8"))
            .expect("the fixture store parses");
        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanHolistic,
        ] {
            let expected = content_sha(
                &resolve_plan_relevant_set(name, project, &content, &parsed, &code_paths)
                    .expect("the plan resolver must succeed"),
            );
            let actual = stamp_sha(name, &apg_root, project, &content, &code_paths)
                .expect("the fixture carries a plan store");
            assert_eq!(
                actual, expected,
                "stamp_sha({name:?}) must be the plan resolver's fold"
            );
        }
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

    /// A raw `.md` fixture or any other non-node path yields no node entry.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn node_entry_for_path_yields_none_for_raw_and_non_node_paths() {
        let repo = Repo::new("node-entry-raw");
        let md = "apg/layers/requirements/requirement.capture.md";
        let outside = "src/notes.txt";
        let flat = "apg/layers/requirements/requirement.capture.json";
        repo.write(md, "requirement body\n");
        repo.write(outside, "notes\n");
        repo.write(flat, "{\"layer\":\"requirements\"}\n");
        repo.commit_all("raw paths");

        let git = git2_repo(&repo);
        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };

        for path in [md, outside, flat] {
            assert!(
                node_entry_for_path(path, &content).is_none(),
                "the non-node path `{path}` yields no node entry"
            );
        }
        testutil::remove(&repo);
    }

    /// A node file whose parsed `layer`/`type`/`name` differ from its path
    /// segments is not a node entry; the identity-matching sibling path is.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn node_entry_for_path_yields_none_for_an_identity_mismatched_node_file() {
        let repo = Repo::new("node-entry-mismatch");
        let mut node = testutil::node("requirements", "requirement", "place-order");
        node.body = "place an order".to_string();
        let rendered = apg::layers::render_node(&node).expect("the node renders");

        // Path name `renamed` vs the parsed name `place-order`.
        let name_mismatch = "apg/layers/requirements/requirement/renamed.json";
        // Path type `constraint` vs the parsed type `requirement`.
        let type_mismatch = "apg/layers/requirements/constraint/place-order.json";
        // The identity-matching control path.
        let matched = "apg/layers/requirements/requirement/place-order.json";
        for path in [name_mismatch, type_mismatch, matched] {
            repo.write(path, &rendered);
        }
        repo.commit_all("mismatched node files");

        let git = git2_repo(&repo);
        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };

        assert!(
            node_entry_for_path(name_mismatch, &content).is_none(),
            "a node file whose parsed name differs from the path stem is not a node entry"
        );
        assert!(
            node_entry_for_path(type_mismatch, &content).is_none(),
            "a node file whose parsed type differs from the path segment is not a node entry"
        );
        assert!(
            node_entry_for_path(matched, &content).is_some(),
            "the identity-matching control path is a node entry"
        );
        testutil::remove(&repo);
    }

    /// Absent working-tree bytes yield no node entry while the node-aware
    /// `entry_for_path` still yields a deletion-distinct raw entry, distinct
    /// from both the present node entry and a never-committed path.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn node_entry_for_path_absent_working_tree_bytes_stay_distinct_from_present_bytes() {
        let repo = Repo::new("node-entry-absent");
        let path = "apg/layers/requirements/requirement/place-order.json";
        let mut node = testutil::node("requirements", "requirement", "place-order");
        node.body = "place an order".to_string();
        apg::layers::write_node(&repo.apg_root(), &node).expect("the durable node file writes");
        repo.commit_all("durable node");

        let git = git2_repo(&repo);
        let clean = capture(&git);
        let present_content = WorktreeContent {
            repo: &git,
            status: &clean,
        };
        let present_entry = node_entry_for_path(path, &present_content)
            .expect("a present durable node file yields a node entry");
        let present_fold = entry_for_path(path, &present_content)
            .expect("the node-aware entry_for_path succeeds for a present node file");
        assert_eq!(
            present_fold.bytes, present_entry.bytes,
            "entry_for_path folds the present node file through the node entry"
        );

        // Delete the working-tree node file: HEAD still holds the blob, the
        // working tree has none.
        std::fs::remove_file(repo.root.join(path)).unwrap();
        let dirty = capture(&git);
        let absent_content = WorktreeContent {
            repo: &git,
            status: &dirty,
        };
        assert!(
            node_entry_for_path(path, &absent_content).is_none(),
            "absent working-tree bytes yield no node entry"
        );
        let absent_entry = entry_for_path(path, &absent_content)
            .expect("entry_for_path still yields an entry for a deleted path");
        assert_ne!(
            absent_entry.bytes, present_entry.bytes,
            "a deletion entry stays distinct from the present node entry"
        );

        let missing = "apg/layers/requirements/requirement/never-existed.json";
        assert!(
            node_entry_for_path(missing, &absent_content).is_none(),
            "a never-committed node path yields no node entry"
        );
        let missing_entry = entry_for_path(missing, &absent_content)
            .expect("entry_for_path yields a truly-absent entry");
        assert_ne!(
            missing_entry.bytes, absent_entry.bytes,
            "a truly absent path stays distinct from a deletion"
        );
        assert_ne!(
            missing_entry.bytes, present_entry.bytes,
            "a truly absent path stays distinct from present bytes"
        );
        testutil::remove(&repo);
    }

    /// The resolver movement matrix over durable node files: appending a
    /// later-tier out-edge into a predecessor-tier node — its in-half landing in
    /// the predecessor node file — leaves the predecessor tier's content sha
    /// (`stamp_sha` and `resolve_relevant_set`) unchanged, while an out-edge
    /// property change, a body edit and a deletion each move it. The plan and
    /// implementation resolvers fold the same structured node entry the spec
    /// resolver does.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn durable_node_fold_ignores_a_later_tier_in_edge_and_moves_on_own_content_changes() {
        let repo = Repo::new("node-movement");
        let apg_root = repo.apg_root();
        let req_path = "apg/layers/requirements/requirement/place-order.json";
        let svc_path = "apg/layers/domain/service/order-service.json";

        let mut req = testutil::node("requirements", "requirement", "place-order");
        req.body = "place an order".to_string();
        req.properties.insert("short".to_string(), "PO".to_string());
        req.out.push(testutil::out_edge(
            "contains",
            "requirements.requirement.refund",
        ));
        let mut refund = testutil::node("requirements", "requirement", "refund");
        refund.body = "refund an order".to_string();
        refund.in_edges.push(testutil::in_edge(
            "contains",
            "requirements.requirement.place-order",
        ));
        let mut svc = testutil::node("domain", "service", "order-service");
        svc.body = "take orders".to_string();

        for node in [&req, &refund, &svc] {
            apg::layers::write_node(&apg_root, node).expect("the durable node file writes");
        }
        repo.commit_all("durable nodes");

        let git = git2_repo(&repo);
        let (
            base_req,
            base_dom,
            base_sol,
            base_node_entry,
            base_plan_sha,
            base_impl_sha,
            base_plan_svc,
            base_impl_svc,
        ) = {
            let status = capture(&git);
            assert!(
                status.is_clean(),
                "the fixture must be clean right after the commit"
            );
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            let requirements_sha = content_sha(
                &resolve_relevant_set(StampName::Requirements, &content)
                    .expect("the spec resolver must succeed"),
            );
            let stamp = stamp_sha(
                StampName::Requirements,
                &apg_root,
                "proj",
                &content,
                &BTreeMap::new(),
            )
            .expect("Requirements reads no plan store");
            assert_eq!(
                stamp, requirements_sha,
                "stamp_sha(Requirements) must be resolve_relevant_set's fold"
            );
            let domain_sha = content_sha(
                &resolve_relevant_set(StampName::Domain, &content)
                    .expect("the spec resolver must succeed"),
            );
            let solution_sha = content_sha(
                &resolve_relevant_set(StampName::Solution, &content)
                    .expect("the spec resolver must succeed"),
            );
            let plan = resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed");
            let implementation = resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed");
            let node_entry = node_entry_for_path(req_path, &content)
                .expect("a committed durable node file yields a node entry");
            assert_eq!(
                entry_for_path(req_path, &content)
                    .expect("entry_for_path succeeds")
                    .bytes,
                node_entry.bytes,
                "entry_for_path folds the node file through the structured node entry"
            );
            assert_eq!(
                entry_bytes(&plan, req_path),
                node_entry.bytes,
                "resolve_plan_relevant_set folds the same structured node entry"
            );
            assert_eq!(
                entry_bytes(&implementation, req_path),
                node_entry.bytes,
                "resolve_implementation_set folds the same structured node entry"
            );
            (
                requirements_sha,
                domain_sha,
                solution_sha,
                node_entry.bytes,
                content_sha(&plan),
                content_sha(&implementation),
                entry_bytes(&plan, svc_path),
                entry_bytes(&implementation, svc_path),
            )
        };

        // Append a later-tier (domain) out-edge into the predecessor-tier
        // (requirements) node: the service's out half and the requirement's
        // matching in half, as one durable write pair.
        let req_raw_before =
            std::fs::read_to_string(repo.root.join(req_path)).expect("the node file is on disk");
        svc.out.push(testutil::out_edge(
            "driven-by",
            "requirements.requirement.place-order",
        ));
        req.in_edges.push(testutil::in_edge(
            "driven-by",
            "domain.service.order-service",
        ));
        apg::layers::write_node(&apg_root, &svc).expect("the later-tier node file writes");
        apg::layers::write_node(&apg_root, &req).expect("the predecessor node file writes");
        let req_raw_after =
            std::fs::read_to_string(repo.root.join(req_path)).expect("the node file is on disk");
        assert_ne!(
            req_raw_before, req_raw_after,
            "the later-tier edge's in-half lands in the predecessor node file"
        );
        {
            let status = capture(&git);
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            let requirements_sha = content_sha(
                &resolve_relevant_set(StampName::Requirements, &content)
                    .expect("the spec resolver must succeed"),
            );
            let stamp = stamp_sha(
                StampName::Requirements,
                &apg_root,
                "proj",
                &content,
                &BTreeMap::new(),
            )
            .expect("Requirements reads no plan store");
            assert_eq!(
                stamp, requirements_sha,
                "stamp_sha(Requirements) must be resolve_relevant_set's fold"
            );
            assert_eq!(
                requirements_sha, base_req,
                "a later-tier in-edge append leaves the Requirements sha unchanged"
            );
            let domain_sha = content_sha(
                &resolve_relevant_set(StampName::Domain, &content)
                    .expect("the spec resolver must succeed"),
            );
            let solution_sha = content_sha(
                &resolve_relevant_set(StampName::Solution, &content)
                    .expect("the spec resolver must succeed"),
            );
            assert_ne!(
                domain_sha, base_dom,
                "the later tier's own out-edge change moves the Domain sha"
            );
            assert_ne!(
                solution_sha, base_sol,
                "the later tier's own out-edge change moves the Solution sha"
            );
            let node_entry = node_entry_for_path(req_path, &content)
                .expect("the durable node file still yields a node entry");
            assert_eq!(
                node_entry.bytes, base_node_entry,
                "the in-half append leaves the structured node entry unchanged"
            );
            assert_eq!(
                entry_for_path(req_path, &content)
                    .expect("entry_for_path succeeds")
                    .bytes,
                base_node_entry,
                "entry_for_path still folds the unchanged structured node entry"
            );
            let plan = resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed");
            let implementation = resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed");
            assert_eq!(
                entry_bytes(&plan, req_path),
                base_node_entry,
                "resolve_plan_relevant_set keeps folding the same structured node entry"
            );
            assert_eq!(
                entry_bytes(&implementation, req_path),
                base_node_entry,
                "resolve_implementation_set keeps folding the same structured node entry"
            );
            assert_ne!(
                entry_bytes(&plan, svc_path),
                base_plan_svc,
                "the plan resolver sees the later-tier node's out-edge change"
            );
            assert_ne!(
                entry_bytes(&implementation, svc_path),
                base_impl_svc,
                "the implementation resolver sees the later-tier node's out-edge change"
            );
            assert_ne!(
                content_sha(&plan),
                base_plan_sha,
                "the plan sha moves for the later-tier node's own out-edge change"
            );
            assert_ne!(
                content_sha(&implementation),
                base_impl_sha,
                "the implementation sha moves for the later-tier node's own out-edge change"
            );
        }

        // An out-edge property change on the predecessor node moves its sha, and
        // every resolver folds the new structured node entry.
        req.out[0]
            .properties
            .insert("flavor".to_string(), "primary".to_string());
        apg::layers::write_node(&apg_root, &req).expect("the predecessor node file writes");
        let (mut last_req, mut last_entry) = {
            let status = capture(&git);
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            let requirements_sha = content_sha(
                &resolve_relevant_set(StampName::Requirements, &content)
                    .expect("the spec resolver must succeed"),
            );
            let stamp = stamp_sha(
                StampName::Requirements,
                &apg_root,
                "proj",
                &content,
                &BTreeMap::new(),
            )
            .expect("Requirements reads no plan store");
            assert_eq!(
                stamp, requirements_sha,
                "stamp_sha(Requirements) must be resolve_relevant_set's fold"
            );
            assert_ne!(
                requirements_sha, base_req,
                "an out-edge property change moves the Requirements sha"
            );
            let node_entry = node_entry_for_path(req_path, &content)
                .expect("the durable node file still yields a node entry");
            assert_ne!(
                node_entry.bytes, base_node_entry,
                "an out-edge property change changes the structured node entry"
            );
            let entry = entry_for_path(req_path, &content).expect("entry_for_path succeeds");
            assert_eq!(entry.bytes, node_entry.bytes);
            let plan = resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed");
            let implementation = resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed");
            assert_eq!(
                entry_bytes(&plan, req_path),
                node_entry.bytes,
                "resolve_plan_relevant_set folds the changed structured node entry"
            );
            assert_eq!(
                entry_bytes(&implementation, req_path),
                node_entry.bytes,
                "resolve_implementation_set folds the changed structured node entry"
            );
            (requirements_sha, node_entry.bytes)
        };

        // A body edit moves the predecessor sha and every resolver folds the new
        // structured node entry.
        req.body = "place an order, revised".to_string();
        apg::layers::write_node(&apg_root, &req).expect("the predecessor node file writes");
        (last_req, last_entry) = {
            let status = capture(&git);
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            let requirements_sha = content_sha(
                &resolve_relevant_set(StampName::Requirements, &content)
                    .expect("the spec resolver must succeed"),
            );
            let stamp = stamp_sha(
                StampName::Requirements,
                &apg_root,
                "proj",
                &content,
                &BTreeMap::new(),
            )
            .expect("Requirements reads no plan store");
            assert_eq!(
                stamp, requirements_sha,
                "stamp_sha(Requirements) must be resolve_relevant_set's fold"
            );
            assert_ne!(
                requirements_sha, last_req,
                "a body edit moves the Requirements sha"
            );
            let node_entry = node_entry_for_path(req_path, &content)
                .expect("the durable node file still yields a node entry");
            assert_ne!(
                node_entry.bytes, last_entry,
                "a body edit changes the structured node entry"
            );
            let entry = entry_for_path(req_path, &content).expect("entry_for_path succeeds");
            assert_eq!(entry.bytes, node_entry.bytes);
            let plan = resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed");
            let implementation = resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed");
            assert_eq!(
                entry_bytes(&plan, req_path),
                node_entry.bytes,
                "resolve_plan_relevant_set folds the body-edited structured node entry"
            );
            assert_eq!(
                entry_bytes(&implementation, req_path),
                node_entry.bytes,
                "resolve_implementation_set folds the body-edited structured node entry"
            );
            (requirements_sha, node_entry.bytes)
        };

        // Deleting the predecessor node file moves its sha: the node entry is
        // gone and the raw deletion encoding stands in every resolver's set.
        std::fs::remove_file(repo.root.join(req_path)).expect("remove the node file");
        {
            let status = capture(&git);
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            assert!(
                node_entry_for_path(req_path, &content).is_none(),
                "a deleted node file yields no node entry"
            );
            let deletion_entry =
                entry_for_path(req_path, &content).expect("entry_for_path succeeds");
            assert_ne!(
                deletion_entry.bytes, last_entry,
                "a deletion entry stays distinct from the present node entry"
            );
            let requirements_sha = content_sha(
                &resolve_relevant_set(StampName::Requirements, &content)
                    .expect("the spec resolver must succeed"),
            );
            let stamp = stamp_sha(
                StampName::Requirements,
                &apg_root,
                "proj",
                &content,
                &BTreeMap::new(),
            )
            .expect("Requirements reads no plan store");
            assert_eq!(
                stamp, requirements_sha,
                "stamp_sha(Requirements) must be resolve_relevant_set's fold"
            );
            assert_ne!(
                requirements_sha, last_req,
                "a deletion moves the Requirements sha"
            );
            let plan = resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed");
            let implementation = resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed");
            assert_eq!(
                entry_bytes(&plan, req_path),
                deletion_entry.bytes,
                "resolve_plan_relevant_set folds the deletion entry"
            );
            assert_eq!(
                entry_bytes(&implementation, req_path),
                deletion_entry.bytes,
                "resolve_implementation_set folds the deletion entry"
            );
        }
        testutil::remove(&repo);
    }

    /// Raw-only paths keep the raw HEAD-work encoding in every resolver: a raw
    /// `.md` under a layer and a raw non-layer file are never node entries,
    /// their entry bytes equal the documented head-then-work encoding, and an
    /// edit to the raw layer file moves the predecessor tier's sha with the new
    /// raw bytes folded by the plan and implementation resolvers alike.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/fs/git); run via cargo test-e2e"]
    fn raw_only_paths_keep_the_raw_encoding_across_the_resolvers() {
        let repo = Repo::new("raw-encoding");
        let apg_root = repo.apg_root();
        let raw_layer = "apg/layers/requirements/requirement.capture.md";
        let raw_outside = "src/notes.txt";
        repo.write(raw_layer, "requirement body\n");
        repo.write(raw_outside, "notes\n");
        repo.commit_all("raw paths");

        let git = git2_repo(&repo);
        let base_raw_bytes = {
            let status = capture(&git);
            assert!(
                status.is_clean(),
                "the fixture must be clean right after the commit"
            );
            let content = WorktreeContent {
                repo: &git,
                status: &status,
            };
            for raw in [raw_layer, raw_outside] {
                assert!(
                    node_entry_for_path(raw, &content).is_none(),
                    "the raw path `{raw}` yields no node entry"
                );
                let entry = entry_for_path(raw, &content).expect("entry_for_path succeeds");
                assert_eq!(entry.path, raw, "the raw entry keeps its path");
                assert_eq!(
                    entry.bytes,
                    raw_entry_bytes(&content, raw),
                    "the raw path `{raw}` keeps the head-then-work encoding"
                );
            }
            let requirements = resolve_relevant_set(StampName::Requirements, &content)
                .expect("the spec resolver must succeed");
            let plan = resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed");
            let implementation = resolve_implementation_set(&content)
                .expect("the implementation resolver must succeed");
            let raw_bytes = raw_entry_bytes(&content, raw_layer);
            assert_eq!(
                entry_bytes(&requirements, raw_layer),
                raw_bytes,
                "resolve_relevant_set folds the raw layer path with the raw encoding"
            );
            assert_eq!(
                entry_bytes(&plan, raw_layer),
                raw_bytes,
                "resolve_plan_relevant_set folds the raw layer path with the raw encoding"
            );
            assert_eq!(
                entry_bytes(&implementation, raw_layer),
                raw_bytes,
                "resolve_implementation_set folds the raw layer path with the raw encoding"
            );
            assert_eq!(
                entry_bytes(&implementation, raw_outside),
                raw_entry_bytes(&content, raw_outside),
                "resolve_implementation_set folds a raw non-layer path with the raw encoding"
            );
            (
                content_sha(&requirements),
                stamp_sha(
                    StampName::Requirements,
                    &apg_root,
                    "proj",
                    &content,
                    &BTreeMap::new(),
                )
                .expect("Requirements reads no plan store"),
                raw_bytes,
            )
        };
        let (base_req, base_stamp, base_raw) = base_raw_bytes;
        assert_eq!(
            base_stamp, base_req,
            "stamp_sha(Requirements) must be resolve_relevant_set's fold"
        );

        // A raw working-tree edit moves the Requirements sha with the new raw
        // bytes folded by every resolver.
        repo.write(raw_layer, "requirement body, revised\n");
        let status = capture(&git);
        let content = WorktreeContent {
            repo: &git,
            status: &status,
        };
        let requirements = resolve_relevant_set(StampName::Requirements, &content)
            .expect("the spec resolver must succeed");
        let requirements_sha = content_sha(&requirements);
        let stamp = stamp_sha(
            StampName::Requirements,
            &apg_root,
            "proj",
            &content,
            &BTreeMap::new(),
        )
        .expect("Requirements reads no plan store");
        assert_eq!(
            stamp, requirements_sha,
            "stamp_sha(Requirements) must be resolve_relevant_set's fold"
        );
        assert_ne!(
            requirements_sha, base_req,
            "a raw layer edit moves the Requirements sha"
        );
        let raw_bytes = raw_entry_bytes(&content, raw_layer);
        assert_ne!(
            raw_bytes, base_raw,
            "the raw layer edit changes the raw entry bytes"
        );
        let plan = resolve_plan_relevant_set(
            StampName::PlanSkeleton,
            "proj",
            &content,
            &[],
            &BTreeMap::new(),
        )
        .expect("the plan resolver must succeed");
        let implementation =
            resolve_implementation_set(&content).expect("the implementation resolver must succeed");
        assert_eq!(
            entry_bytes(&requirements, raw_layer),
            raw_bytes,
            "resolve_relevant_set folds the edited raw path with the raw encoding"
        );
        assert_eq!(
            entry_bytes(&plan, raw_layer),
            raw_bytes,
            "resolve_plan_relevant_set folds the edited raw path with the raw encoding"
        );
        assert_eq!(
            entry_bytes(&implementation, raw_layer),
            raw_bytes,
            "resolve_implementation_set folds the edited raw path with the raw encoding"
        );
        testutil::remove(&repo);
    }
}
