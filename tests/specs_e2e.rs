mod common;

use apg::layers::Layer;
use apg::schema::Record;
use apg::specs::*;
use std::path::{Path, PathBuf};

fn plans_jsonl(dir: &Path, project: &str) -> PathBuf {
    dir.join(TRANS)
        .join("plans")
        .join(format!("{project}.jsonl"))
}

/// A test-local record type no `Record` variant describes, proving
/// `read_jsonl` is generic over any `DeserializeOwned` line shape.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Sidecar {
    task: String,
    status: String,
}

/// e2e tier -- real I/O: these tests stage temp dirs and discover/read/write
/// the `.trans` plan-store and mirror paths on disk. Each is `#[ignore]`d, so a
/// plain `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn jsonl_roundtrip_and_plan_files() {
        let dir = std::env::temp_dir().join(format!("apg-specs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = dir.join(TRANS).join("plan");
        std::fs::create_dir_all(&store).unwrap();
        // The plans-tier companion lives beside the store, never inside it.
        std::fs::create_dir_all(dir.join(TRANS).join("plans")).unwrap();

        // The task's own record is title+status alone; the Agent it is
        // assigned to, the Component it implements and the code it touches
        // are the SCHEMA.md task edges written beside it — one full per-kind
        // operation family, each renames/moves destination on `target`.
        let task = "foo/plan.phase-01.task-1".to_string();
        let recs = vec![
            Record::Task {
                fqn: task.clone(),
                title: "T".to_string(),
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: task.clone(),
                to: "agent.go-frontend-implementer".to_string(),
            },
            Record::Implements {
                from: task.clone(),
                to: "solution.component.plan-reader".to_string(),
            },
            // Module operations.
            Record::ModuleCreate {
                from: task.clone(),
                to: "foo.new".to_string(),
            },
            Record::ModuleModify {
                from: task.clone(),
                to: "foo.live".to_string(),
            },
            Record::ModuleDelete {
                from: task.clone(),
                to: "foo.gone".to_string(),
            },
            Record::ModuleMove {
                from: task.clone(),
                to: "foo.old".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "foo.moved".to_string(),
            },
            Record::ModuleRename {
                from: task.clone(),
                to: "foo.renamable".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "foo.renamed".to_string(),
            },
            // File operations.
            Record::FileCreate {
                from: task.clone(),
                to: "src/new.rs".to_string(),
            },
            Record::FileModify {
                from: task.clone(),
                to: "src/live.rs".to_string(),
            },
            Record::FileDelete {
                from: task.clone(),
                to: "src/gone.rs".to_string(),
            },
            Record::FileMove {
                from: task.clone(),
                to: "src/old.rs".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "src/moved.rs".to_string(),
            },
            Record::FileRename {
                from: task.clone(),
                to: "src/renamable.rs".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "src/renamed.rs".to_string(),
            },
            // Struct operations.
            Record::StructCreate {
                from: task.clone(),
                to: "foo.new.Widget".to_string(),
            },
            Record::StructModify {
                from: task.clone(),
                to: "foo.live.Store".to_string(),
            },
            Record::StructDelete {
                from: task.clone(),
                to: "foo.gone.Legacy".to_string(),
            },
            Record::StructMove {
                from: task.clone(),
                to: "foo.old.Widget".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "foo.moved.Widget".to_string(),
            },
            Record::StructRename {
                from: task.clone(),
                to: "foo.renamable.Widget".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "foo.renamed.Widget".to_string(),
            },
            // Function operations.
            Record::FunctionCreate {
                from: task.clone(),
                to: "foo.new.Widget.build".to_string(),
            },
            Record::FunctionModify {
                from: task.clone(),
                to: "foo.live.Store.get".to_string(),
            },
            Record::FunctionDelete {
                from: task.clone(),
                to: "foo.gone.Legacy.drop".to_string(),
            },
            Record::FunctionMove {
                from: task.clone(),
                to: "foo.old.Widget.build".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "foo.moved.Widget.build".to_string(),
            },
            Record::FunctionRename {
                from: task.clone(),
                to: "foo.renamable.Widget.build".to_string(),
            },
            Record::Target {
                from: task.clone(),
                to: "foo.renamed.Widget.build".to_string(),
            },
        ];
        write_jsonl(&store.join("tasks-1.jsonl"), &recs).unwrap();
        write_jsonl(
            &store.join("phase-1.jsonl"),
            &[Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "Phase 1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            }],
        )
        .unwrap();
        write_jsonl(
            &store.join("planned.jsonl"),
            &[Record::PlannedNode {
                fqn: "foo.new.Widget".to_string(),
                kind: "struct".to_string(),
                name: "Widget".to_string(),
                parent: "foo.new".to_string(),
            }],
        )
        .unwrap();
        write_jsonl(
            &store.join("progress.jsonl"),
            &[Record::Task {
                fqn: task.clone(),
                title: "T".to_string(),
                status: "done".to_string(),
            }],
        )
        .unwrap();
        // The plans-tier companion is discovered by `trans_mirror_files`, never
        // by `plan_files`.
        write_jsonl(
            &dir.join(TRANS).join("plans").join("foo.jsonl"),
            &[Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            }],
        )
        .unwrap();

        // plan_files discovers the store's files in natural order with
        // `progress.jsonl` last, never a `.trans/plans/*.jsonl` file.
        let p = plan_files(&dir);
        assert_eq!(
            p,
            vec![
                store.join("phase-1.jsonl"),
                store.join("planned.jsonl"),
                store.join("tasks-1.jsonl"),
                store.join("progress.jsonl"),
            ],
            "phase/planned/tasks in natural order, progress last"
        );
        assert!(
            !p.iter()
                .any(|f| f.starts_with(dir.join(TRANS).join("plans"))),
            "the plans-tier companion is not the plan store"
        );
        // An absent store directory is an empty list, never a phantom path.
        assert!(plan_files(&dir.join("absent-root")).is_empty());
        // Round-trip: re-serialize the parsed records identically.
        let parsed = read_jsonl::<Record>(&store.join("tasks-1.jsonl")).unwrap();
        assert_eq!(parsed, recs);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `jsonl_files` returns the store's siblings in natural numeric order:
    /// prefix-grouped, numeric within a prefix (`phase-2` before `phase-10`),
    /// byte order for a stem with no numeric run — and always stable. Only
    /// `.jsonl` files are listed, nothing recurses, and an absent directory is
    /// `[]`.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn jsonl_files_orders_naturally_within_a_prefix_and_is_stable() {
        let dir = std::env::temp_dir().join(format!("apg-specs-natural-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for stem in [
            "phase-10", "phase-2", "tasks-10", "phase-1", "tasks-2", "notes",
        ] {
            std::fs::write(dir.join(format!("{stem}.jsonl")), "").unwrap();
        }
        // Never listed: a non-`.jsonl` suffix, and a `.jsonl` one level down.
        std::fs::write(dir.join("phase-3.json"), "").unwrap();
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested").join("phase-4.jsonl"), "").unwrap();

        let names = |files: Vec<PathBuf>| -> Vec<String> {
            files
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let got = names(jsonl_files(&dir));
        assert_eq!(
            got,
            vec![
                "notes.jsonl",
                "phase-1.jsonl",
                "phase-2.jsonl",
                "phase-10.jsonl",
                "tasks-2.jsonl",
                "tasks-10.jsonl",
            ],
            "prefix-grouped, numeric within a prefix, byte order without a numeric run"
        );
        assert_eq!(
            names(jsonl_files(&dir)),
            got,
            "order is stable across calls"
        );

        // An absent (or unreadable) directory is an empty list, never an error.
        assert!(jsonl_files(&dir.join("absent")).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `read_jsonl` is generic: a `Record` file and a structurally different
    /// sidecar type both round-trip through it with the same empty-line skip
    /// and the same `path:line: bad record:` refusal.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn read_jsonl_is_generic_and_keeps_skip_and_error_shape() {
        let dir = std::env::temp_dir().join(format!("apg-specs-generic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sidecar.jsonl");

        // `Record` still decodes through the generic read; empty lines skip.
        let rec = Record::Feedback {
            fqn: "foo/feedback-1".to_string(),
            body: "x".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        };
        std::fs::write(
            &path,
            format!("\n{}\n\n", serde_json::to_string(&rec).unwrap()),
        )
        .unwrap();
        assert_eq!(read_jsonl::<Record>(&path).unwrap(), vec![rec]);

        // A second, structurally different record type through the same fn.
        let side = Sidecar {
            task: "foo/plan.phase-01.task-1".to_string(),
            status: "done".to_string(),
        };
        let line = serde_json::to_string(&side).unwrap();
        std::fs::write(&path, format!("{line}\n{line}\n")).unwrap();
        assert_eq!(
            read_jsonl::<Sidecar>(&path).unwrap(),
            vec![side.clone(), side]
        );

        // A malformed line still fails naming the file and its 1-based line,
        // in the exact `{path}:{line}: bad record: {e}\n{line}` shape.
        std::fs::write(&path, format!("{line}\n\nnot-json\n")).unwrap();
        let err = read_jsonl::<Sidecar>(&path).unwrap_err().to_string();
        let prefix = format!("{}:3: bad record: ", path.display());
        let tail = "\nnot-json";
        assert!(
            err.starts_with(&prefix) && err.ends_with(tail),
            "refusal shape: {err}"
        );
        assert!(
            !err.strip_prefix(&prefix)
                .unwrap()
                .strip_suffix(tail)
                .unwrap()
                .is_empty(),
            "refusal carries the serde detail: {err}"
        );
        // The missing-file behaviour is still the plain read_to_string error.
        assert!(read_jsonl::<Record>(&dir.join("absent.jsonl")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `write_jsonl` is change-only: re-writing byte-identical content moves
    /// neither the bytes nor the mtime, and leaves no sibling temp behind.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn write_jsonl_identical_rewrite_leaves_bytes_and_mtime_untouched() {
        let dir =
            std::env::temp_dir().join(format!("apg-specs-write-identical-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Parent dirs are created by the first real write.
        let path = dir.join(TRANS).join("plan").join("phase-1.jsonl");
        let task = "foo/plan.phase-01.task-1".to_string();
        let recs = vec![
            Record::Task {
                fqn: task.clone(),
                title: "T".to_string(),
                status: "pending".to_string(),
            },
            Record::AssignedTo {
                from: task,
                to: "agent.implementer".to_string(),
            },
        ];
        write_jsonl(&path, &recs).unwrap();
        assert!(path.exists());

        // Serialization is unchanged: one `to_string` per record plus `\n`.
        let expected: String = recs
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
            .collect();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);

        let bytes = std::fs::read(&path).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        write_jsonl(&path, &recs).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "bytes rewritten");
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            mtime,
            "mtime moved on an identical rewrite"
        );
        // The no-write path stages no sibling temp either.
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A different record set is a real write: the file's bytes change and the
    /// new set reads back.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn write_jsonl_changed_record_set_rewrites_the_file() {
        let dir =
            std::env::temp_dir().join(format!("apg-specs-write-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(TRANS).join("plan").join("tasks-1.jsonl");
        let task = "foo/plan.phase-01.task-1".to_string();
        write_jsonl(
            &path,
            &[Record::Task {
                fqn: task.clone(),
                title: "T".to_string(),
                status: "pending".to_string(),
            }],
        )
        .unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let changed = vec![
            Record::Task {
                fqn: task,
                title: "T".to_string(),
                status: "done".to_string(),
            },
            Record::FileModify {
                from: "foo/plan.phase-01.task-1".to_string(),
                to: "src/specs.rs".to_string(),
            },
        ];
        write_jsonl(&path, &changed).unwrap();
        assert_ne!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(read_jsonl::<Record>(&path).unwrap(), changed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty set deletes an existing file — no zero-line `.jsonl` survives
    /// a removed phase or an emptied mirror.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn write_jsonl_empty_set_deletes_an_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "apg-specs-write-empty-delete-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(TRANS).join("plan").join("phase-2.jsonl");
        write_jsonl(
            &path,
            &[Record::Task {
                fqn: "foo/plan.phase-02.task-1".to_string(),
                title: "T".to_string(),
                status: "pending".to_string(),
            }],
        )
        .unwrap();
        assert!(path.exists());

        write_jsonl(&path, &[]).unwrap();
        assert!(!path.exists(), "an emptied file must not survive");
        assert!(path.parent().unwrap().is_dir(), "parent dir is untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty set on an absent path is a silent no-op: it creates neither the
    /// file nor its parent directory.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn write_jsonl_empty_set_on_an_absent_path_is_a_silent_no_op() {
        let dir = std::env::temp_dir().join(format!(
            "apg-specs-write-empty-absent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(TRANS).join("plan").join("phase-9.jsonl");

        write_jsonl(&path, &[]).unwrap();
        assert!(!path.exists());
        assert!(!dir.exists(), "an empty set creates nothing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/.trans mirrors); run via cargo test-e2e"]
    fn feedback_mirrors_discovered_and_paths_are_per_tier_per_project() {
        let dir = std::env::temp_dir().join(format!("apg-specs-mirror-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = dir.join(TRANS).join("plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(dir.join(TRANS).join("plans")).unwrap();
        std::fs::create_dir_all(dir.join(TRANS).join("requirements")).unwrap();
        std::fs::create_dir_all(dir.join(TRANS).join("implementation")).unwrap();
        std::fs::create_dir_all(dir.join(TRANS).join("global")).unwrap();

        // Store content: a phase file and the status file. They are plan-store
        // files, never tier mirrors, so `trans_mirror_files` never lists them.
        write_jsonl(
            &store.join("phase-1.jsonl"),
            &[Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "Phase 1".to_string(),
                deliverable: String::new(),
                status: String::new(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            }],
        )
        .unwrap();
        write_jsonl(
            &store.join("progress.jsonl"),
            &[Record::Task {
                fqn: "foo/plan.phase-01.task-1".to_string(),
                title: "T".to_string(),
                status: "pending".to_string(),
            }],
        )
        .unwrap();

        // Feedback mirrors are per-project JSONLs in the tier dir of the
        // attached node (SPEC §5); a second project shares the dirs.
        write_jsonl(
            &dir.join(TRANS).join("requirements").join("foo.jsonl"),
            &[Record::Feedback {
                fqn: "foo/feedback-1".to_string(),
                body: "x".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            }],
        )
        .unwrap();
        write_jsonl(
            &dir.join(TRANS).join("implementation").join("foo.jsonl"),
            &[Record::Reviews {
                from: "foo/feedback-2".to_string(),
                to: "fixture.mod.Store".to_string(),
            }],
        )
        .unwrap();
        write_jsonl(
            &dir.join(TRANS).join("global").join("bar.jsonl"),
            &[Record::Feedback {
                fqn: "bar/feedback-1".to_string(),
                body: "y".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            }],
        )
        .unwrap();
        // The plans tier is a feedback mirror too: feedback on plan-phase/task
        // targets lives in `.trans/plans/<project>.jsonl` beside the store.
        write_jsonl(
            &dir.join(TRANS).join("plans").join("foo.jsonl"),
            &[Record::Feedback {
                fqn: "foo/feedback-3".to_string(),
                body: "z".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            }],
        )
        .unwrap();

        // trans_mirror_files finds every tier mirror — the plans tier among
        // the six — and never the plan store.
        let mirrors = trans_mirror_files(&dir);
        let got: Vec<String> = mirrors
            .iter()
            .map(|p| {
                p.strip_prefix(dir.join(TRANS))
                    .unwrap()
                    .display()
                    .to_string()
            })
            .collect();
        assert_eq!(
            got,
            vec![
                "global/bar.jsonl",
                "implementation/foo.jsonl",
                "plans/foo.jsonl",
                "requirements/foo.jsonl"
            ],
            "six tiers: plans is a mirror beside the other five"
        );

        // transient_feedback_path: the plans tier is the plans-tier companion
        // `.trans/plans/<project>.jsonl`; every other tier mirrors under its
        // layer dir.
        assert_eq!(
            transient_feedback_path(&dir, "foo", Layer::Plans),
            plans_jsonl(&dir, "foo")
        );
        assert_eq!(
            transient_feedback_path(&dir, "foo", Layer::Requirements),
            dir.join(TRANS).join("requirements").join("foo.jsonl")
        );

        // project_transient_files: the store's files first (progress last
        // among them), then the plans-tier companion, then the five tier
        // mirrors for one project in Layer::ALL order.
        let files = project_transient_files(&dir, "foo");
        assert_eq!(files.len(), 8);
        assert_eq!(files[0], store.join("phase-1.jsonl"));
        assert_eq!(files[1], store.join("progress.jsonl"));
        assert_eq!(files[2], plans_jsonl(&dir, "foo"));
        assert_eq!(
            files[3],
            dir.join(TRANS).join("requirements").join("foo.jsonl")
        );
        assert_eq!(files[4], dir.join(TRANS).join("domain").join("foo.jsonl"));
        assert_eq!(files[5], dir.join(TRANS).join("solution").join("foo.jsonl"));
        assert_eq!(
            files[6],
            dir.join(TRANS).join("implementation").join("foo.jsonl")
        );
        assert_eq!(files[7], dir.join(TRANS).join("global").join("foo.jsonl"));

        // An absent store directory contributes nothing to the transient set.
        assert!(plan_files(&dir.join("absent-root")).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
