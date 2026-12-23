use super::*;
use crate::artifacts::stamp::gate::GateRefusal;
use crate::layers::NodeProperties;
use crate::testutil::{nf, task_recs};
use std::collections::BTreeMap;

/// A [`StoreIo`](crate::plan_cmd::store::StoreIo) wrapper over `MemStoreIo`
/// that records every write and remove call, so a save's changed-bucket and
/// empty-dir decisions are observable without touching the filesystem.
#[derive(Default)]
struct RecordingIo {
    inner: crate::plan_cmd::store::MemStoreIo,
    writes: std::cell::RefCell<Vec<std::path::PathBuf>>,
    removes: std::cell::RefCell<Vec<std::path::PathBuf>>,
}

impl crate::plan_cmd::store::StoreIo for RecordingIo {
    fn read(&self, path: &std::path::Path) -> anyhow::Result<Option<String>> {
        self.inner.read(path)
    }

    fn list(&self, dir: &std::path::Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
        self.inner.list(dir)
    }

    fn write(
        &self,
        path: &std::path::Path,
        records: &[Record],
        durable: bool,
    ) -> anyhow::Result<()> {
        self.writes.borrow_mut().push(path.to_path_buf());
        self.inner.write(path, records, durable)
    }

    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> anyhow::Result<()> {
        self.inner.rename(from, to)
    }

    fn remove(&self, path: &std::path::Path) -> anyhow::Result<()> {
        self.removes.borrow_mut().push(path.to_path_buf());
        self.inner.remove(path)
    }
}

/// A [`MemStoreIo`](crate::plan_cmd::store::MemStoreIo) that serves one file
/// with a retired raw JSONL line prepended: `Record` has no variant to
/// serialize a legacy `plan` line through [`StoreIo::write`], so the raw line
/// is injected on read.
struct LegacyLineIo {
    inner: crate::plan_cmd::store::MemStoreIo,
    path: std::path::PathBuf,
    legacy: String,
}

impl crate::plan_cmd::store::StoreIo for LegacyLineIo {
    fn read(&self, path: &std::path::Path) -> anyhow::Result<Option<String>> {
        let text = self.inner.read(path)?;
        Ok(if path == self.path {
            text.map(|t| format!("{}{t}", self.legacy))
        } else {
            text
        })
    }

    fn list(&self, dir: &std::path::Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
        self.inner.list(dir)
    }

    fn write(
        &self,
        path: &std::path::Path,
        records: &[Record],
        durable: bool,
    ) -> anyhow::Result<()> {
        self.inner.write(path, records, durable)
    }

    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> anyhow::Result<()> {
        self.inner.rename(from, to)
    }

    fn remove(&self, path: &std::path::Path) -> anyhow::Result<()> {
        self.inner.remove(path)
    }
}

fn phase(n: u32, completion: Option<bool>) -> Record {
    Record::PlanPhase {
        fqn: format!("foo/plan.phase-{n:02}"),
        number: n,
        title: format!("P{n}"),
        deliverable: "D".into(),
        status: "pending".into(),
        completion,
    }
}

fn task_record(n: u32, k: u32, status: &str) -> Record {
    Record::Task {
        fqn: format!("foo/plan.phase-{n:02}.task-{k}"),
        title: format!("T{k}"),
        status: status.into(),
    }
}

fn contains_record(n: u32, k: u32) -> Record {
    Record::Contains {
        from: format!("foo/plan.phase-{n:02}"),
        to: format!("foo/plan.phase-{n:02}.task-{k}"),
        properties: NodeProperties::default(),
    }
}

/// A green [`VerifyInputs`] baseline: one phase with a done task, one planned
/// node realized in the injected snapshot, one resolved feedback item, an
/// empty stamp refusal and an empty spec delta. The verify decision table
/// mutates one input per case from here.
fn verify_inputs_baseline() -> VerifyInputs {
    VerifyInputs {
        project: "foo".into(),
        records: vec![
            phase(1, None),
            contains_record(1, 1),
            task_record(1, 1, "done"),
            Record::PlannedNode {
                fqn: "rust.apg.cache".into(),
                kind: "module".into(),
                name: "cache".into(),
                parent: "rust.apg".into(),
            },
        ],
        present: BTreeSet::from(["rust.apg.cache".to_string()]),
        still_planned: BTreeSet::new(),
        folded_feedback: BTreeMap::from([(
            "foo/feedback-1".to_string(),
            ("resolved".to_string(), Some("sha-1".to_string())),
        )]),
        mirror_feedback: BTreeMap::from([("foo/feedback-1".to_string(), "resolved".to_string())]),
        stamp_gate: GateRefusal {
            missing: Vec::new(),
            stale: Vec::new(),
        },
        delta: SpecDelta::default(),
        scanned: BTreeSet::new(),
        planned: BTreeSet::new(),
    }
}

/// These operate on in-memory `Record`/`NodeFile` values (validation,
/// rendering, edge linking, coverage semantics).
mod unit {
    use super::*;
    use crate::artifacts::stamp::relevant_set::StampName;
    use crate::plan_cmd::render::{staged_flow_stage, task_op_edge};
    use crate::plan_cmd::store::{MemStoreIo, ProgressRecord, StoreIo, bucket_records};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// The whole-branch-delta fixture adapter: with no pre-existing spec the
    /// branch spec IS the delta (law clause 5), so every solution node's
    /// `implemented-by` target is an ADDED claim and a solution node with no
    /// claim becomes a `no_claims` entry. The explicit added/removed/re-pointed
    /// deltas are exercised by the delta unit tests below; the merge-base git
    /// compare by the e2e tier.
    fn delta_from_solution_nodes(nodes: &[crate::layers::NodeFile]) -> SpecDelta {
        let mut added_claims: BTreeSet<(String, String)> = BTreeSet::new();
        // In a whole-branch delta every branch-tip claim is BOTH an added claim
        // (arm (a)) and a surviving claim (arm (c), the deletion-drift input).
        let mut surviving_claims: BTreeSet<(String, String)> = BTreeSet::new();
        let mut no_claims: BTreeSet<String> = BTreeSet::new();
        for n in nodes {
            if n.layer != "solution"
                || !["system", "container", "component"].contains(&n.node_type.as_str())
            {
                continue;
            }
            let fqn = crate::layers::fqn(crate::layers::Layer::Solution, &n.node_type, &n.name);
            let claims: Vec<&str> = n
                .out
                .iter()
                .filter(|e| e.kind == "implemented-by")
                .map(|e| e.target.as_str())
                .collect();
            if claims.is_empty() {
                no_claims.insert(fqn);
            } else {
                for c in claims {
                    added_claims.insert((fqn.clone(), c.to_string()));
                    surviving_claims.insert((fqn.clone(), c.to_string()));
                }
            }
        }
        SpecDelta {
            added_claims: added_claims.into_iter().collect(),
            removed_claims: Vec::new(),
            surviving_claims: surviving_claims.into_iter().collect(),
            surviving_details_claims: Vec::new(),
            no_claims: no_claims.into_iter().collect(),
        }
    }

    /// A phase's task list groups each line under the Agent its `assigned-to`
    /// edge names (`**agent.<stem>**`), with a task carrying no assignment under
    /// `**unassigned**`. Each task renders its title, checkbox status and one
    /// indented line per operation edge, a rename/move folding in its `->`
    /// destination; no owning-kind or tier wording appears.
    #[test]
    fn render_phase_tasks_lists_title_status_and_edges() {
        let task_fqn = "foo/plan.phase-01.task-1";
        let unassigned_fqn = "foo/plan.phase-01.task-2";
        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: task_fqn.into(),
                properties: NodeProperties::default(),
            },
            // The first task's assignment selects its group heading.
            Record::AssignedTo {
                from: task_fqn.into(),
                to: "agent.implementer".into(),
            },
            // A second task with no `assigned-to` edge renders unassigned.
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: unassigned_fqn.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: unassigned_fqn.into(),
                title: "U".into(),
                status: "done".into(),
            },
        ];
        // One shared task fixture carrying two operation edges: a struct
        // modify and a module rename (the latter folds in its `->`
        // destination). `task_recs` pins the task FQN and title, so both calls
        // extend the same task.
        records.extend(task_recs("struct", "modifies", "github.com/x/y.Store", ""));
        records.extend(task_recs(
            "module",
            "renames",
            "rust.apg.old",
            "rust.apg.new",
        ));

        let out = render_phase_tasks(&records, "foo/plan.phase-01", &BTreeMap::new());
        // Tasks group under their Agent heading; the assignment-less task falls
        // back to `**unassigned**`.
        let assigned = out.find("**agent.implementer**\n").expect(&out);
        let unassigned = out.find("**unassigned**\n").expect(&out);
        assert!(assigned < unassigned, "{out}");
        // Each task line carries its title and checkbox status.
        assert!(
            out.contains("- [ ] `foo/plan.phase-01.task-1` — T"),
            "{out}"
        );
        assert!(
            out.contains("- [x] `foo/plan.phase-01.task-2` — U"),
            "{out}"
        );
        // Each operation edge renders as one indented line.
        assert!(
            out.contains("  - struct modify `github.com/x/y.Store`"),
            "{out}"
        );
        assert!(
            out.contains("  - module rename `rust.apg.old` -> `rust.apg.new`"),
            "{out}"
        );
        // No owning-kind or tier wording remains in the render.
        assert!(!out.contains("**source**"), "{out}");
        assert!(!out.contains("**test**"), "{out}");
        // The section opens with the phase's review state and its derived
        // stage position: no implementation-phase stamp is present here, so the
        // render reads `review: none` and the stage is `plan` with the
        // done/total task count and no outstanding feedback.
        assert!(out.contains("review: none\n"), "{out}");
        assert!(
            out.contains("stage: plan — 1/2 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// The phase section's review/stage lines read the phase's valid
    /// `review:implementation-phase-<n>` stamp evidence, its task statuses and
    /// its outstanding (not `resolved`) feedback: a stamped phase with tasks
    /// not yet done is at `implement`, while every task done is at
    /// `implementation review`. Only unresolved feedback is counted.
    #[test]
    fn render_phase_tasks_reports_review_state_and_stage_position() {
        let mixed_phase = "foo/plan.phase-02";
        let done_task = "foo/plan.phase-02.task-1";
        let open_task = "foo/plan.phase-02.task-2";
        let complete_phase = "foo/plan.phase-03";
        let complete_task = "foo/plan.phase-03.task-1";
        let records = vec![
            // A stamp on the phase names its short sha; one task is done and one
            // planned, so the stage is `implement`.
            Record::PlanPhase {
                fqn: mixed_phase.into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Contains {
                from: mixed_phase.into(),
                to: done_task.into(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: mixed_phase.into(),
                to: open_task.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: done_task.into(),
                title: "A".into(),
                status: "done".into(),
            },
            Record::Task {
                fqn: open_task.into(),
                title: "B".into(),
                status: "planned".into(),
            },
            // One outstanding feedback on the phase, one resolved on a task:
            // only the outstanding item is counted.
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "x".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: mixed_phase.into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-2".into(),
                body: "y".into(),
                status: "resolved".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-2".into(),
                to: done_task.into(),
            },
            // A stamped phase whose every task is done sits at
            // `implementation review`.
            Record::PlanPhase {
                fqn: complete_phase.into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Contains {
                from: complete_phase.into(),
                to: complete_task.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: complete_task.into(),
                title: "C".into(),
                status: "done".into(),
            },
        ];

        let stamps = BTreeMap::from([
            (2u32, "deadbeefcafebabe".to_string()),
            (3u32, "0123456789abcdef".to_string()),
        ]);
        let mixed = render_phase_tasks(&records, mixed_phase, &stamps);
        assert!(mixed.contains("review: deadbeef\n"), "{mixed}");
        assert!(
            mixed.contains("stage: implement — 1/2 tasks done, 1 outstanding feedback\n"),
            "{mixed}"
        );

        let complete = render_phase_tasks(&records, complete_phase, &stamps);
        assert!(complete.contains("review: 01234567\n"), "{complete}");
        assert!(
            complete.contains(
                "stage: implementation review — 1/1 tasks done, 0 outstanding feedback\n"
            ),
            "{complete}"
        );
    }

    /// A cancelled-out phase is terminal in the task-list stage exactly like a
    /// done one: every task `cancelled` under a present implementation-phase
    /// stamp reaches `implementation review`, never `implement`.
    #[test]
    fn render_phase_tasks_stages_an_all_cancelled_phase_at_implementation_review() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "cancelled".into();
            }
        }
        let stamps = stamp_map(1);
        let out = render_phase_tasks(&records, "foo/plan.phase-01", &stamps);
        assert!(
            out.contains("stage: implementation review — 1/1 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// With no implementation-phase stamp the stage stays `plan` however many
    /// tasks are terminal — a cancelled-out phase has not left plan review yet.
    #[test]
    fn render_phase_tasks_stages_an_unreviewed_all_cancelled_phase_at_plan() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "cancelled".into();
            }
        }
        let out = render_phase_tasks(&records, "foo/plan.phase-01", &BTreeMap::new());
        assert!(out.contains("review: none\n"), "{out}");
        assert!(
            out.contains("stage: plan — 1/1 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// `cancelled` counts as terminal beside `done`: a phase mixing a `done`, a
    /// `cancelled` and a still-`planned` task under a present
    /// implementation-phase stamp sits at `implement` with two of three
    /// counted, never at `implementation review`.
    #[test]
    fn render_phase_tasks_stages_a_mixed_phase_at_implement() {
        let phase = "foo/plan.phase-01";
        let mut records = vec![Record::PlanPhase {
            fqn: phase.into(),
            number: 1,
            title: "P".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            completion: None,
        }];
        for (k, status) in [(1, "done"), (2, "cancelled"), (3, "planned")] {
            let fqn = format!("{phase}.task-{k}");
            records.push(Record::Contains {
                from: phase.into(),
                to: fqn.clone(),
                properties: NodeProperties::default(),
            });
            records.push(Record::Task {
                fqn,
                title: format!("T{k}"),
                status: status.into(),
            });
        }
        let stamps = stamp_map(1);
        let out = render_phase_tasks(&records, phase, &stamps);
        assert!(
            out.contains("stage: implement — 2/3 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// Each phase's task list renders ordered by the numeric index parsed from
    /// the task FQN, not by the phase's `Contains` record order or the FQN's
    /// string order. The two-digit boundary (`task-10` after `task-9`) is the
    /// discriminator: "task-10" sorts before "task-9" lexicographically, so a
    /// string-ordered list would fail here.
    #[test]
    fn render_phase_tasks_orders_tasks_numerically() {
        let phase = "foo/plan.phase-01";
        let mut records = vec![Record::PlanPhase {
            fqn: phase.into(),
            number: 1,
            title: "P".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            completion: None,
        }];
        // Deliberately out of order, with `task-10` listed before `task-9`.
        for (k, title) in [(10, "T10"), (2, "T2"), (9, "T9"), (1, "T1")] {
            let fqn = format!("{phase}.task-{k}");
            records.push(Record::Contains {
                from: phase.into(),
                to: fqn.clone(),
                properties: NodeProperties::default(),
            });
            records.push(Record::Task {
                fqn,
                title: title.into(),
                status: "planned".into(),
            });
        }

        let out = render_phase_tasks(&records, phase, &BTreeMap::new());
        let pos = |k: u32| {
            let needle = format!("- [ ] `{phase}.task-{k}`");
            out.find(&needle)
                .unwrap_or_else(|| panic!("task-{k} missing from render: {out}"))
        };
        assert!(pos(1) < pos(2), "{out}");
        assert!(pos(2) < pos(9), "{out}");
        assert!(pos(9) < pos(10), "{out}");
    }

    /// A task FQN whose tail carries no numeric `.task-<k>` index is a named
    /// error from the checked render — never silently ordered last. Both a
    /// non-numeric index and a missing `.task-` segment name the offending FQN
    /// (and, for the former, the bad index value).
    #[test]
    fn render_phase_tasks_checked_errors_on_unparseable_task_index() {
        let phase = "foo/plan.phase-01";
        let records = |task_fqn: &str| {
            vec![
                Record::PlanPhase {
                    fqn: phase.into(),
                    number: 1,
                    title: "P".into(),
                    deliverable: "D".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Contains {
                    from: phase.into(),
                    to: task_fqn.into(),
                    properties: NodeProperties::default(),
                },
                Record::Task {
                    fqn: task_fqn.into(),
                    title: "T".into(),
                    status: "planned".into(),
                },
            ]
        };

        // A non-numeric index names the FQN and the offending value.
        let non_numeric = "foo/plan.phase-01.task-xyz";
        let err = crate::plan_cmd::render::render_phase_tasks_checked(
            &records(non_numeric),
            phase,
            &BTreeMap::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(non_numeric), "{err}");
        assert!(err.contains("`xyz`"), "{err}");

        // A task FQN with no `.task-<k>` segment names the FQN.
        let no_segment = "foo/plan.phase-01.badtask";
        let err = crate::plan_cmd::render::render_phase_tasks_checked(
            &records(no_segment),
            phase,
            &BTreeMap::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(no_segment), "{err}");
        assert!(err.contains(".task-<k>"), "{err}");
    }

    /// The phase's task lookup keys on the record's own FQN, not a `{n:02}`
    /// reconstruction of its number: a phase at `foo/plan.phase-7` (number 7,
    /// no zero padding) renders its tasks, while the padded `foo/plan.phase-07`
    /// names no `Contains` record and renders none.
    #[test]
    fn render_phase_tasks_uses_the_record_fqn_not_a_padded_reconstruction() {
        let fqn = "foo/plan.phase-7";
        let task_fqn = "foo/plan.phase-7.task-1";
        let records = vec![
            Record::PlanPhase {
                fqn: fqn.into(),
                number: 7,
                title: "P7".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Contains {
                from: fqn.into(),
                to: task_fqn.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: task_fqn.into(),
                title: "T".into(),
                status: "planned".into(),
            },
        ];

        let own = render_phase_tasks(&records, fqn, &BTreeMap::new());
        assert!(own.contains(&format!("- [ ] `{task_fqn}`")), "{own}");

        // The old `<project>/plan.phase-{n:02}` form is a different FQN: no
        // `Contains` edge names it, so no task renders.
        let padded = render_phase_tasks(&records, "foo/plan.phase-07", &BTreeMap::new());
        assert!(!padded.contains(task_fqn), "{padded}");
        assert!(padded.contains("0/0 tasks done"), "{padded}");
    }

    /// Pure semantics of the delta-scoped coverage decision over a task's
    /// operation edges. A task touches each operation edge's target: a
    /// `creates`, `modifies` or `deletes` covers a claim at its target, and a
    /// `renames`/`moves` covers its live source AND its `target` destination.
    /// One task may carry several operation edges, so two distinct
    /// destinations are BOTH covered (no last-wins slot). A target-less task
    /// (no operation edge) covers nothing. FQNs compare by language-agnostic
    /// identity, so a rooted target covers a bare claim and the reverse. With
    /// no pre-existing spec the whole branch spec is the delta, so every
    /// solution claim is an ADDED claim and a claim-less solution node is a
    /// `no_claims` warning; non-solution nodes are ignored.
    #[test]
    fn coverage_check_reports_gaps_no_claims_and_verb_agnostic_touches() {
        // ONE task carrying every verb's operation edge: `task_recs` emits the
        // task record (dropped on the repeats) plus the verb's edge (and, for
        // renames/moves, the `target` destination).
        let mut records = task_recs("struct", "creates", "github.com/x/y.Gateway", "");
        for recs in [
            task_recs("struct", "modifies", "github.com/x/y.Store", ""),
            task_recs("struct", "deletes", "github.com/x/y.Removed", ""),
            task_recs(
                "struct",
                "renames",
                "github.com/x/y.Old",
                "github.com/x/y.Store2",
            ),
        ] {
            records.extend(recs.into_iter().skip(1));
        }
        // The planned-node declaration is irrelevant to coverage — the creates
        // task's touch is what counts (an implemented-by FQN may still be
        // `status: planned` in the DB, awaiting its creates task).
        records.push(Record::PlannedNode {
            fqn: "github.com/x/y.Gateway".to_string(),
            kind: "struct".to_string(),
            name: "Gateway".to_string(),
            parent: String::new(),
        });
        let nodes = vec![
            // Covered by the creates / modifies / deletes targets.
            nf(
                "solution",
                "system",
                "payments",
                &[("implemented-by", "github.com/x/y.Gateway")],
            ),
            nf(
                "solution",
                "container",
                "api",
                &[("implemented-by", "github.com/x/y.Store")],
            ),
            nf(
                "solution",
                "component",
                "legacy",
                &[("implemented-by", "github.com/x/y.Removed")],
            ),
            // A rename covers its LIVE SOURCE and its `target` destination.
            nf(
                "solution",
                "component",
                "orders",
                &[
                    ("implemented-by", "github.com/x/y.Old"),
                    ("implemented-by", "github.com/x/y.Store2"),
                ],
            ),
            // An untouched implemented-by FQN -> the gap.
            nf(
                "solution",
                "component",
                "reporting",
                &[("implemented-by", "github.com/x/y.Reporting")],
            ),
            // No implemented-by edge -> exempt, reported as a warning.
            nf("solution", "component", "checkout", &[]),
            // Not a solution kind -> ignored entirely.
            nf(
                "solution",
                "person",
                "ops",
                &[("implemented-by", "github.com/x/y.Store")],
            ),
            nf(
                "solution",
                "note",
                "design-note",
                &[("implemented-by", "github.com/x/y.Store")],
            ),
        ];
        // The fixture models the whole-branch delta (no pre-existing spec):
        // every solution claim is an added claim, the claim-less node a
        // `no_claims` warning (the merge-base compare is exercised by the e2e
        // tier). This test is arm (a) only — a `deletes` here is a coverage
        // touch, NOT a deletion-drift case — so clear the surviving set that
        // arm (c) reads; deletion drift has its own tests below.
        let mut delta = delta_from_solution_nodes(&nodes);
        delta.surviving_claims.clear();
        let report = coverage_check(&records, &delta);
        // Only the reporting component's FQN is untouched: Gateway by the
        // creates, Store by the modifies, Removed by the deletes, and Old plus
        // Store2 by the rename's live source and destination.
        assert_eq!(
            report.gaps,
            vec![CoverageGap {
                solution: "solution.component.reporting".to_string(),
                fqn: "github.com/x/y.Reporting".to_string(),
            }]
        );
        assert_eq!(report.no_claims, vec!["solution.component.checkout"]);

        // One task may carry TWO rename/move destinations; BOTH are covered —
        // the touch set inserts every operation edge target, no last-wins slot.
        let mut two_destinations = task_recs(
            "struct",
            "renames",
            "github.com/x/y.OldA",
            "github.com/x/y.NewA",
        );
        two_destinations.extend(
            task_recs(
                "struct",
                "moves",
                "github.com/x/y.OldB",
                "github.com/x/y.NewB",
            )
            .into_iter()
            .skip(1),
        );
        let delta = SpecDelta {
            added_claims: vec![
                (
                    "solution.component.first".to_string(),
                    "github.com/x/y.NewA".to_string(),
                ),
                (
                    "solution.component.second".to_string(),
                    "github.com/x/y.NewB".to_string(),
                ),
            ],
            ..Default::default()
        };
        assert!(
            coverage_check(&two_destinations, &delta).gaps.is_empty(),
            "both destinations of one task's rename/move edge set are covered"
        );

        // A target-less task carries an empty edge set, so it touches nothing:
        // the added claim stays a gap.
        let target_less = task_recs("struct", "creates", "", "");
        assert_eq!(
            target_less.len(),
            1,
            "a target-less task is its record alone: {target_less:?}"
        );
        let delta = SpecDelta {
            added_claims: vec![(
                "solution.component.delta".to_string(),
                "github.com/x/y.Delta".to_string(),
            )],
            ..Default::default()
        };
        assert_eq!(
            coverage_check(&target_less, &delta).gaps,
            vec![CoverageGap {
                solution: "solution.component.delta".to_string(),
                fqn: "github.com/x/y.Delta".to_string(),
            }]
        );

        // Claims and targets compare by language-agnostic identity, so a
        // language-rooted target matches a bare claim and the reverse.
        let rooted_target = task_recs("struct", "creates", "rust.apg.cache", "");
        let bare_claim = SpecDelta {
            added_claims: vec![("solution.system.cache".to_string(), "apg.cache".to_string())],
            ..Default::default()
        };
        assert!(
            coverage_check(&rooted_target, &bare_claim).gaps.is_empty(),
            "a rooted target must cover a bare claim"
        );
        let bare_target = task_recs("struct", "creates", "apg.cache", "");
        let rooted_claim = SpecDelta {
            added_claims: vec![(
                "solution.system.cache".to_string(),
                "rust.apg.cache".to_string(),
            )],
            ..Default::default()
        };
        assert!(
            coverage_check(&bare_target, &rooted_claim).gaps.is_empty(),
            "a bare target must cover a rooted claim"
        );
    }

    /// The coverage gate is language-root agnostic: task targets / rename
    /// destinations may be language-rooted while the delta's `implemented-by`
    /// FQNs are bare (and the reverse) — the identities match, so there are NO
    /// gaps either way.
    #[test]
    fn coverage_identity_tolerates_language_root_on_both_sides() {
        let task = |fqn: &str, verb: &str, target: &str, new_fqn: &str| -> Vec<Record> {
            let mut recs = vec![Record::Task {
                fqn: fqn.to_string(),
                title: "T".to_string(),
                status: "planned".to_string(),
            }];
            let op = match verb {
                "modifies" => Some(Record::StructModify {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                "deletes" => Some(Record::StructDelete {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                "renames" => Some(Record::StructRename {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                "moves" => Some(Record::StructMove {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
                _ => Some(Record::StructCreate {
                    from: fqn.to_string(),
                    to: target.to_string(),
                }),
            };
            recs.extend(op);
            if matches!(verb, "renames" | "moves") && !new_fqn.is_empty() {
                recs.push(Record::Target {
                    from: fqn.to_string(),
                    to: new_fqn.to_string(),
                });
            }
            recs
        };
        // Rooted task targets, BARE delta claims.
        let mut rooted_tasks = task("foo/plan.phase-01.task-1", "modifies", "rust.apg.cache", "");
        rooted_tasks.extend(task(
            "foo/plan.phase-01.task-2",
            "renames",
            "rust.apg.old_mod",
            "rust.apg.new_mod",
        ));
        let bare_delta = SpecDelta {
            added_claims: vec![
                ("solution.system.alpha".to_string(), "apg.cache".to_string()),
                (
                    "solution.system.beta".to_string(),
                    "apg.new_mod".to_string(),
                ),
            ],
            ..Default::default()
        };
        let report = coverage_check(&rooted_tasks, &bare_delta);
        assert!(
            report.gaps.is_empty(),
            "rooted task targets must cover bare implemented-by targets: {:?}",
            report.gaps
        );

        // BARE task targets, ROOTED delta claims (the reverse).
        let mut bare_tasks = task("foo/plan.phase-01.task-1", "modifies", "apg.cache", "");
        bare_tasks.extend(task(
            "foo/plan.phase-01.task-2",
            "renames",
            "apg.old_mod",
            "apg.new_mod",
        ));
        let rooted_delta = SpecDelta {
            added_claims: vec![
                (
                    "solution.system.alpha".to_string(),
                    "rust.apg.cache".to_string(),
                ),
                (
                    "solution.system.beta".to_string(),
                    "rust.apg.new_mod".to_string(),
                ),
            ],
            ..Default::default()
        };
        let report = coverage_check(&bare_tasks, &rooted_delta);
        assert!(
            report.gaps.is_empty(),
            "bare task targets must cover rooted implemented-by targets: {:?}",
            report.gaps
        );
    }

    /// A delta's ADDED, RE-POINTED/CHANGED and REMOVED `implemented-by`
    /// claims each oblige their code FQN to be touched — verb- and
    /// status-agnostic, with a `renames`/`moves` destination (`new_fqn`)
    /// counting, so a removed edge (or a removed solution node) yields a
    /// `deletes`/`modifies` obligation.
    #[test]
    fn coverage_delta_requires_added_changed_and_removed_claims() {
        // A re-pointed edge contributes BOTH ends: the NEW target as an added
        // claim and the OLD target as a removed claim. `service`/`component`
        // are both solution kinds.
        let delta = SpecDelta {
            added_claims: vec![(
                "solution.component.repointed".to_string(),
                "github.com/x/y.New".to_string(),
            )],
            removed_claims: vec![(
                "solution.component.removed".to_string(),
                "github.com/x/y.Old".to_string(),
            )],
            ..Default::default()
        };

        // Nothing touches either claim -> both are gaps, each named by its
        // owning solution node and code FQN.
        let report = coverage_check(&[], &delta);
        assert_eq!(
            report.gaps,
            vec![
                CoverageGap {
                    solution: "solution.component.removed".to_string(),
                    fqn: "github.com/x/y.Old".to_string(),
                },
                CoverageGap {
                    solution: "solution.component.repointed".to_string(),
                    fqn: "github.com/x/y.New".to_string(),
                },
            ]
        );

        // A `renames` destination covers the added claim; a `deletes` covers
        // the removed claim (verb-agnostic).
        let mut records = task_recs(
            "struct",
            "renames",
            "github.com/x/y.Unrelated",
            "github.com/x/y.New",
        );
        records.extend(task_recs("struct", "deletes", "github.com/x/y.Old", ""));
        let report = coverage_check(&records, &delta);
        assert!(report.gaps.is_empty(), "{report:?}");
    }

    /// Coverage is scoped to the merge-base delta, never to spine
    /// reachability: `coverage_check` does not walk the Requirement
    /// ←driven-by— Service ←realises— Component —implemented-by→ code spine. A
    /// delta claim reached by no spine is still required; an unchanged
    /// pre-existing claim is exempt however the spine runs.
    #[test]
    fn coverage_delta_exempts_unchanged_nodes_and_ignores_spine() {
        // The sole claim is an added delta claim reached by no spine.
        let delta = SpecDelta {
            added_claims: vec![(
                "solution.component.delta".to_string(),
                "github.com/x/y.Delta".to_string(),
            )],
            ..Default::default()
        };

        // The only task touches an unrelated FQN: the delta claim is STILL a
        // gap — scope is the delta, not the spine — and nothing imposes an
        // obligation on unchanged code.
        let records = task_recs("struct", "modifies", "github.com/x/y.Unrelated", "");
        let report = coverage_check(&records, &delta);
        assert_eq!(
            report.gaps,
            vec![CoverageGap {
                solution: "solution.component.delta".to_string(),
                fqn: "github.com/x/y.Delta".to_string(),
            }]
        );
        assert!(
            report
                .gaps
                .iter()
                .all(|g| g.fqn != "github.com/x/y.Unchanged"),
            "unchanged pre-existing code must never be a gap: {report:?}"
        );

        // Touching the delta claim clears the claim gap.
        let records = task_recs("struct", "modifies", "github.com/x/y.Delta", "");
        let report = coverage_check(&records, &delta);
        assert!(report.gaps.is_empty(), "{report:?}");
    }

    /// Arm (c) — deletion drift (requirement
    /// `claimed-code-is-reconciled-before-removal`): a plan task's `deletes` of
    /// a code FQN a SURVIVING `implemented-by` claim still names removes code
    /// the branch spec claims, so the claim must be reconciled or repointed in
    /// the same change-set. Every delete kind (module/file/struct/function)
    /// flags the owning solution node and the exact deleted code FQN.
    #[test]
    fn coverage_flags_deletes_of_code_a_surviving_claim_still_names() {
        // Each delete kind removes code a surviving claim still names.
        let cases = [
            ("module", "github.com/x/y.Mod"),
            ("file", "github.com/x/y/file.rs"),
            ("struct", "github.com/x/y.Struct"),
            ("function", "github.com/x/y.Func"),
        ];
        for (kind, deleted) in cases {
            // The branch tip claims `deleted`, so it survives into the delta.
            let nodes = vec![nf(
                "solution",
                "component",
                "owned",
                &[("implemented-by", deleted)],
            )];
            let delta = delta_from_solution_nodes(&nodes);
            assert_eq!(
                delta.surviving_claims,
                vec![("solution.component.owned".to_string(), deleted.to_string())],
                "kind {kind}: the branch tip still claims the deleted code"
            );
            let records = task_recs(kind, "deletes", deleted, "");
            let report = coverage_check(&records, &delta);
            // The `deletes` discharges the delta-added claim's arm (a) touch...
            assert!(report.gaps.is_empty(), "kind {kind}: {:?}", report.gaps);
            // ...but the surviving claim names deleted code: deletion drift.
            assert_eq!(
                report.unreconciled_deletes,
                vec![CoverageGap {
                    solution: "solution.component.owned".to_string(),
                    fqn: deleted.to_string(),
                }],
                "kind {kind}: a surviving claim on a `deletes` target is a gap"
            );
        }
    }

    /// Arm (c) for durable Note `details` claims (requirement
    /// `claimed-code-is-reconciled-before-removal`): a plan task's `deletes` of
    /// a code FQN a SURVIVING Note `details` claim still names is drift,
    /// reported as an `unreconciled_details_deletes` CoverageGap carrying the
    /// Note FQN and the deleted code FQN, distinct from an `implemented-by`
    /// claim (`gaps` stays empty); the entry clears when the delta no longer
    /// carries that surviving details claim.
    #[test]
    fn coverage_flags_deletes_of_code_a_surviving_details_claim_names() {
        let note = "implementation.note.coverage-drift";
        let cases = [
            ("module", "github.com/x/y.Mod"),
            ("file", "github.com/x/y/file.rs"),
            ("struct", "github.com/x/y.Struct"),
            ("function", "github.com/x/y.Func"),
        ];
        for (kind, deleted) in cases {
            // The branch tip's Note still declares the `details` claim, so it
            // survives into the delta.
            let delta = SpecDelta {
                surviving_details_claims: vec![(note.to_string(), deleted.to_string())],
                ..Default::default()
            };
            let report = coverage_check(&task_recs(kind, "deletes", deleted, ""), &delta);
            assert!(
                report.gaps.is_empty(),
                "kind {kind}: a details claim is not an implemented-by claim: {:?}",
                report.gaps
            );
            assert!(
                report.unreconciled_deletes.is_empty(),
                "kind {kind}: {:?}",
                report.unreconciled_deletes
            );
            assert_eq!(
                report.unreconciled_details_deletes,
                vec![CoverageGap {
                    solution: note.to_string(),
                    fqn: deleted.to_string(),
                }],
                "kind {kind}: a surviving details claim on a `deletes` target is a gap"
            );

            // Once the delta carries no surviving details claim on the deleted
            // code, the gap clears.
            let delta = SpecDelta::default();
            let report = coverage_check(&task_recs(kind, "deletes", deleted, ""), &delta);
            assert!(
                report.unreconciled_details_deletes.is_empty(),
                "kind {kind}: a details claim the delta no longer carries must clear: {report:?}"
            );
            assert!(report.gaps.is_empty(), "{report:?}");
        }
    }

    /// Arm (c) clean when the claim is REMOVED in the same delta: the removed
    /// claim is absent from `surviving_claims`, so deleting the code it used to
    /// claim leaves nothing unreconciled.
    #[test]
    fn coverage_clears_deletes_when_the_claim_is_removed_in_the_delta() {
        let deleted = "github.com/x/y.Removed";
        let delta = SpecDelta {
            // The change-set removes the claim (a removed edge or a removed
            // solution node): it no longer survives at the branch tip.
            removed_claims: vec![("solution.component.legacy".to_string(), deleted.to_string())],
            surviving_claims: Vec::new(),
            ..Default::default()
        };
        let report = coverage_check(&task_recs("struct", "deletes", deleted, ""), &delta);
        assert!(
            report.unreconciled_deletes.is_empty(),
            "a removed claim must not be a deletion-drift gap: {report:?}"
        );
        // The removed claim remains an arm (a) obligation the `deletes`
        // discharges, so the delta decision is fully clean.
        assert!(report.gaps.is_empty(), "{report:?}");
    }

    /// Arm (c) clean when the claim is REPOINTED in the same delta: the claim
    /// now names the replacement code, so the deleted FQN is not a surviving
    /// claim and there is no deletion drift.
    #[test]
    fn coverage_clears_deletes_when_the_claim_is_repointed_in_the_delta() {
        let deleted = "github.com/x/y.Removed";
        let replacement = "github.com/x/y.Replacement";
        let delta = SpecDelta {
            // A re-pointed edge: the OLD target is removed, the NEW target is
            // added, and only the NEW target survives into the branch tip.
            added_claims: vec![(
                "solution.component.legacy".to_string(),
                replacement.to_string(),
            )],
            removed_claims: vec![("solution.component.legacy".to_string(), deleted.to_string())],
            surviving_claims: vec![(
                "solution.component.legacy".to_string(),
                replacement.to_string(),
            )],
            ..Default::default()
        };
        // The task deletes the old code and creates its replacement, so both
        // delta claims are touched.
        let mut records = task_recs("struct", "deletes", deleted, "");
        records.extend(
            task_recs("struct", "creates", replacement, "")
                .into_iter()
                .skip(1),
        );
        let report = coverage_check(&records, &delta);
        assert!(
            report.unreconciled_deletes.is_empty(),
            "a repointed claim must not be a deletion-drift gap: {report:?}"
        );
        assert!(report.gaps.is_empty(), "{report:?}");
    }

    /// `realization_candidates` (pure) offers the authored FQN, its identity,
    /// and every `<root>.<identity>` variant — the set whose real realization
    /// satisfies the planned-node gate under either rooting.
    #[test]
    fn realization_candidates_cover_both_rootings() {
        let rooted = realization_candidates("rust.apg.cache");
        assert!(rooted.contains(&"rust.apg.cache".to_string()));
        assert!(rooted.contains(&"apg.cache".to_string()));
        assert!(rooted.contains(&"java.apg.cache".to_string()));
        assert!(!rooted.contains(&"rust.rust.apg.cache".to_string()));

        let bare = realization_candidates("apg.cache");
        assert!(bare.contains(&"apg.cache".to_string()));
        assert!(bare.contains(&"rust.apg.cache".to_string()));
        assert!(bare.contains(&"go.apg.cache".to_string()));
    }

    /// Pure licensing semantics for a `modifies` of a still-planned node
    /// (requirement `planned-node-modifies-is-licensed-by-an-earlier-creates`):
    /// the modify is legal only when another task `creates` the same FQN in a
    /// strictly earlier phase. A missing creator and a same- or later-phase
    /// creator are each a gap naming the target and both phases; an
    /// earlier-phase creator licenses it; and a `modifies` of real
    /// (non-declared) code is outside this gate entirely.
    #[test]
    fn planned_modify_licensing() {
        const TARGET: &str = "rust.apg.cache";
        let phase = |number: u32| Record::PlanPhase {
            fqn: format!("foo/plan.phase-{number:02}"),
            number,
            title: format!("P{number}"),
            deliverable: String::new(),
            status: "pending".into(),
            completion: None,
        };
        let task_fqn = |phase: u32, k: u32| format!("foo/plan.phase-{phase:02}.task-{k}");
        let task = |phase: u32, k: u32| Record::Task {
            fqn: task_fqn(phase, k),
            title: "T".into(),
            status: "planned".into(),
        };
        let creates = |phase: u32, k: u32| Record::FunctionCreate {
            from: task_fqn(phase, k),
            to: TARGET.into(),
        };
        let modifies = |phase: u32, k: u32| Record::FunctionModify {
            from: task_fqn(phase, k),
            to: TARGET.into(),
        };
        let planned = || Record::PlannedNode {
            fqn: TARGET.into(),
            kind: "function".into(),
            name: "cache".into(),
            parent: "rust.apg".into(),
        };

        // 1. No `creates` anywhere: one gap naming the planned target.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            phase(2),
            task(1, 1),
            modifies(1, 1),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains(TARGET), "{gaps:?}");
        assert!(gaps[0].contains("no plan task `creates` it"), "{gaps:?}");

        // 2. A `creates` in the SAME phase is not strictly earlier -> a gap.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            task(1, 1),
            modifies(1, 1),
            task(1, 2),
            creates(1, 2),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("strictly earlier"), "{gaps:?}");
        assert!(gaps[0].contains("is in phase 1"), "{gaps:?}");

        // 3. A `creates` in a LATER phase -> a gap naming both phases.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            phase(2),
            task(1, 1),
            modifies(1, 1),
            task(2, 1),
            creates(2, 1),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!(gaps[0].contains("phase 1)"), "{gaps:?}");
        assert!(gaps[0].contains("is in phase 2"), "{gaps:?}");

        // 4. A `creates` in an EARLIER phase licenses the modify.
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            phase(2),
            task(1, 1),
            creates(1, 1),
            task(2, 1),
            modifies(2, 1),
            planned(),
        ]);
        assert!(gaps.is_empty(), "{gaps:?}");

        // 5. A `modifies` whose target is not a declared planned node is real
        // code — outside this gate, untouched.
        let gaps = planned_modify_licensing_gaps(&[phase(1), task(1, 1), modifies(1, 1)]);
        assert!(gaps.is_empty(), "{gaps:?}");

        // Repeated identical edges collapse to one gap (sorted, deduplicated).
        let gaps = planned_modify_licensing_gaps(&[
            phase(1),
            task(1, 1),
            modifies(1, 1),
            modifies(1, 1),
            planned(),
        ]);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
    }

    /// A removed target's Feedback record is deleted with it — its `Reviews`
    /// edge goes in the same pass (feedback-follows-its-target) — while a Note
    /// whose only `Details` attachment was the removed node is still
    /// garbage-collected.
    #[test]
    fn cascade_remove_deletes_feedback_records_and_gc_notes() {
        let removed = "foo/plan.phase-01.task-1".to_string();
        let mut records = vec![
            Record::Task {
                fqn: removed.clone(),
                title: "T1".into(),
                status: "planned".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "needs work".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: removed.clone(),
            },
            // A Note attached only to the removed task -> orphaned.
            Record::Note {
                fqn: "foo/plan.note-1".into(),
                body: "orphan".into(),
                kind: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Details {
                from: "foo/plan.note-1".into(),
                to: removed.clone(),
                properties: NodeProperties::default(),
            },
            // A Note attached to a surviving record -> kept.
            Record::Note {
                fqn: "foo/plan.note-2".into(),
                body: "keep".into(),
                kind: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Details {
                from: "foo/plan.note-2".into(),
                to: "foo/plan.phase-01".into(),
                properties: NodeProperties::default(),
            },
        ];
        cascade_remove(&mut records, std::slice::from_ref(&removed));

        // The task is gone...
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::Task { fqn, .. } if fqn == &removed)),
            "{records:?}"
        );
        // ...and so does the Feedback record that reviewed it, together with its
        // Reviews reference (feedback dies with its target).
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::Feedback { fqn, .. } if fqn == "foo/feedback-1"
            )),
            "{records:?}"
        );
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::Reviews { from, .. } if from == "foo/feedback-1"
            )),
            "{records:?}"
        );
        // The orphaned Note (and its Details edge) is GC'd; the attached one
        // survives with its edge intact.
        assert!(
            !records
                .iter()
                .any(|r| matches!(r, Record::Note { fqn, .. } if fqn == "foo/plan.note-1")),
            "{records:?}"
        );
        assert!(
            !records.iter().any(|r| matches!(
                r,
                Record::Details { from, .. } if from == "foo/plan.note-1"
            )),
            "{records:?}"
        );
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Details { from, to, .. }
                if from == "foo/plan.note-2" && to == "foo/plan.phase-01"
        )));
    }

    /// A minimal two-phase plan: phase 1 has one task with a `FileModify`
    /// operation, phase 2 gates phase 1 and carries its own task. Pure
    /// in-memory `Record` values — no I/O.
    fn review_fixture() -> Vec<Record> {
        vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D1".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-01.task-1".into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "T1".into(),
                status: "planned".into(),
            },
            Record::FileModify {
                from: "foo/plan.phase-01.task-1".into(),
                to: "src/a.rs".into(),
            },
            Record::Contains {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-02.task-1".into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-02.task-1".into(),
                title: "T2".into(),
                status: "planned".into(),
            },
        ]
    }

    /// Index of the first fixture record matching `pred`.
    fn find(records: &[Record], pred: impl Fn(&Record) -> bool) -> usize {
        records
            .iter()
            .position(pred)
            .expect("fixture record present")
    }

    /// The valid implementation-phase stamp evidence naming one phase: the map
    /// a current `review:implementation-phase-<n>` stamp folds to, and the input
    /// both `phase_completion` and the render take.
    fn stamp_map(phase: u32) -> BTreeMap<u32, String> {
        BTreeMap::from([(phase, "0123456789abcdef".to_string())])
    }

    /// `phase_completion` is `Ok(())` — the empty reason set — when the phase
    /// owns a non-empty task set, every task is `done` or `cancelled`, the
    /// phase carries a valid `review:implementation-phase-<n>` stamp, and zero
    /// open Feedback reviews the phase or its tasks (the caller-supplied
    /// `blocking` set with nothing in it adds no reason).
    #[test]
    fn phase_completion_accepts_an_all_done_phase() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "done".into();
            }
        }
        let stamps = stamp_map(1);
        assert_eq!(
            phase_completion(&records, &BTreeSet::new(), &stamps, 1),
            Ok(())
        );
    }

    /// `cancelled` is terminal exactly like `done`: an abandoned-out phase
    /// with a non-empty task set, every task `cancelled` or `done`, a valid
    /// `review:implementation-phase-<n>` stamp and zero open Feedback (the
    /// caller-supplied `blocking` set empty) is complete.
    #[test]
    fn phase_completion_accepts_a_cancelled_only_phase() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "cancelled".into();
            }
        }
        let stamps = stamp_map(1);
        assert_eq!(
            phase_completion(&records, &BTreeSet::new(), &stamps, 1),
            Ok(())
        );
    }

    /// A stamp that is no longer current is absent from the evidence map — the
    /// gate drops a recorded `review:implementation-phase-<n>` whose sha no
    /// longer recomputes — so the all-done phase is unfinished and refuses
    /// naming the missing stamp.
    #[test]
    fn phase_completion_refuses_a_stale_review() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "done".into();
            }
        }
        let err = phase_completion(&records, &BTreeSet::new(), &BTreeMap::new(), 1).unwrap_err();
        assert_eq!(
            err,
            vec!["phase 1 has no `review:implementation-phase-1` stamp".to_string()]
        );
    }

    /// A phase whose `Contains`-derived task set is empty is never complete,
    /// even when its implementation-phase stamp is present.
    #[test]
    fn phase_completion_refuses_a_zero_task_phase() {
        let records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: "D1".into(),
            status: "pending".into(),
            completion: None,
        }];
        let stamps = stamp_map(1);
        let err = phase_completion(&records, &BTreeSet::new(), &stamps, 1).unwrap_err();
        assert_eq!(
            err,
            vec![
                "phase 1 has no tasks — a phase whose task set is empty is never complete"
                    .to_string()
            ]
        );
    }

    /// Only a `Reviews` item the caller's `blocking` set names blocks; an
    /// item on the phase outside that set (a resolved one) is no reason.
    #[test]
    fn phase_completion_refuses_unresolved_phase_feedback() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "done".into();
            }
        }
        let stamps = stamp_map(1);
        records.extend([
            Record::Reviews {
                from: "foo/feedback-phase".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Reviews {
                from: "foo/feedback-resolved".into(),
                to: "foo/plan.phase-01".into(),
            },
        ]);
        let blocking: BTreeSet<String> = ["foo/feedback-phase".to_string()].into();
        let err = phase_completion(&records, &blocking, &stamps, 1).unwrap_err();
        assert_eq!(
            err,
            vec!["feedback `foo/feedback-phase` blocks phase 1".to_string()]
        );
    }

    /// An unresolved item reviewing one of the phase's tasks blocks it just
    /// like a phase-scoped item — the task set the reason is derived over is
    /// the same `Contains`-derived one the terminal-status check reads.
    #[test]
    fn phase_completion_refuses_unresolved_task_feedback() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "done".into();
            }
        }
        let stamps = stamp_map(1);
        records.push(Record::Reviews {
            from: "foo/feedback-task".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        let blocking: BTreeSet<String> = ["foo/feedback-task".to_string()].into();
        let err = phase_completion(&records, &blocking, &stamps, 1).unwrap_err();
        assert_eq!(
            err,
            vec!["feedback `foo/feedback-task` blocks phase 1".to_string()]
        );
    }

    /// The stored latch short-circuits every derived condition: a phase with no
    /// tasks, no stamp and an unresolved `Feedback` on it fails all three
    /// reasons unlatched, and reads complete the moment it carries its latch.
    #[test]
    fn phase_completion_accepts_a_latched_phase_with_every_condition_failing() {
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D1".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Reviews {
                from: "foo/feedback-phase".into(),
                to: "foo/plan.phase-01".into(),
            },
        ];
        let blocking: BTreeSet<String> = ["foo/feedback-phase".to_string()].into();
        // Unlatched, all three derived conditions fail at once.
        assert_eq!(
            phase_completion(&records, &blocking, &BTreeMap::new(), 1),
            Err(vec![
                "phase 1 has no tasks — a phase whose task set is empty is never complete"
                    .to_string(),
                "phase 1 has no `review:implementation-phase-1` stamp".to_string(),
                "feedback `foo/feedback-phase` blocks phase 1".to_string(),
            ])
        );

        let mut latched = records;
        let p1 = find(&latched, |r| {
            matches!(r, Record::PlanPhase { number: 1, .. })
        });
        if let Record::PlanPhase { completion, .. } = &mut latched[p1] {
            *completion = Some(true);
        }
        assert_eq!(
            phase_completion(&latched, &blocking, &BTreeMap::new(), 1),
            Ok(())
        );
    }

    /// The `PlanPhase` record carries no review column. An older JSONL line
    /// that still carries `review_status` and `reviewed_revision` loads with
    /// both ignored and re-serialises with neither, so a store written before
    /// the retirement stays readable and is never written back carrying the
    /// retired keys.
    #[test]
    fn plan_phase_record_loads_an_older_review_line_without_reserialising_it() {
        // A retired line: the two review keys are unknown to the record now,
        // and serde loads it anyway.
        let old: Record = serde_json::from_str(
            r#"{"type":"plan_phase","fqn":"foo/plan.phase-01","number":1,"title":"P1","deliverable":"D1","status":"pending","review_status":"green","reviewed_revision":"abc123"}"#,
        )
        .unwrap();
        assert!(
            matches!(&old, Record::PlanPhase { number: 1, .. }),
            "{old:?}"
        );

        // The record writes no review key.
        let wire = serde_json::to_string(&old).unwrap();
        assert!(!wire.contains("review_status"), "{wire}");
        assert!(!wire.contains("reviewed_revision"), "{wire}");
    }

    /// `ProgressRecord` round-trips through serde unchanged.
    #[test]
    fn progress_record_serde_round_trips_fqn_and_status() {
        let rec = ProgressRecord {
            fqn: "foo/plan.phase-01.task-1".into(),
            status: "done".into(),
        };
        let json = serde_json::to_string(&rec).unwrap();
        assert_eq!(serde_json::from_str::<ProgressRecord>(&json).unwrap(), rec);
    }

    /// The serialized form carries exactly the two keys, in declaration order.
    #[test]
    fn progress_record_serializes_exact_keys() {
        let rec = ProgressRecord {
            fqn: "foo/plan.phase-01.task-1".into(),
            status: "planned".into(),
        };
        assert_eq!(
            serde_json::to_string(&rec).unwrap(),
            r#"{"fqn":"foo/plan.phase-01.task-1","status":"planned"}"#
        );
    }

    /// A full status-bearing task line reads down to `(fqn, status)`; the
    /// `type` and `title` fields are ignored (no `deny_unknown_fields`).
    #[test]
    fn progress_record_reads_a_full_task_line() {
        let rec: ProgressRecord = serde_json::from_str(
            r#"{"type":"task","fqn":"foo/plan.phase-01.task-1","title":"Do the thing","status":"done"}"#,
        )
        .unwrap();
        assert_eq!(
            rec,
            ProgressRecord {
                fqn: "foo/plan.phase-01.task-1".into(),
                status: "done".into(),
            }
        );
    }

    /// The four-status task matrix admits exactly the four legal moves —
    /// `planned`→`started`, `planned`→`cancelled`, `started`→`done` and
    /// `started`→`cancelled` — and refuses every other pair, both terminal
    /// statuses included, so an unknown or retired status is no legal source.
    #[test]
    fn task_status_transition_matrix_admits_only_the_four_legal_moves() {
        let statuses = ["planned", "started", "done", "cancelled"];
        let allowed = [
            ("planned", "started"),
            ("planned", "cancelled"),
            ("started", "done"),
            ("started", "cancelled"),
        ];
        for from in statuses {
            for to in statuses {
                assert_eq!(
                    task_status_transition_allowed(from, to),
                    allowed.contains(&(from, to)),
                    "{from}→{to}"
                );
            }
        }
        // The retired `pending` and an absent status are neither source nor
        // destination of a legal move.
        assert!(!task_status_transition_allowed("pending", "started"));
        assert!(!task_status_transition_allowed("", "started"));
    }

    /// The task render reads a status through the shared normaliser and marks
    /// the line three ways: a record carrying no status (the empty string) and
    /// a task stored `planned` both render unchecked, a `done` task ticks its
    /// box, and a terminal `cancelled` task renders the `[-]` marker.
    #[test]
    fn render_phase_tasks_renders_a_planned_status_without_done_check() {
        let phase = "foo/plan.phase-01";
        let mut records = vec![Record::PlanPhase {
            fqn: phase.into(),
            number: 1,
            title: "P".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            completion: None,
        }];
        for (k, status) in [(1, ""), (2, "planned"), (3, "done"), (4, "cancelled")] {
            let fqn = format!("{phase}.task-{k}");
            records.push(Record::Contains {
                from: phase.into(),
                to: fqn.clone(),
                properties: NodeProperties::default(),
            });
            records.push(Record::Task {
                fqn,
                title: format!("T{k}"),
                status: status.into(),
            });
        }
        let out = render_phase_tasks(&records, phase, &BTreeMap::new());
        assert!(
            out.contains("- [ ] `foo/plan.phase-01.task-1` — T1"),
            "{out}"
        );
        assert!(
            out.contains("- [ ] `foo/plan.phase-01.task-2` — T2"),
            "{out}"
        );
        assert!(
            out.contains("- [x] `foo/plan.phase-01.task-3` — T3"),
            "{out}"
        );
        assert!(
            out.contains("- [-] `foo/plan.phase-01.task-4` — T4"),
            "{out}"
        );
    }

    /// The store write splits a flat record set by owning file: a phase's
    /// metadata and edges, a task's definition and edges (status emptied) plus
    /// its progress line, the plan-wide planned bucket, and the companion's
    /// feedback — while a note and a plan-level `Contains` have no store home.
    #[test]
    fn bucket_records_splits_the_store_and_drops_notes_and_plan_level_records() {
        let phase = "foo/plan.phase-01";
        let task = "foo/plan.phase-01.task-2";
        let records = vec![
            Record::PlanPhase {
                fqn: phase.into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Gates {
                from: phase.into(),
                to: "foo/plan.phase-02".into(),
            },
            Record::Contains {
                from: "foo/plan".into(),
                to: phase.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: task.into(),
                title: "T".into(),
                status: "done".into(),
            },
            Record::AssignedTo {
                from: task.into(),
                to: "agent.implementer".into(),
            },
            Record::Contains {
                from: phase.into(),
                to: task.into(),
                properties: NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "rust.apg.cache".into(),
                kind: "module".into(),
                name: "cache".into(),
                parent: "rust.apg".into(),
            },
            Record::Contains {
                from: "rust.apg".into(),
                to: "rust.apg.cache".into(),
                properties: NodeProperties::default(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: phase.into(),
            },
            Record::Note {
                fqn: "foo/plan.note-1".into(),
                body: "b".into(),
                kind: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Details {
                from: "foo/plan.note-1".into(),
                to: "rust.apg.cache".into(),
                properties: NodeProperties::default(),
            },
        ];

        let buckets = bucket_records("foo", &records);

        // Phase file: PlanPhase + Gates + the phase→task Contains.
        let phase_bucket = &buckets.phases[&1];
        assert_eq!(phase_bucket.len(), 3);
        assert!(matches!(phase_bucket[0], Record::PlanPhase { .. }));
        assert_eq!(buckets.phases.len(), 1);

        // Task file: the Task definition with its status emptied, plus its
        // assigned-to edge.
        let task_bucket = &buckets.tasks[&1];
        assert_eq!(task_bucket.len(), 2);
        assert!(matches!(
            &task_bucket[0],
            Record::Task { status, .. } if status.is_empty()
        ));
        assert!(matches!(&task_bucket[1], Record::AssignedTo { .. }));

        // Progress: one status-bearing task record, title repeated.
        assert_eq!(buckets.progress.len(), 1);
        match &buckets.progress[0] {
            Record::Task { fqn, title, status } => {
                assert_eq!(fqn, task);
                assert_eq!(title, "T");
                assert_eq!(status, "done");
            }
            other => panic!("unexpected progress record {other:?}"),
        }

        // Planned: the node plus its containment Contains only.
        assert_eq!(buckets.planned.len(), 2);
        assert!(matches!(buckets.planned[0], Record::PlannedNode { .. }));

        // Companion: Feedback + Reviews only.
        assert_eq!(buckets.companion.len(), 2);
        assert!(matches!(buckets.companion[0], Record::Feedback { .. }));
        assert!(matches!(buckets.companion[1], Record::Reviews { .. }));
    }

    /// `feedback_gate` blocks a folded `open` item (no trusted sha) and names
    /// it in the returned blocker set.
    #[test]
    fn feedback_gate_blocks_open_folded_item() {
        let blocked = feedback_gate(
            &BTreeMap::from([("foo/feedback-1".to_string(), ("open".to_string(), None))]),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(blocked, vec!["foo/feedback-1"]);
    }

    /// An `actioned` folded item blocks exactly like `open`.
    #[test]
    fn feedback_gate_blocks_actioned_folded_item() {
        let blocked = feedback_gate(
            &BTreeMap::from([("foo/feedback-1".to_string(), ("actioned".to_string(), None))]),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(blocked, vec!["foo/feedback-1"]);
    }

    /// The gate judges derived status only: a folded `resolved` item passes
    /// whatever the target's content sha, and the folded log outranks a stale
    /// mirror status for the same item.
    #[test]
    fn feedback_gate_passes_resolved_item_at_the_current_sha() {
        let item = "foo/feedback-1";
        let blocked = feedback_gate(
            &BTreeMap::from([(
                item.to_string(),
                ("resolved".to_string(), Some("sha-now".to_string())),
            )]),
            // A folded item is decided by the log above; a stale mirror `open`
            // for the same item must not block.
            &BTreeMap::from([(item.to_string(), "open".to_string())]),
            &BTreeMap::from([(item.to_string(), "sha-now".to_string())]),
        );
        assert!(blocked.is_empty(), "unexpected blockers: {blocked:?}");
    }

    /// The gate judges derived status only: a folded `resolved` item whose
    /// trusted resolve sha predates the target's moved recomputed sha still
    /// passes, because the sha pair is audit evidence and not a gate input.
    #[test]
    fn feedback_gate_passes_resolved_item_behind_the_moved_target_sha() {
        let item = "foo/feedback-1";
        let blocked = feedback_gate(
            &BTreeMap::from([(
                item.to_string(),
                ("resolved".to_string(), Some("sha-at-resolve".to_string())),
            )]),
            &BTreeMap::new(),
            &BTreeMap::from([(item.to_string(), "sha-moved".to_string())]),
        );
        assert!(blocked.is_empty(), "unexpected blockers: {blocked:?}");
    }

    /// An item absent from `folded` (no `feedback-opened` event) falls back to
    /// its transient mirror status: `open` and `actioned` block, sorted.
    #[test]
    fn feedback_gate_blocks_eventless_mirror_open_or_actioned() {
        let blocked = feedback_gate(
            &BTreeMap::new(),
            &BTreeMap::from([
                ("foo/feedback-b".to_string(), "actioned".to_string()),
                ("foo/feedback-a".to_string(), "open".to_string()),
            ]),
            &BTreeMap::new(),
        );
        assert_eq!(blocked, vec!["foo/feedback-a", "foo/feedback-b"]);
    }

    /// The gate judges derived status only: a mirror `resolved` item with no
    /// opened event passes whatever the target sha, because it predates the
    /// event log.
    #[test]
    fn feedback_gate_passes_eventless_mirror_resolved_item() {
        let item = "foo/feedback-1";
        let blocked = feedback_gate(
            &BTreeMap::new(),
            &BTreeMap::from([(item.to_string(), "resolved".to_string())]),
            &BTreeMap::from([(item.to_string(), "sha-after".to_string())]),
        );
        assert!(blocked.is_empty(), "unexpected blockers: {blocked:?}");
    }

    /// `staged_flow_stage` derives the canonical staged-flow stage from the
    /// branch's review stamps, the plan store's records and the
    /// `apg/layers/global/**` delta flag: no change-set data is `None`; the
    /// spec tier reviews progress 1 Requirements → 2 Domain → 3 Solution →
    /// 4 Plan Skeleton (all spec reviews current with no plan data); plan
    /// state floors the stage at 4 (phase or planned node), 5 (task) or 6
    /// (started/done task or latched phase); and an open delta-triggered
    /// constraints tier (`global_touched` with no current `review:global`)
    /// reads the unnumbered first tier as 1 Requirements.
    #[test]
    fn staged_flow_stage_derives_the_cycle_stages_and_delta_triggered_constraints() {
        let phase = |completion: Option<bool>| Record::PlanPhase {
            fqn: "demo/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            completion,
        };
        let task = |status: &str| Record::Task {
            fqn: "demo/plan.phase-01.task-1".into(),
            title: "T1".into(),
            status: status.into(),
        };
        let planned = Record::PlannedNode {
            fqn: "demo.Store".into(),
            kind: "struct".into(),
            name: "Store".into(),
            parent: "demo".into(),
        };

        // No review stamp and no plan data: no stage at all.
        assert_eq!(staged_flow_stage(&[], &[], false), None);

        // Spec progression: a predecessor's current review advances the stage
        // past it; stamp order is irrelevant.
        assert_eq!(
            staged_flow_stage(&[StampName::Global], &[], false),
            Some((1, "Requirements"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::Requirements], &[], false),
            Some((2, "Domain"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::Requirements, StampName::Domain], &[], false),
            Some((3, "Solution"))
        );
        assert_eq!(
            staged_flow_stage(
                &[
                    StampName::Solution,
                    StampName::Global,
                    StampName::Domain,
                    StampName::Requirements,
                ],
                &[],
                false,
            ),
            Some((4, "Plan Skeleton"))
        );

        // Delta-triggered constraints tier: with `apg/layers/global/**`
        // touched and `review:global` not current, the work stands at 1
        // Requirements; a current `review:global` closes it.
        assert_eq!(
            staged_flow_stage(&[StampName::Requirements, StampName::Solution], &[], true),
            Some((1, "Requirements"))
        );
        assert_eq!(
            staged_flow_stage(&[], &[phase(None)], true),
            Some((1, "Requirements"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::Global, StampName::Requirements], &[], true),
            Some((2, "Domain"))
        );

        // Plan state floors: phase or planned node → 4, task → 5,
        // started/done task or latched phase → 6.
        assert_eq!(
            staged_flow_stage(&[], &[phase(None)], false),
            Some((4, "Plan Skeleton"))
        );
        assert_eq!(
            staged_flow_stage(&[], std::slice::from_ref(&planned), false),
            Some((4, "Plan Skeleton"))
        );
        assert_eq!(
            staged_flow_stage(&[], &[task("planned")], false),
            Some((5, "Plan Phases"))
        );
        assert_eq!(
            staged_flow_stage(&[], &[task("started")], false),
            Some((6, "Implementation"))
        );
        assert_eq!(
            staged_flow_stage(&[], &[task("done")], false),
            Some((6, "Implementation"))
        );
        assert_eq!(
            staged_flow_stage(&[], &[phase(Some(true))], false),
            Some((6, "Implementation"))
        );

        // Plan-cycle review stamps: plan skeleton and per-phase → 5;
        // plan-holistic, phase pre-start and implementation-phase → 6.
        assert_eq!(
            staged_flow_stage(&[StampName::PlanSkeleton], &[], false),
            Some((5, "Plan Phases"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::PlanPhase(1)], &[], false),
            Some((5, "Plan Phases"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::PlanHolistic], &[], false),
            Some((6, "Implementation"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::PhasePreStart(1)], &[], false),
            Some((6, "Implementation"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::Implementation], &[], false),
            Some((6, "Implementation"))
        );
        assert_eq!(
            staged_flow_stage(&[StampName::ImplementationPhase(1)], &[], false),
            Some((6, "Implementation"))
        );
    }

    #[test]
    fn mem_store_io_write_read_round_trip_and_absent() {
        let io = MemStoreIo::default();
        let path = Path::new("/mem/apg/.trans/plan").join("phase-1.jsonl");
        let record = Record::Task {
            fqn: "foo/plan.phase-01.task-2".into(),
            title: "T".into(),
            status: "done".into(),
        };

        assert_eq!(io.read(&path).unwrap(), None);
        assert!(!io.exists(&path).unwrap());

        io.write(&path, std::slice::from_ref(&record), false)
            .unwrap();
        let text = io.read(&path).unwrap().expect("written file");
        assert_eq!(
            text,
            format!("{}\n", serde_json::to_string(&record).unwrap())
        );
        assert!(io.exists(&path).unwrap());
    }

    #[test]
    fn mem_store_io_list_orders_numeric_and_ignores_absent_and_other_dirs() {
        let io = MemStoreIo::default();
        let dir = Path::new("/mem/apg/.trans/plan");
        assert!(io.list(dir).unwrap().is_empty());

        let rec = |name: &str| Record::Task {
            fqn: name.into(),
            title: "T".into(),
            status: "planned".into(),
        };
        for name in [
            "phase-10.jsonl",
            "phase-2.jsonl",
            "progress.jsonl",
            "planned.jsonl",
        ] {
            io.write(&dir.join(name), &[rec(name)], false).unwrap();
        }
        io.write(&dir.join("notes.txt"), &[rec("notes")], false)
            .unwrap();
        io.write(
            &Path::new("/mem/elsewhere").join("phase-1.jsonl"),
            &[rec("elsewhere")],
            false,
        )
        .unwrap();

        assert_eq!(
            io.list(dir).unwrap(),
            vec![
                dir.join("phase-2.jsonl"),
                dir.join("phase-10.jsonl"),
                dir.join("planned.jsonl"),
                dir.join("progress.jsonl"),
            ]
        );
        assert!(
            io.list(Path::new("/mem/apg/.trans/plan/tasks"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn mem_store_io_write_replaces_empties_rename_moves_and_remove_covers_file_and_dir() {
        let io = MemStoreIo::default();
        let dir = Path::new("/mem/apg/.trans/plan");
        let a = dir.join("phase-1.jsonl");
        let b = dir.join("phase-2.jsonl");
        let rec = |status: &str| Record::Task {
            fqn: "foo/plan.phase-01.task-1".into(),
            title: "T".into(),
            status: status.into(),
        };

        // write replaces the whole file, and an empty slice removes it.
        io.write(&a, &[rec("planned")], false).unwrap();
        io.write(&a, &[rec("done")], true).unwrap();
        let text = io.read(&a).unwrap().expect("replaced file");
        assert_eq!(
            text,
            format!("{}\n", serde_json::to_string(&rec("done")).unwrap())
        );
        assert!(!text.contains("planned"));
        io.write(&a, &[], false).unwrap();
        assert_eq!(io.read(&a).unwrap(), None);

        // rename moves the content; an absent source is an error.
        io.write(&a, &[rec("planned")], false).unwrap();
        io.rename(&a, &b).unwrap();
        assert_eq!(io.read(&a).unwrap(), None);
        assert!(io.read(&b).unwrap().is_some());
        assert!(io.rename(&a, &b).is_err());

        // remove removes a file, ignores an absent path, refuses a non-empty
        // directory and succeeds once the directory holds no file.
        assert!(io.remove(dir).is_err());
        io.remove(&b).unwrap();
        assert_eq!(io.read(&b).unwrap(), None);
        io.remove(&b).unwrap();
        io.remove(dir).unwrap();
    }

    /// Completion-latch decision table over in-memory records: a phase
    /// latches exactly when it owns a non-empty task set (its `Contains`
    /// members), every task is `done` or `cancelled`, its
    /// `review:implementation-phase-<n>` stamp is current and zero open
    /// feedback reviews the phase or its tasks. A refusal leaves the phase's
    /// wire form unchanged (no `completion` key); an already-latched phase
    /// keeps its latch whatever the evidence.
    #[test]
    fn completion_latch_table_conditions_and_wire_form() {
        let phase_fqn = "foo/plan.phase-01";
        let feedback = |status: &str, to: &str| -> Vec<Record> {
            vec![
                Record::Feedback {
                    fqn: "foo/feedback-1".into(),
                    body: "b".into(),
                    status: status.into(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: to.into(),
                },
            ]
        };
        let stamped = BTreeMap::from([(1, "sha-1".to_string())]);
        let unstamped = BTreeMap::new();
        let task_fqn = format!("{phase_fqn}.task-1");

        struct LatchCase {
            case: &'static str,
            before: Option<bool>,
            extra: Vec<Record>,
            stamps: BTreeMap<u32, String>,
            expected: Option<bool>,
        }
        let cases: Vec<LatchCase> = vec![
            LatchCase {
                case: "all tasks done + current stamp",
                before: None,
                extra: vec![contains_record(1, 1), task_record(1, 1, "done")],
                stamps: stamped.clone(),
                expected: Some(true),
            },
            LatchCase {
                case: "all tasks cancelled + current stamp",
                before: None,
                extra: vec![contains_record(1, 1), task_record(1, 1, "cancelled")],
                stamps: stamped.clone(),
                expected: Some(true),
            },
            LatchCase {
                case: "zero tasks + stamp",
                before: None,
                extra: vec![],
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "task record with no Contains membership + stamp",
                before: None,
                extra: vec![task_record(1, 1, "done")],
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "a started task + stamp",
                before: None,
                extra: vec![
                    contains_record(1, 1),
                    task_record(1, 1, "done"),
                    contains_record(1, 2),
                    task_record(1, 2, "started"),
                ],
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "a planned (absent status) task + stamp",
                before: None,
                extra: vec![
                    contains_record(1, 1),
                    task_record(1, 1, "done"),
                    contains_record(1, 2),
                    task_record(1, 2, ""),
                ],
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "no stamp",
                before: None,
                extra: vec![contains_record(1, 1), task_record(1, 1, "done")],
                stamps: unstamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "open feedback on the phase + stamp",
                before: None,
                extra: {
                    let mut v = vec![contains_record(1, 1), task_record(1, 1, "done")];
                    v.extend(feedback("open", phase_fqn));
                    v
                },
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "open feedback on a task + stamp",
                before: None,
                extra: {
                    let mut v = vec![contains_record(1, 1), task_record(1, 1, "done")];
                    v.extend(feedback("open", &task_fqn));
                    v
                },
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "actioned feedback + stamp",
                before: None,
                extra: {
                    let mut v = vec![contains_record(1, 1), task_record(1, 1, "done")];
                    v.extend(feedback("actioned", phase_fqn));
                    v
                },
                stamps: stamped.clone(),
                expected: None,
            },
            LatchCase {
                case: "resolved feedback + stamp",
                before: None,
                extra: {
                    let mut v = vec![contains_record(1, 1), task_record(1, 1, "done")];
                    v.extend(feedback("resolved", phase_fqn));
                    v
                },
                stamps: stamped.clone(),
                expected: Some(true),
            },
            LatchCase {
                case: "already latched, no stamp, unfinished task",
                before: Some(true),
                extra: vec![contains_record(1, 1), task_record(1, 1, "planned")],
                stamps: unstamped.clone(),
                expected: Some(true),
            },
        ];

        for LatchCase {
            case,
            before,
            extra,
            stamps,
            expected,
        } in cases
        {
            let mut records = vec![phase(1, before)];
            records.extend(extra);
            let latched = latch_completed_phases(&records, &stamps);
            let after = latched
                .iter()
                .find_map(|r| match r {
                    Record::PlanPhase {
                        number: 1,
                        completion,
                        ..
                    } => Some(*completion),
                    _ => None,
                })
                .expect("phase 1 present");
            assert_eq!(after, expected, "{case}");
            let phase_json = serde_json::to_string(&latched[0]).unwrap();
            if expected == Some(true) {
                assert!(
                    phase_json.contains(r#""completion":true"#),
                    "{case}: {phase_json}"
                );
            } else {
                // Unlatched: the wire form is byte-identical, no completion key.
                assert_eq!(
                    phase_json,
                    serde_json::to_string(&records[0]).unwrap(),
                    "{case}"
                );
                assert!(!phase_json.contains("completion"), "{case}: {phase_json}");
            }
            // Every non-phase record passes through untouched.
            assert_eq!(latched[1..], records[1..], "{case}");
        }
    }

    /// Focused operation-edge table: every `(kind, verb)` task edge maps to its
    /// `(kind, operation)` pair with the task and target preserved, and a
    /// non-operation record (`Target`, `Task`) maps to `None`.
    #[test]
    fn task_op_edge_table_covers_every_kind_verb_and_non_operation() {
        let task = "foo/plan.phase-01.task-1";
        for kind in ["module", "file", "struct", "function"] {
            for (verb, operation) in [
                ("creates", "create"),
                ("modifies", "modify"),
                ("deletes", "delete"),
                ("renames", "rename"),
                ("moves", "move"),
            ] {
                let recs = task_recs(kind, verb, "rust.apg.target", "rust.apg.dest");
                let edge = recs
                    .iter()
                    .find_map(task_op_edge)
                    .unwrap_or_else(|| panic!("missing {kind} {verb} edge"));
                assert_eq!(
                    edge,
                    (kind, operation, task, "rust.apg.target"),
                    "{kind} {verb}"
                );
            }
        }
        for non_op in [
            Record::Target {
                from: task.into(),
                to: "rust.apg.dest".into(),
            },
            Record::Task {
                fqn: task.into(),
                title: "T".into(),
                status: "planned".into(),
            },
        ] {
            assert_eq!(task_op_edge(&non_op), None, "{non_op:?}");
        }
    }

    /// Task-assignment decision table: exactly one assigned Agent drawn from
    /// the branch graph's roster and exactly one solution Component; every
    /// other shape refuses naming the violated rule.
    #[test]
    fn task_assignment_validation_table() {
        let roster: BTreeSet<String> = ["agent.implementer", "agent.reviewer"]
            .into_iter()
            .map(String::from)
            .collect();
        let components: BTreeSet<String> = ["solution.component.app", "solution.component.other"]
            .into_iter()
            .map(String::from)
            .collect();
        let app = Some("solution.component.app");
        let one = |agent: &str| vec![agent.to_string()];
        type Case<'a> = (&'a str, Vec<String>, Option<&'a str>, Result<(), &'a str>);
        let cases: Vec<Case> = vec![
            (
                "one roster Agent + one solution Component",
                one("agent.implementer"),
                app,
                Ok(()),
            ),
            (
                "any roster Agent is assignable",
                one("agent.reviewer"),
                app,
                Ok(()),
            ),
            ("no Agent", vec![], app, Err("exactly one Agent")),
            (
                "two Agents",
                vec!["agent.implementer".into(), "agent.reviewer".into()],
                app,
                Err("exactly one Agent"),
            ),
            (
                "empty Agent FQN",
                one(""),
                app,
                Err("requires an Agent FQN"),
            ),
            (
                "Agent absent from the roster is drift",
                one("agent.ghost"),
                app,
                Err("drift"),
            ),
            (
                "no Component",
                one("agent.implementer"),
                None,
                Err("exactly one Component"),
            ),
            (
                "empty Component",
                one("agent.implementer"),
                Some(""),
                Err("exactly one Component"),
            ),
            (
                "Component outside the solution layer",
                one("agent.implementer"),
                Some("solution.component.ghost"),
                Err("is not a Component"),
            ),
        ];
        for (case, assigned, implements, expected) in cases {
            match (
                validate_task_assignment(&assigned, implements, &roster, &components),
                expected,
            ) {
                (Ok(()), Ok(())) => {}
                (Err(err), Err(needle)) => {
                    assert!(err.to_string().contains(needle), "{case}: {err}")
                }
                (got, want) => panic!("{case}: got {got:?}, want {want:?}"),
            }
        }
    }

    /// Task-operation decision table: every declared kind/verb pair is admitted
    /// with a valid target shape; the per-(kind, verb) cap, empty target,
    /// invalid kind/verb, destination-on-non-rename rule, and each verb's
    /// scanned/planned/absent target status decide as listed.
    #[test]
    fn task_operations_validation() {
        let scanned: BTreeSet<String> = ["rust.apg.real"].into_iter().map(String::from).collect();
        let planned: BTreeSet<String> =
            ["rust.apg.pending"].into_iter().map(String::from).collect();
        let op = |kind: &str, verb: &str, target: &str, new_fqn: &str| TaskOperation {
            kind: kind.into(),
            verb: verb.into(),
            target: target.into(),
            new_fqn: new_fqn.into(),
        };
        let real = "rust.apg.real";
        let pending = "rust.apg.pending";
        let absent = "rust.apg.absent";
        let fresh = "rust.apg.fresh";

        for kind in ["module", "file", "struct", "function"] {
            for (verb, target, dest) in [
                ("creates", pending, ""),
                ("modifies", real, ""),
                ("deletes", real, ""),
                ("renames", real, fresh),
                ("moves", real, fresh),
            ] {
                assert!(
                    validate_task_operations(&[op(kind, verb, target, dest)], &scanned, &planned)
                        .is_ok(),
                    "{kind} {verb}"
                );
            }
        }

        type Case = (&'static str, Vec<TaskOperation>, Result<(), &'static str>);
        let cases: Vec<Case> = vec![
            ("target-less activity", vec![], Ok(())),
            (
                "creates a planned node",
                vec![op("function", "creates", pending, "")],
                Ok(()),
            ),
            (
                "creates an absent FQN",
                vec![op("struct", "creates", absent, "")],
                Ok(()),
            ),
            (
                "creates over scanned code",
                vec![op("function", "creates", real, "")],
                Err("already resolves to scanned code"),
            ),
            (
                "modifies scanned code",
                vec![op("function", "modifies", real, "")],
                Ok(()),
            ),
            (
                "modifies a planned node (licensed at verify)",
                vec![op("function", "modifies", pending, "")],
                Ok(()),
            ),
            (
                "modifies an absent FQN",
                vec![op("function", "modifies", absent, "")],
                Err("does not resolve in the scanned graph"),
            ),
            (
                "deletes scanned code",
                vec![op("function", "deletes", real, "")],
                Ok(()),
            ),
            (
                "deletes a planned node",
                vec![op("function", "deletes", pending, "")],
                Err("planned node"),
            ),
            (
                "deletes an absent FQN",
                vec![op("function", "deletes", absent, "")],
                Err("does not resolve in the scanned graph"),
            ),
            (
                "renames a live source to a fresh FQN",
                vec![op("function", "renames", real, fresh)],
                Ok(()),
            ),
            (
                "moves a live source to a planned destination",
                vec![op("function", "moves", real, pending)],
                Ok(()),
            ),
            (
                "rename destination collides with scanned code",
                vec![op("function", "renames", real, real)],
                Err("must not collide"),
            ),
            (
                "rename source is planned",
                vec![op("function", "renames", pending, fresh)],
                Err("does not resolve in the scanned graph"),
            ),
            (
                "rename without destination",
                vec![op("function", "renames", real, "")],
                Err("destination-fqn"),
            ),
            (
                "invalid kind",
                vec![op("trait", "modifies", real, "")],
                Err("invalid operation kind"),
            ),
            (
                "invalid verb",
                vec![op("function", "touches", real, "")],
                Err("invalid task verb"),
            ),
            (
                "empty target",
                vec![op("function", "modifies", "", "")],
                Err("requires a target FQN"),
            ),
            (
                "duplicate kind and verb",
                vec![
                    op("function", "creates", pending, ""),
                    op("function", "creates", absent, ""),
                ],
                Err("duplicate"),
            ),
            (
                "same verb on different kinds is admitted",
                vec![
                    op("function", "creates", pending, ""),
                    op("struct", "creates", absent, ""),
                ],
                Ok(()),
            ),
            (
                "destination on a non-rename verb",
                vec![op("function", "modifies", real, fresh)],
                Err("only valid for renames/moves"),
            ),
        ];
        for (case, ops, expected) in cases {
            match (validate_task_operations(&ops, &scanned, &planned), expected) {
                (Ok(()), Ok(())) => {}
                (Err(err), Err(needle)) => {
                    assert!(err.to_string().contains(needle), "{case}: {err}")
                }
                (got, want) => panic!("{case}: got {got:?}, want {want:?}"),
            }
        }
    }

    /// The `task status` token leaf maps the three accepted targets and refuses
    /// `planned` (unreachable) and any unknown token naming the accepted states.
    #[test]
    fn task_status_leaf_maps_accepted_tokens_and_refuses_planned_and_unknown() {
        for token in ["started", "done", "cancelled"] {
            assert_eq!(task_status_leaf(token).unwrap(), token);
        }
        let err = task_status_leaf("planned").unwrap_err().to_string();
        assert!(
            err.contains(
                "`planned` is not a reachable task-status target — no plan transition moves a task back to `planned`; the accepted target states are `started`, `done` and `cancelled`"
            ),
            "{err}"
        );
        for token in ["pending", "finished", ""] {
            let err = task_status_leaf(token).unwrap_err().to_string();
            assert!(
                err.contains(&format!(
                    "unknown task status `{token}` — the accepted states are planned|started|done|cancelled"
                )),
                "{err}"
            );
        }
    }

    /// The `apg plan` dispatch refuses the retired plan-level verbs, unknown
    /// subcommands and the renamed `apply` before any root or store resolution
    /// — pure argv matching, no filesystem access.
    #[test]
    fn cmd_plan_dispatch_refuses_retired_unknown_and_apply_without_io() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for sub in [
            "add", "update", "rm", "start", "cancel", "done", "note", "review",
        ] {
            let err = cmd_plan(&argv(&[sub, "foo"])).unwrap_err().to_string();
            assert!(
                err.contains(&format!("`apg plan {sub}` is retired")),
                "{err}"
            );
            assert!(err.contains("a plan is implicit"), "{err}");
            assert!(
                err.contains("author and edit its entities through the grouped surface"),
                "{err}"
            );
            assert!(err.contains("apg plan phase add|update|rm"), "{err}");
        }
        for sub in ["init", "link", "undone"] {
            let err = cmd_plan(&argv(&[sub, "foo"])).unwrap_err().to_string();
            assert_eq!(err, format!("unknown apg plan subcommand: {sub}"));
        }
        let err = cmd_plan(&argv(&["apply", "foo"])).unwrap_err().to_string();
        assert!(
            err.contains("`apg plan apply` was renamed `verify`"),
            "{err}"
        );
        assert!(err.contains("run `apg plan verify <project>`"), "{err}");
        let err = cmd_plan(&[]).unwrap_err().to_string();
        assert!(err.starts_with("usage: apg plan"), "{err}");
    }

    /// `plan_note_at` refuses a plan note by name and ignores its root — no
    /// store is resolved or touched.
    #[test]
    fn plan_note_at_refuses_by_name() {
        let err = plan_note_at(
            Path::new("."),
            "proj",
            "proj/plan.phase-01.task-1",
            "body",
            "deviation",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("plan note refused"), "{err}");
        assert!(err.contains("no store home"), "{err}");
        assert!(err.contains("`proj`"), "{err}");
        assert!(err.contains("`proj/plan.phase-01.task-1`"), "{err}");
    }

    /// A predecessor-written task line carrying the retired `pending` status
    /// still parses verbatim through `parse_jsonl_line`.
    #[test]
    fn parse_jsonl_line_accepts_an_old_format_task_line_with_pending_status() {
        let line =
            r#"{"type":"task","fqn":"proj/plan.phase-01.task-1","title":"T1","status":"pending"}"#;
        let rec = crate::specs::parse_jsonl_line::<Record>(line, "task line")
            .unwrap()
            .expect("a task line is not a retired record type");
        assert_eq!(
            rec,
            Record::Task {
                fqn: "proj/plan.phase-01.task-1".into(),
                title: "T1".into(),
                status: "pending".into(),
            }
        );
    }
}

/// Load decisions over the in-memory `StoreIo` — the store reader wired to
/// `MemStoreIo` (pure in-memory, no filesystem, git or database).
mod int {
    use super::*;
    use crate::plan_cmd::render::render_plan_markdown;
    use crate::plan_cmd::store::{
        MemStoreIo, ProgressRecord, StampSource, StoreIo, bucket_records, fold_progress,
        load_store_with_io, save_store_with_io, task_status_or_planned,
    };
    use std::collections::BTreeMap;
    use std::path::Path;

    #[test]
    fn load_store_with_io_absent_store_is_empty() {
        let io = MemStoreIo::default();
        let records = load_store_with_io(&io, Path::new("/mem/apg"), "foo").unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn load_store_with_io_bucket_files_load_in_list_order_and_progress_folds() {
        let io = MemStoreIo::default();
        let apg_root = Path::new("/mem/apg");
        let dir = apg_root.join(".trans").join("plan");

        let phase = |n: u32| Record::PlanPhase {
            fqn: format!("foo/plan.phase-{n:02}"),
            number: n,
            title: format!("P{n}"),
            deliverable: "D".into(),
            status: "pending".into(),
            completion: None,
        };
        let task = |fqn: &str, status: &str| Record::Task {
            fqn: fqn.into(),
            title: "T".into(),
            status: status.into(),
        };

        io.write(&dir.join("phase-10.jsonl"), &[phase(10)], false)
            .unwrap();
        io.write(&dir.join("phase-2.jsonl"), &[phase(2)], false)
            .unwrap();
        io.write(
            &dir.join("tasks-2.jsonl"),
            &[
                task("foo/plan.phase-02.task-1", ""),
                task("foo/plan.phase-02.task-2", ""),
                Record::AssignedTo {
                    from: "foo/plan.phase-02.task-1".into(),
                    to: "agent.implementer".into(),
                },
            ],
            false,
        )
        .unwrap();
        io.write(
            &dir.join("planned.jsonl"),
            &[Record::PlannedNode {
                fqn: "rust.apg.cache".into(),
                kind: "module".into(),
                name: "cache".into(),
                parent: "rust.apg".into(),
            }],
            false,
        )
        .unwrap();
        io.write(
            &dir.join("progress.jsonl"),
            &[
                task("foo/plan.phase-02.task-1", "started"),
                task("foo/plan.phase-02.task-1", "done"),
                task("foo/plan.phase-02.orphan", "done"),
            ],
            false,
        )
        .unwrap();

        let records = load_store_with_io(&io, apg_root, "foo").unwrap();

        // Phase files load in natural numeric order, then planned, then tasks;
        // progress.jsonl contributes statuses only, never its own records.
        let order: Vec<&str> = records
            .iter()
            .map(|r| match r {
                Record::PlanPhase { fqn, .. } => fqn.as_str(),
                Record::PlannedNode { fqn, .. } => fqn.as_str(),
                Record::Task { fqn, .. } => fqn.as_str(),
                Record::AssignedTo { from, .. } => from.as_str(),
                other => panic!("unexpected record {other:?}"),
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "foo/plan.phase-02",
                "foo/plan.phase-10",
                "rust.apg.cache",
                "foo/plan.phase-02.task-1",
                "foo/plan.phase-02.task-2",
                "foo/plan.phase-02.task-1",
            ]
        );

        // Last progress line wins; a task with no progress line reads planned;
        // the orphan progress line is ignored.
        let status = |fqn: &str| {
            records
                .iter()
                .find_map(|r| match r {
                    Record::Task { fqn: f, status, .. } if f == fqn => Some(status.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no task {fqn}"))
        };
        assert_eq!(status("foo/plan.phase-02.task-1"), "done");
        assert_eq!(status("foo/plan.phase-02.task-2"), "planned");
        assert!(
            !records.iter().any(
                |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-02.orphan")
            )
        );
    }

    #[test]
    fn load_store_with_io_companion_keeps_only_feedback_and_reviews() {
        let io = MemStoreIo::default();
        let apg_root = Path::new("/mem/apg");
        let companion = apg_root.join(".trans").join("plans").join("foo.jsonl");
        io.write(
            &companion,
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "D".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Feedback {
                    fqn: "foo/feedback-1".into(),
                    body: "b".into(),
                    status: "open".into(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: "foo/plan.phase-01".into(),
                },
            ],
            false,
        )
        .unwrap();

        let records = load_store_with_io(&io, apg_root, "foo").unwrap();

        assert_eq!(records.len(), 2);
        assert!(matches!(&records[0], Record::Feedback { fqn, .. } if fqn == "foo/feedback-1"));
        assert!(matches!(&records[1], Record::Reviews { from, .. } if from == "foo/feedback-1"));
    }

    #[test]
    fn save_store_with_io_writes_only_changed_buckets_and_removes_empty_dir() {
        let io = RecordingIo::default();
        let apg_root = Path::new("/mem/apg");
        let store_dir = apg_root.join(".trans").join("plan");
        let stamps = StampSource::new();

        let contains = Record::Contains {
            from: "foo/plan.phase-01".into(),
            to: "foo/plan.phase-01.task-1".into(),
            properties: NodeProperties::default(),
        };
        let task = |status: &str| Record::Task {
            fqn: "foo/plan.phase-01.task-1".into(),
            title: "T".into(),
            status: status.into(),
        };
        let records = vec![phase(1, None), contains, task("started")];

        // First save writes only the non-empty buckets; absent empty ones
        // (planned.jsonl, the companion) are not written.
        save_store_with_io(&io, apg_root, "foo", &records, false, &stamps).unwrap();
        assert_eq!(
            io.writes.borrow().clone(),
            vec![
                store_dir.join("phase-1.jsonl"),
                store_dir.join("tasks-1.jsonl"),
                store_dir.join("progress.jsonl"),
            ]
        );
        io.writes.borrow_mut().clear();

        // An identical save leaves every bucket untouched.
        save_store_with_io(&io, apg_root, "foo", &records, false, &stamps).unwrap();
        assert!(io.writes.borrow().is_empty());

        // A status-only transition rewrites progress.jsonl alone.
        let mut changed = records.clone();
        if let Some(Record::Task { status, .. }) = changed
            .iter_mut()
            .find(|r| matches!(r, Record::Task { .. }))
        {
            *status = "done".into();
        }
        save_store_with_io(&io, apg_root, "foo", &changed, false, &stamps).unwrap();
        assert_eq!(
            io.writes.borrow().clone(),
            vec![store_dir.join("progress.jsonl")]
        );
        io.writes.borrow_mut().clear();
        io.removes.borrow_mut().clear();

        // An emptied plan removes every bucket file and then the empty dir.
        save_store_with_io(&io, apg_root, "foo", &[], false, &stamps).unwrap();
        assert_eq!(
            io.writes.borrow().clone(),
            vec![
                store_dir.join("phase-1.jsonl"),
                store_dir.join("tasks-1.jsonl"),
                store_dir.join("progress.jsonl"),
            ]
        );
        assert_eq!(io.removes.borrow().clone(), vec![store_dir.clone()]);
        assert!(io.list(&store_dir).unwrap().is_empty());
    }

    #[test]
    fn save_store_with_io_refuses_a_legacy_companion_and_accepts_feedback_only() {
        let io = RecordingIo::default();
        let apg_root = Path::new("/mem/apg");
        let companion = apg_root.join(".trans").join("plans").join("foo.jsonl");
        let legacy = Record::Task {
            fqn: "foo/plan.phase-01.task-1".into(),
            title: "T".into(),
            status: "done".into(),
        };
        io.write(&companion, std::slice::from_ref(&legacy), false)
            .unwrap();
        io.writes.borrow_mut().clear();

        let err = save_store_with_io(
            &io,
            apg_root,
            "foo",
            &[phase(1, None)],
            false,
            &StampSource::new(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("legacy single-file plan"));
        assert!(io.writes.borrow().is_empty());
        assert!(io.removes.borrow().is_empty());
        assert!(io.read(&companion).unwrap().is_some());

        // A feedback-only companion is not legacy: the save runs and leaves it.
        let feedback = Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "b".into(),
            status: "resolved".into(),
            disposition: String::new(),
        };
        io.write(&companion, std::slice::from_ref(&feedback), false)
            .unwrap();
        io.writes.borrow_mut().clear();
        save_store_with_io(
            &io,
            apg_root,
            "foo",
            &[phase(1, None), feedback],
            false,
            &StampSource::new(),
        )
        .unwrap();
        assert_eq!(
            io.writes.borrow().clone(),
            vec![apg_root.join(".trans").join("plan").join("phase-1.jsonl")]
        );
        assert!(io.read(&companion).unwrap().is_some());
    }

    #[test]
    fn save_store_with_io_latches_only_a_completed_stamped_phase() {
        let io = MemStoreIo::default();
        let apg_root = Path::new("/mem/apg");
        let store_dir = apg_root.join(".trans").join("plan");
        let contains = |n: u32| Record::Contains {
            from: format!("foo/plan.phase-{n:02}"),
            to: format!("foo/plan.phase-{n:02}.task-1"),
            properties: NodeProperties::default(),
        };
        let task = |n: u32, status: &str| Record::Task {
            fqn: format!("foo/plan.phase-{n:02}.task-1"),
            title: "T".into(),
            status: status.into(),
        };
        let records = vec![
            phase(1, None),
            contains(1),
            task(1, "done"),
            phase(2, None),
            contains(2),
            task(2, "done"),
            phase(3, None),
            contains(3),
            task(3, "started"),
            phase(4, Some(true)),
            task(4, "planned"),
        ];
        let stamps = StampSource::from_stamps(BTreeMap::from([
            (1, "sha-1".to_string()),
            (3, "sha-3".to_string()),
        ]));

        save_store_with_io(&io, apg_root, "foo", &records, false, &stamps).unwrap();

        let completion_of = |n: u32| {
            let text = io
                .read(&store_dir.join(format!("phase-{n}.jsonl")))
                .unwrap()
                .unwrap_or_else(|| panic!("phase {n} file written"));
            text.lines()
                .filter_map(|line| crate::specs::parse_jsonl_line::<Record>(line, "test").unwrap())
                .find_map(|r| match r {
                    Record::PlanPhase {
                        number, completion, ..
                    } if number == n => Some(completion),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("phase {n} record present"))
        };
        // Phase 1: completed tasks + current stamp → latched.
        assert_eq!(completion_of(1), Some(true));
        // Phase 2: completed tasks, no stamp → unlatched.
        assert_eq!(completion_of(2), None);
        // Phase 3: stamped but a task is unfinished → unlatched.
        assert_eq!(completion_of(3), None);
        // Phase 4: already latched keeps the latch with no stamp.
        assert_eq!(completion_of(4), Some(true));
    }

    /// Split-store layout decision table over the in-memory store: a save
    /// writes exactly the `phase-<n>.jsonl` / `tasks-<n>.jsonl` /
    /// `planned.jsonl` / companion / `progress.jsonl` file set for the
    /// bucketed records, in phase → tasks → planned → companion → progress
    /// order; a load reads the phase and task buckets back in natural numeric
    /// order (`phase-2` before `phase-10`) with progress folded into task
    /// status, and the companion's feedback last; a removed phase's files are
    /// emptied out of the store and an absent store reads empty.
    #[test]
    fn split_store_layout_table_save_file_set_and_load_round_trip() {
        let apg_root = Path::new("/mem/apg");
        let store_dir = apg_root.join(".trans").join("plan");
        let companion = apg_root.join(".trans").join("plans").join("foo.jsonl");
        let records = vec![
            phase(10, None),
            phase(2, None),
            contains_record(2, 1),
            task_record(2, 1, "done"),
            contains_record(10, 1),
            task_record(10, 1, "started"),
            Record::PlannedNode {
                fqn: "rust.apg.cache".into(),
                kind: "module".into(),
                name: "cache".into(),
                parent: "rust.apg".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "b".into(),
                status: "open".into(),
                disposition: String::new(),
            },
        ];

        // bucket_records places each record's owning file: phase metadata and
        // phase Contains in the phase bucket, definitions (status emptied) and
        // plan-wide nodes in their buckets, statuses in progress, feedback in
        // the companion.
        let buckets = bucket_records("foo", &records);
        assert_eq!(
            buckets.phases.keys().copied().collect::<Vec<_>>(),
            vec![2, 10]
        );
        assert_eq!(
            buckets.tasks.keys().copied().collect::<Vec<_>>(),
            vec![2, 10]
        );
        assert!(matches!(&buckets.tasks[&2][0], Record::Task { status, .. } if status.is_empty()));
        assert!(matches!(&buckets.progress[0], Record::Task { status, .. } if status == "done"));
        assert_eq!(buckets.planned.len(), 1);
        assert_eq!(buckets.companion.len(), 1);

        // A save writes exactly the non-empty buckets, in phase → tasks →
        // planned → companion → progress order.
        let io = RecordingIo::default();
        save_store_with_io(&io, apg_root, "foo", &records, false, &StampSource::new()).unwrap();
        assert_eq!(
            io.writes.borrow().clone(),
            vec![
                store_dir.join("phase-2.jsonl"),
                store_dir.join("phase-10.jsonl"),
                store_dir.join("tasks-2.jsonl"),
                store_dir.join("tasks-10.jsonl"),
                store_dir.join("planned.jsonl"),
                companion.clone(),
                store_dir.join("progress.jsonl"),
            ]
        );
        let names = |io: &RecordingIo| -> Vec<String> {
            io.list(&store_dir)
                .unwrap()
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        // The store directory lists its four bucket kinds in natural numeric
        // order — phase-2 before phase-10 — and never the companion.
        assert_eq!(
            names(&io),
            vec![
                "phase-2.jsonl",
                "phase-10.jsonl",
                "planned.jsonl",
                "progress.jsonl",
                "tasks-2.jsonl",
                "tasks-10.jsonl",
            ]
        );

        // A load reads the buckets in that order with progress folded into each
        // task's status, and the companion's feedback last.
        let loaded = load_store_with_io(&io, apg_root, "foo").unwrap();
        let summary: Vec<(&str, String)> = loaded
            .iter()
            .map(|r| match r {
                Record::PlanPhase { fqn, .. } => ("phase", fqn.clone()),
                Record::Contains { from, to, .. } => ("contains", format!("{from}->{to}")),
                Record::PlannedNode { fqn, .. } => ("planned", fqn.clone()),
                Record::Task { fqn, status, .. } => ("task", format!("{fqn}:{status}")),
                Record::Feedback { fqn, .. } => ("feedback", fqn.clone()),
                other => ("other", format!("{other:?}")),
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("phase", "foo/plan.phase-02".to_string()),
                (
                    "contains",
                    "foo/plan.phase-02->foo/plan.phase-02.task-1".to_string()
                ),
                ("phase", "foo/plan.phase-10".to_string()),
                (
                    "contains",
                    "foo/plan.phase-10->foo/plan.phase-10.task-1".to_string()
                ),
                ("planned", "rust.apg.cache".to_string()),
                ("task", "foo/plan.phase-02.task-1:done".to_string()),
                ("task", "foo/plan.phase-10.task-1:started".to_string()),
                ("feedback", "foo/feedback-1".to_string()),
            ]
        );

        // Removing phase 2 empties its phase and task files (the store's
        // listed names feed the bucket set) while every unchanged bucket is
        // left untouched; progress loses the removed task's line.
        let reduced: Vec<Record> = records
            .iter()
            .filter(|r| {
                !matches!(r, Record::PlanPhase { number: 2, .. })
                    && !matches!(r, Record::Contains { from, .. } if from == "foo/plan.phase-02")
                    && !matches!(r, Record::Task { fqn, .. } if fqn.starts_with("foo/plan.phase-02."))
            })
            .cloned()
            .collect();
        io.writes.borrow_mut().clear();
        save_store_with_io(&io, apg_root, "foo", &reduced, false, &StampSource::new()).unwrap();
        assert_eq!(
            io.writes.borrow().clone(),
            vec![
                store_dir.join("phase-2.jsonl"),
                store_dir.join("tasks-2.jsonl"),
                store_dir.join("progress.jsonl"),
            ]
        );
        assert_eq!(io.read(&store_dir.join("phase-2.jsonl")).unwrap(), None);
        assert_eq!(io.read(&store_dir.join("tasks-2.jsonl")).unwrap(), None);
        assert_eq!(
            names(&io),
            vec![
                "phase-10.jsonl",
                "planned.jsonl",
                "progress.jsonl",
                "tasks-10.jsonl",
            ]
        );

        // An absent store with no records saves nothing and loads empty.
        let fresh = RecordingIo::default();
        save_store_with_io(&fresh, apg_root, "foo", &[], false, &StampSource::new()).unwrap();
        assert!(fresh.writes.borrow().is_empty());
        assert!(
            load_store_with_io(&fresh, apg_root, "foo")
                .unwrap()
                .is_empty()
        );
    }

    /// Progress-fold decision table: `fold_progress` keeps the last line per
    /// FQN, `task_status_or_planned` maps an absent or legacy `pending`
    /// status to `planned` and passes every live status through, and a store
    /// load applies the fold to the task definitions — last line wins, an
    /// absent line reads `planned`, an orphan line names no task, and a
    /// stored `pending` normalises to `planned`.
    #[test]
    fn progress_fold_table_last_wins_absent_planned_and_orphan_ignored() {
        let t1 = "foo/plan.phase-01.task-1";
        let t2 = "foo/plan.phase-01.task-2";
        let line = |fqn: &str, status: &str| ProgressRecord {
            fqn: fqn.into(),
            status: status.into(),
        };
        type FoldCase = (Vec<ProgressRecord>, Vec<(&'static str, &'static str)>);
        let cases: Vec<FoldCase> = vec![
            (vec![], vec![]),
            (vec![line(t1, "done")], vec![(t1, "done")]),
            (
                vec![line(t1, "started"), line(t1, "done")],
                vec![(t1, "done")],
            ),
            (
                vec![line(t1, "done"), line(t1, "started")],
                vec![(t1, "started")],
            ),
            (
                vec![line(t2, "cancelled"), line(t1, "done")],
                vec![(t1, "done"), (t2, "cancelled")],
            ),
        ];
        for (lines, expected) in cases {
            let folded: Vec<(String, String)> = fold_progress(lines).into_iter().collect();
            let want: Vec<(String, String)> = expected
                .into_iter()
                .map(|(f, s)| (f.to_string(), s.to_string()))
                .collect();
            assert_eq!(folded, want);
        }

        for (stored, expected) in [
            ("", "planned"),
            ("pending", "planned"),
            ("planned", "planned"),
            ("started", "started"),
            ("done", "done"),
            ("cancelled", "cancelled"),
        ] {
            assert_eq!(task_status_or_planned(stored), expected, "{stored:?}");
        }

        let io = MemStoreIo::default();
        let apg_root = Path::new("/mem/apg");
        let store_dir = apg_root.join(".trans").join("plan");
        io.write(
            &store_dir.join("tasks-1.jsonl"),
            &[
                task_record(1, 1, ""),
                task_record(1, 2, ""),
                task_record(1, 3, ""),
            ],
            false,
        )
        .unwrap();
        io.write(
            &store_dir.join("progress.jsonl"),
            &[
                task_record(1, 1, "started"),
                task_record(1, 1, "done"),
                task_record(1, 2, "pending"),
                task_record(1, 9, "done"),
            ],
            false,
        )
        .unwrap();

        let records = load_store_with_io(&io, apg_root, "foo").unwrap();
        let statuses: Vec<(&str, &str)> = records
            .iter()
            .filter_map(|r| match r {
                Record::Task { fqn, status, .. } => Some((fqn.as_str(), status.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("foo/plan.phase-01.task-1", "done"),
                ("foo/plan.phase-01.task-2", "planned"),
                ("foo/plan.phase-01.task-3", "planned"),
            ]
        );
        assert!(
            !records.iter().any(
                |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-9")
            )
        );
    }

    /// Whole-plan render decision table: `render_plan_markdown` orders phases
    /// by numeric FQN index (never store order), emits the `# Plan — {project}`
    /// header and the fixed phase-table header, fills each row's Status
    /// (`done` only when `phase_completion` holds; blocking feedback keeps a
    /// stamped done-task phase `pending`), Review (sha8 or `none`), Stage
    /// (`phase_stage_position`), Deliverable and short-id Prereq join, and
    /// marks each section heading (` (complete)`, `[green]`/`[unreviewed]`).
    /// Its sections render the phase task lines: three-way checked marks by
    /// status, operation edges (with a rename/move destination arrow), and
    /// numeric task ordering through `task_index`.
    #[test]
    fn render_plan_markdown_table_format_order_and_markers() {
        let phase_row = |n: u32| Record::PlanPhase {
            fqn: format!("foo/plan.phase-{n:02}"),
            number: n,
            title: format!("P{n}"),
            deliverable: format!("D{n}"),
            status: "pending".into(),
            completion: None,
        };
        let mut records = vec![
            phase_row(10),
            phase_row(2),
            phase_row(1),
            contains_record(10, 1),
            task_record(10, 1, "done"),
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "open".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "foo/plan.phase-10".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-10".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
            // Phase 2's tasks are deliberately out of numeric order and mix
            // terminal statuses; phase 1 carries the operation edges.
            contains_record(2, 10),
            contains_record(2, 2),
            contains_record(2, 1),
            task_record(2, 10, "done"),
            task_record(2, 2, "cancelled"),
            task_record(2, 1, "done"),
            contains_record(1, 1),
            task_record(1, 1, "planned"),
        ];
        records.extend(
            task_recs("struct", "modifies", "github.com/x/y.Store", "")
                .into_iter()
                .skip(1),
        );
        records.extend(
            task_recs("module", "renames", "rust.apg.old", "rust.apg.new")
                .into_iter()
                .skip(1),
        );
        let stamps = BTreeMap::from([
            (2u32, "0123456789abcdef".to_string()),
            (10u32, "aabbccddeeff0011".to_string()),
        ]);

        let out = render_plan_markdown("foo", &records, &stamps).unwrap();

        assert!(
            out.starts_with(
                "# Plan — foo\n\n## Phases\n\n| Phase | Status | Review | Stage | Deliverable | Prereq |\n|---|---|---|---|---|---|\n"
            ),
            "{out}"
        );

        // Table rows in numeric phase order with every cell derived: phase 1
        // unreviewed/plan; phase 2 complete (done, sha8, implementation review,
        // short-id prereqs joined); phase 10 pending (blocking feedback) while
        // its stamp still reviews and stages it.
        let rows = [
            "| 1 | pending | none | plan | D1 |  |\n",
            "| 2 | done | 01234567 | implementation review | D2 | plan.phase-10, plan.phase-01 |\n",
            "| 10 | pending | aabbccdd | implementation review | D10 |  |\n",
        ];
        let mut at = 0;
        for row in rows {
            let pos = out[at..]
                .find(row)
                .unwrap_or_else(|| panic!("missing row {row:?}: {out}"))
                + at;
            at = pos + row.len();
        }

        // Section headings in the same numeric order with completion and review
        // markers.
        let headings = [
            "## Phase 1 [unreviewed]\n",
            "## Phase 2 (complete) [green]\n",
            "## Phase 10 [green]\n",
        ];
        let mut at = 0;
        for heading in headings {
            let pos = out[at..]
                .find(heading)
                .unwrap_or_else(|| panic!("missing heading {heading:?}: {out}"))
                + at;
            at = pos + heading.len();
        }

        // Each section renders its review/stage lines and task lines: checked
        // marks by status, numbered task order, and operation edges including
        // the rename destination arrow.
        assert!(
            out.contains(
                "## Phase 1 [unreviewed]\n\nreview: none\nstage: plan — 0/1 tasks done, 0 outstanding feedback\n\n**unassigned**\n- [ ] `foo/plan.phase-01.task-1` — T1\n  - struct modify `github.com/x/y.Store`\n  - module rename `rust.apg.old` -> `rust.apg.new`\n"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "## Phase 2 (complete) [green]\n\nreview: 01234567\nstage: implementation review — 3/3 tasks done, 0 outstanding feedback\n\n**unassigned**\n- [x] `foo/plan.phase-02.task-1` — T1\n- [-] `foo/plan.phase-02.task-2` — T2\n- [x] `foo/plan.phase-02.task-10` — T10\n"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "## Phase 10 [green]\n\nreview: aabbccdd\nstage: implementation review — 1/1 tasks done, 1 outstanding feedback\n\n**unassigned**\n- [x] `foo/plan.phase-10.task-1` — T1\n"
            ),
            "{out}"
        );
    }

    /// Phase-gate validation table: `push_gate` refuses a self-gate and any
    /// transitive cycle (naming the short cycle path) and admits a benign edge;
    /// `link_phase_edges` replaces the phase's own outgoing gates once, keeps
    /// incoming gates and other phases, refuses a cycle or a non-numeric prereq.
    #[test]
    fn phase_gate_validation_table_cycle_refusal_and_set_semantics() {
        let gate = |from: u32, to: u32| Record::Gates {
            from: format!("foo/plan.phase-{from:02}"),
            to: format!("foo/plan.phase-{to:02}"),
        };
        let phase_recs = || {
            vec![
                phase(1, None),
                phase(2, None),
                phase(3, None),
                phase(4, None),
            ]
        };

        assert!(push_gate("foo/plan.phase-01", "foo/plan.phase-04", &phase_recs()).is_ok());
        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-01", &phase_recs())
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");

        let transitive = vec![gate(2, 1), gate(3, 2)];
        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-03", &transitive)
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");
        assert!(err.contains("01 → 03"), "{err}");

        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-02", &[gate(2, 1)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");

        // Outgoing gates are replaced once, incoming gates and other phases
        // survive.
        let mut records = phase_recs();
        records.push(gate(2, 1));
        records.push(gate(1, 4));
        link_phase_edges("foo/plan.phase-01", &["3".into(), "4".into()], &mut records).unwrap();
        let outgoing: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            outgoing,
            vec!["foo/plan.phase-03", "foo/plan.phase-04"],
            "link sets outgoing gates"
        );
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Gates { from, to }
                    if from == "foo/plan.phase-02" && to == "foo/plan.phase-01"
            )),
            "incoming gate survives: {records:?}"
        );

        // Re-linking replaces, never duplicates.
        let mut records = phase_recs();
        link_phase_edges("foo/plan.phase-01", &["3".into()], &mut records).unwrap();
        link_phase_edges("foo/plan.phase-01", &["4".into()], &mut records).unwrap();
        let outgoing: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(outgoing, vec!["foo/plan.phase-04"]);

        let mut records = phase_recs();
        records.push(gate(2, 1));
        let err = link_phase_edges("foo/plan.phase-01", &["2".into()], &mut records)
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");

        let mut records = phase_recs();
        let err = link_phase_edges("foo/plan.phase-01", &["x".into()], &mut records)
            .unwrap_err()
            .to_string();
        assert!(err.contains("bad phase number"), "{err}");
    }

    /// Verify-decision baseline over the pure `VerifyInputs`: a clean plan
    /// passes with no problems. Each blocker class is pinned by its dedicated
    /// table — unrealized planned nodes by
    /// `verify_decision_unrealized_planned_node_table_language_root_tolerant`,
    /// planned-modify licensing by
    /// `verify_decision_planned_modify_licensing_table_earlier_phase_create_licenses`,
    /// the required-stamp-names arm by
    /// `verify_decision_required_stamp_evidence_table`, the feedback-status
    /// arm by `verify_decision_feedback_status_table_open_actioned_refuse_resolved_terminal`,
    /// and the coverage arm by
    /// `verify_decision_coverage_tolerance_table_language_root_and_delta_claims`.
    /// `verify_decision` reads only the inputs: no filesystem, database, git
    /// or process.
    #[test]
    fn verify_decision_baseline_table_green() {
        assert_eq!(verify_decision(&verify_inputs_baseline()), Ok(Vec::new()));
    }

    /// Required-stamp-name decision table over the pure `VerifyInputs`: the arm
    /// reads the injected `stamp_gate` refusal alone (required names come from
    /// the inputs, never derived from the plan records), empty evidence passes
    /// even with open unlatched phases in the records, and missing or stale
    /// names are refused and named — each named in its label's segment, the two
    /// segments joined by `; `, with the reissue hint naming `inputs.project`.
    /// `verify_decision` reads only the inputs: no filesystem, database, git or
    /// process.
    #[test]
    fn verify_decision_required_stamp_evidence_table() {
        // Current evidence (no missing and no stale names) passes, even with an
        // unlatched second phase in the records: the required set is the
        // injected `stamp_gate`, not names derived from the records.
        let mut green = verify_inputs_baseline();
        green.records.push(phase(2, None));
        green.records.push(contains_record(2, 1));
        green.records.push(task_record(2, 1, "planned"));
        assert_eq!(verify_decision(&green), Ok(Vec::new()));

        type Case = (
            &'static str,
            fn(&mut VerifyInputs),
            Vec<&'static str>,
            Vec<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "missing single name is refused and named",
                |i| i.stamp_gate.missing = vec!["review:plan-skeleton".into()],
                vec![
                    "required stamp evidence is incomplete — missing: review:plan-skeleton — issue each required stamp with `apg plan stamp foo <name>` (a stale stamp must be re-issued)",
                ],
                vec!["stale (the content changed since the stamp was issued)"],
            ),
            (
                "missing names are all named in order",
                |i| {
                    i.stamp_gate.missing = vec![
                        "lint:requirements".into(),
                        "review:domain".into(),
                        "review:plan-phase-1".into(),
                    ]
                },
                vec![
                    "missing: lint:requirements, review:domain, review:plan-phase-1 — issue each required stamp with `apg plan stamp foo <name>`",
                ],
                vec!["stale (the content changed since the stamp was issued)"],
            ),
            (
                "stale single name is refused and named with the reissue wording",
                |i| i.stamp_gate.stale = vec!["review:domain".into()],
                vec![
                    "required stamp evidence is incomplete — stale (the content changed since the stamp was issued): review:domain — issue each required stamp with `apg plan stamp foo <name>` (a stale stamp must be re-issued)",
                ],
                vec!["missing:"],
            ),
            (
                "stale names are all named in order",
                |i| i.stamp_gate.stale = vec!["lint:domain".into(), "review:plan-phase-1".into()],
                vec![
                    "stale (the content changed since the stamp was issued): lint:domain, review:plan-phase-1",
                ],
                vec!["missing:"],
            ),
            (
                "missing and stale segments both named, joined by a semicolon",
                |i| {
                    i.stamp_gate.missing = vec!["review:plan-skeleton".into()];
                    i.stamp_gate.stale = vec!["review:domain".into()];
                },
                vec![
                    "required stamp evidence is incomplete — missing: review:plan-skeleton; stale (the content changed since the stamp was issued): review:domain — issue each required stamp with `apg plan stamp foo <name>`",
                ],
                vec![],
            ),
            (
                "names come from the inputs alone, not from the records, and the hint names inputs.project",
                |i| {
                    i.project = "bar".into();
                    i.records.push(phase(2, None));
                    i.records.push(contains_record(2, 1));
                    i.records.push(task_record(2, 1, "planned"));
                    i.stamp_gate.missing = vec!["review:plan-phase-1".into()];
                },
                vec![
                    "missing: review:plan-phase-1 — issue each required stamp with `apg plan stamp bar <name>`",
                ],
                vec![
                    "lint:requirements",
                    "review:plan-phase-2",
                    "review:plan-holistic",
                    "review:plan-skeleton",
                    "apg plan stamp foo",
                    "stale (the content changed since the stamp was issued)",
                ],
            ),
        ];
        for (case, mutate, needles, absent) in cases {
            let mut inputs = verify_inputs_baseline();
            mutate(&mut inputs);
            let Err(problems) = verify_decision(&inputs) else {
                panic!("{case}: expected a blocked verdict, got green");
            };
            assert_eq!(problems.len(), 1, "{case}: {problems:?}");
            for needle in needles {
                assert!(
                    problems[0].contains(needle),
                    "{case}: {needle:?} missing from {problems:?}"
                );
            }
            for needle in absent {
                assert!(
                    !problems[0].contains(needle),
                    "{case}: {needle:?} unexpectedly present in {problems:?}"
                );
            }
        }
    }

    /// Feedback-status decision table over the pure `VerifyInputs`: the arm
    /// judges derived status only — a folded `open` or `actioned` item blocks
    /// and is named, a folded `resolved` item is terminal, and the folded log
    /// outranks the transient mirror for an item it opened (a stale mirror
    /// `open` does not reopen a folded `resolved` item, and a mirror `resolved`
    /// does not rescue a folded `open`). An event-less item (absent from
    /// `folded`) falls back to its mirror status: `open`/`actioned` block and
    /// `resolved` passes. Every blocker is named sorted on one refusal.
    /// `verify_decision` reads only the inputs: no filesystem, database, git
    /// or process. The blocker-7 touched-file scenario is pinned by
    /// `verify_decision_resolved_plan_task_feedback_stays_terminal_after_touched_file_commit`.
    #[test]
    fn verify_decision_feedback_status_table_open_actioned_refuse_resolved_terminal() {
        // Green legs: terminal items pass without a refusal.
        let mut stale_mirror = verify_inputs_baseline();
        stale_mirror
            .mirror_feedback
            .insert("foo/feedback-1".into(), "open".into());
        assert_eq!(
            verify_decision(&stale_mirror),
            Ok(Vec::new()),
            "a folded resolved item outranks a stale mirror open"
        );

        let mut eventless_resolved = verify_inputs_baseline();
        eventless_resolved.folded_feedback.clear();
        assert_eq!(
            verify_decision(&eventless_resolved),
            Ok(Vec::new()),
            "an event-less mirror resolved item passes"
        );

        type Case = (&'static str, fn(&mut VerifyInputs), Vec<&'static str>);
        let refusal =
            "unresolved review feedback: foo/feedback-1 — resolve every `Feedback` before verify";
        let cases: Vec<Case> = vec![
            (
                "folded open blocks and is named, outranking a mirror resolved",
                |i| {
                    i.folded_feedback
                        .insert("foo/feedback-1".into(), ("open".into(), None));
                },
                vec![refusal],
            ),
            (
                "folded actioned blocks and is named",
                |i| {
                    i.folded_feedback
                        .insert("foo/feedback-1".into(), ("actioned".into(), None));
                },
                vec![refusal],
            ),
            (
                "event-less mirror open blocks and is named",
                |i| {
                    i.folded_feedback.clear();
                    i.mirror_feedback
                        .insert("foo/feedback-1".into(), "open".into());
                },
                vec![refusal],
            ),
            (
                "event-less mirror actioned blocks and is named",
                |i| {
                    i.folded_feedback.clear();
                    i.mirror_feedback
                        .insert("foo/feedback-1".into(), "actioned".into());
                },
                vec![refusal],
            ),
            (
                "every unresolved item is named in sorted order across folded and mirror fallback",
                |i| {
                    i.folded_feedback
                        .insert("foo/feedback-b".into(), ("open".into(), None));
                    i.folded_feedback
                        .insert("foo/feedback-c".into(), ("actioned".into(), None));
                    i.mirror_feedback
                        .insert("foo/feedback-a".into(), "open".into());
                },
                vec![
                    "unresolved review feedback: foo/feedback-a, foo/feedback-b, foo/feedback-c — resolve every `Feedback` before verify",
                ],
            ),
        ];
        for (case, mutate, needles) in cases {
            let mut inputs = verify_inputs_baseline();
            mutate(&mut inputs);
            let Err(problems) = verify_decision(&inputs) else {
                panic!("{case}: expected a blocked verdict, got green");
            };
            assert_eq!(problems.len(), 1, "{case}: {problems:?}");
            for needle in needles {
                assert!(
                    problems[0].contains(needle),
                    "{case}: {needle:?} missing from {problems:?}"
                );
            }
        }
    }

    /// Blocker-7 int decision over the pure `VerifyInputs`: a resolved
    /// plan-task-targeted feedback item stays terminal when a later commit
    /// touches a code file the task's operation edges name. The task target's
    /// content fold is its own task definition, so the touched-file commit
    /// moves only the code universe — modelled here by adding the task's
    /// `file modify` edge to the plan records and the touched `src/store.go`
    /// File to the scanned universe — while the item stays folded `resolved`
    /// with its recorded resolve sha and the mirror stays `resolved`. Verify
    /// passes without re-resolving; the same touched-file inputs with the item
    /// folded `open` refuse naming it, so the status and not the touched file
    /// decides. Pure over `VerifyInputs`: no filesystem, database, git or
    /// process.
    #[test]
    fn verify_decision_resolved_plan_task_feedback_stays_terminal_after_touched_file_commit() {
        let mut inputs = verify_inputs_baseline();
        inputs.records.push(Record::FileModify {
            from: "foo/plan.phase-01.task-1".into(),
            to: "src/store.go".into(),
        });
        inputs.records.push(Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "rework the task".into(),
            status: "resolved".into(),
            disposition: String::new(),
        });
        inputs.records.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        // The touched-file commit: `src/store.go` is now scanned code, and the
        // item keeps the resolve sha recorded at resolve time — the task
        // target's definition fold did not move.
        inputs.scanned.insert("src/store.go".into());
        inputs.folded_feedback.insert(
            "foo/feedback-1".into(),
            ("resolved".into(), Some("sha-at-resolve".into())),
        );
        assert_eq!(
            verify_decision(&inputs),
            Ok(Vec::new()),
            "a resolved plan-task feedback item stays terminal after a commit touches a file the task's operation edges name"
        );

        // Control: the same touched-file inputs with the item folded `open`
        // refuse and name it — the feedback status is the deciding arm.
        inputs
            .folded_feedback
            .insert("foo/feedback-1".into(), ("open".into(), None));
        let Err(problems) = verify_decision(&inputs) else {
            panic!("an open item must block verify");
        };
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains(
                "unresolved review feedback: foo/feedback-1 — resolve every `Feedback` before verify"
            ),
            "{problems:?}"
        );
    }

    /// Unrealized-planned-node decision table over the pure `VerifyInputs`:
    /// the realization arm matches each planned node's
    /// [`realization_candidates`] against the injected `present` snapshot,
    /// tolerating the language root in either direction (a bare planned node
    /// is realized by rooted scanned code and vice versa, and another root's
    /// candidate realizes it) while keeping the identity exact and admitting
    /// no double-rooted variant. A candidate present but still carrying
    /// `status: planned` is not realized. Every blocker names the planned
    /// kind and FQN. `verify_decision` reads only the inputs: no filesystem,
    /// database, git or process.
    #[test]
    fn verify_decision_unrealized_planned_node_table_language_root_tolerant() {
        let mut bare_planned = verify_inputs_baseline();
        bare_planned
            .records
            .retain(|r| !matches!(r, Record::PlannedNode { .. }));
        bare_planned.records.push(Record::PlannedNode {
            fqn: "apg.cache".into(),
            kind: "module".into(),
            name: "cache".into(),
            parent: "apg".into(),
        });
        bare_planned.present = BTreeSet::from(["rust.apg.cache".to_string()]);
        assert_eq!(
            verify_decision(&bare_planned),
            Ok(Vec::new()),
            "a bare planned node is realized by rooted scanned code"
        );

        let mut bare_present = verify_inputs_baseline();
        bare_present.present = BTreeSet::from(["apg.cache".to_string()]);
        assert_eq!(
            verify_decision(&bare_present),
            Ok(Vec::new()),
            "a rooted planned node is realized by bare scanned code"
        );

        let mut other_root = verify_inputs_baseline();
        other_root.present = BTreeSet::from(["go.apg.cache".to_string()]);
        assert_eq!(
            verify_decision(&other_root),
            Ok(Vec::new()),
            "a planned node is realized by another language root's candidate"
        );

        type Case = (&'static str, fn(&mut VerifyInputs), Vec<&'static str>);
        let cases: Vec<Case> = vec![
            (
                "absent from the snapshot",
                |i| i.present.clear(),
                vec![
                    "planned module node `rust.apg.cache` is not realized — a scan must find real code at its FQN before verify (missing or dangling code blocks verify)",
                ],
            ),
            (
                "present but still status: planned",
                |i| {
                    i.still_planned.insert("rust.apg.cache".into());
                },
                vec!["planned module node `rust.apg.cache` is not realized"],
            ),
            (
                "only a double-rooted variant is no candidate",
                |i| {
                    i.present = BTreeSet::from(["rust.rust.apg.cache".to_string()]);
                },
                vec!["planned module node `rust.apg.cache` is not realized"],
            ),
            (
                "only a different identity is not realized",
                |i| {
                    i.present = BTreeSet::from(["rust.apg.cachex".to_string()]);
                },
                vec!["planned module node `rust.apg.cache` is not realized"],
            ),
            (
                "the planned kind is named in the refusal",
                |i| {
                    i.records
                        .retain(|r| !matches!(r, Record::PlannedNode { .. }));
                    i.records.push(Record::PlannedNode {
                        fqn: "rust.apg.f".into(),
                        kind: "function".into(),
                        name: "f".into(),
                        parent: "rust.apg".into(),
                    });
                    i.present.clear();
                },
                vec!["planned function node `rust.apg.f` is not realized"],
            ),
        ];
        for (case, mutate, needles) in cases {
            let mut inputs = verify_inputs_baseline();
            mutate(&mut inputs);
            let Err(problems) = verify_decision(&inputs) else {
                panic!("{case}: expected a blocked verdict, got green");
            };
            assert_eq!(problems.len(), 1, "{case}: {problems:?}");
            for needle in needles {
                assert!(
                    problems[0].contains(needle),
                    "{case}: {needle:?} missing from {problems:?}"
                );
            }
        }
    }

    /// Planned-modify licensing decision table over the pure `VerifyInputs`
    /// (requirement `planned-node-modifies-is-licensed-by-an-earlier-creates`):
    /// a `modifies` of a still-planned node is licensed only by another task's
    /// `creates` of the same FQN in a strictly earlier plan phase — an earlier
    /// phase's `creates` passes (the earliest creator among several licenses
    /// it), while an absent creator, a same-phase creator and a later-phase
    /// creator each refuse naming the planned target, the modifying task and
    /// phase, and where one exists the earliest creator's phase. Repeated
    /// identical modifies collapse to one gap; a `modifies` of non-planned
    /// code is outside this arm. `verify_decision` reads only the inputs: no
    /// filesystem, database, git or process.
    #[test]
    fn verify_decision_planned_modify_licensing_table_earlier_phase_create_licenses() {
        const TARGET: &str = "rust.apg.cache";
        fn task_fqn(phase: u32, k: u32) -> String {
            format!("foo/plan.phase-{phase:02}.task-{k}")
        }
        fn modify(phase: u32, k: u32) -> Record {
            Record::FunctionModify {
                from: task_fqn(phase, k),
                to: TARGET.into(),
            }
        }
        fn create(phase: u32, k: u32) -> Record {
            Record::FunctionCreate {
                from: task_fqn(phase, k),
                to: TARGET.into(),
            }
        }

        // Green legs: an earlier-phase `creates` licenses the modify; the
        // earliest creator among several licenses it; a `modifies` of
        // non-planned code is outside this arm.
        let mut earlier = verify_inputs_baseline();
        earlier.records.push(phase(2, None));
        earlier.records.push(task_record(1, 2, "planned"));
        earlier.records.push(create(1, 2));
        earlier.records.push(task_record(2, 1, "planned"));
        earlier.records.push(modify(2, 1));
        assert_eq!(
            verify_decision(&earlier),
            Ok(Vec::new()),
            "an earlier-phase create licenses the modify"
        );

        let mut earliest = verify_inputs_baseline();
        earliest.records.push(phase(2, None));
        earliest.records.push(phase(3, None));
        earliest.records.push(task_record(1, 2, "planned"));
        earliest.records.push(create(1, 2));
        earliest.records.push(task_record(2, 1, "planned"));
        earliest.records.push(modify(2, 1));
        earliest.records.push(task_record(3, 1, "planned"));
        earliest.records.push(create(3, 1));
        assert_eq!(
            verify_decision(&earliest),
            Ok(Vec::new()),
            "the earliest create licenses even when a later one exists"
        );

        let mut real_code = verify_inputs_baseline();
        real_code.records.push(phase(2, None));
        real_code.records.push(task_record(2, 1, "planned"));
        real_code.records.push(Record::FileModify {
            from: task_fqn(2, 1),
            to: "src/store.go".into(),
        });
        assert_eq!(
            verify_decision(&real_code),
            Ok(Vec::new()),
            "a modifies of non-planned code is outside the licensing arm"
        );

        type Case = (&'static str, fn(&mut VerifyInputs), Vec<&'static str>);
        let cases: Vec<Case> = vec![
            (
                "absent creator refuses naming the planned target",
                |i| {
                    i.records.push(phase(2, None));
                    i.records.push(task_record(2, 1, "planned"));
                    i.records.push(modify(2, 1));
                },
                vec![
                    "unlicensed planned-node modifies: planned node `rust.apg.cache` is `modifies`d by `foo/plan.phase-02.task-1` (phase 2) but no plan task `creates` it — a `modifies` of a planned FQN requires another task's `creates` of the same FQN in an earlier phase",
                ],
            ),
            (
                "same-phase creator refuses",
                |i| {
                    i.records.push(phase(2, None));
                    i.records.push(task_record(2, 1, "planned"));
                    i.records.push(modify(2, 1));
                    i.records.push(task_record(2, 2, "planned"));
                    i.records.push(create(2, 2));
                },
                vec![
                    "planned node `rust.apg.cache` is `modifies`d by `foo/plan.phase-02.task-1` (phase 2) but its earliest `creates` is in phase 2 — the creator must be in a strictly earlier phase",
                ],
            ),
            (
                "later-phase creator refuses naming both phases",
                |i| {
                    i.records.push(phase(2, None));
                    i.records.push(task_record(1, 2, "planned"));
                    i.records.push(modify(1, 2));
                    i.records.push(task_record(2, 1, "planned"));
                    i.records.push(create(2, 1));
                },
                vec![
                    "planned node `rust.apg.cache` is `modifies`d by `foo/plan.phase-01.task-2` (phase 1) but its earliest `creates` is in phase 2 — the creator must be in a strictly earlier phase",
                ],
            ),
        ];
        for (case, mutate, needles) in cases {
            let mut inputs = verify_inputs_baseline();
            mutate(&mut inputs);
            let Err(problems) = verify_decision(&inputs) else {
                panic!("{case}: expected a blocked verdict, got green");
            };
            assert_eq!(problems.len(), 1, "{case}: {problems:?}");
            for needle in needles {
                assert!(
                    problems[0].contains(needle),
                    "{case}: {needle:?} missing from {problems:?}"
                );
            }
        }

        // Repeated identical modifies collapse to one gap.
        let mut repeated = verify_inputs_baseline();
        repeated.records.push(phase(2, None));
        repeated.records.push(task_record(2, 1, "planned"));
        repeated.records.push(modify(2, 1));
        repeated.records.push(modify(2, 1));
        let Err(problems) = verify_decision(&repeated) else {
            panic!("expected a blocked verdict, got green");
        };
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(
            problems[0].matches("no plan task `creates` it").count(),
            1,
            "{problems:?}"
        );
    }

    /// Coverage-tolerance decision table over the pure `VerifyInputs`: the
    /// delta's added and removed `implemented-by` claims (and a re-pointed
    /// claim's both ends) are obligations each plan task operation edge touches
    /// by language-agnostic identity — the language root is tolerated in either
    /// direction while the crate/package identity and module path stay exact.
    /// A surviving implementation `implemented-by` or durable Note `details`
    /// claim on code a task `deletes` is deletion drift, refused unless the
    /// delta removes or repoints the claim, and an uncovered claim's suggestion
    /// names the verb its code-universe status calls for (`modifies` for
    /// scanned code, `creates` otherwise). `verify_decision` reads only the
    /// inputs: no filesystem, database, git or process.
    #[test]
    fn verify_decision_coverage_tolerance_table_language_root_and_delta_claims() {
        fn touch(i: &mut VerifyInputs, kind: &str, verb: &str, target: &str) {
            i.records
                .extend(task_recs(kind, verb, target, "").into_iter().skip(1));
        }

        // Language-root tolerance in both directions: a rooted claim is touched
        // by a bare target and a bare claim by a rooted target.
        let mut rooted_claim = verify_inputs_baseline();
        rooted_claim.delta.added_claims =
            vec![("solution.component.x".into(), "rust.apg.cover".into())];
        touch(&mut rooted_claim, "struct", "modifies", "apg.cover");
        assert_eq!(
            verify_decision(&rooted_claim),
            Ok(Vec::new()),
            "a bare target must cover a rooted claim"
        );

        let mut bare_claim = verify_inputs_baseline();
        bare_claim.delta.added_claims = vec![("solution.component.y".into(), "apg.plain".into())];
        touch(&mut bare_claim, "struct", "modifies", "rust.apg.plain");
        assert_eq!(
            verify_decision(&bare_claim),
            Ok(Vec::new()),
            "a rooted target must cover a bare claim"
        );

        // A delta added claim touched by a task operation edge is covered.
        let mut added_touched = verify_inputs_baseline();
        added_touched.delta.added_claims = vec![(
            "solution.component.added".into(),
            "github.com/x/y.Added".into(),
        )];
        touch(
            &mut added_touched,
            "struct",
            "modifies",
            "github.com/x/y.Added",
        );
        assert_eq!(
            verify_decision(&added_touched),
            Ok(Vec::new()),
            "an added claim touched by a task operation edge is covered"
        );

        // A delta removed claim touched by a `deletes` is covered, and with no
        // surviving claim on the deleted code there is no deletion drift.
        let mut removed_touched = verify_inputs_baseline();
        removed_touched.delta.removed_claims = vec![(
            "solution.component.legacy".into(),
            "github.com/x/y.Old".into(),
        )];
        touch(
            &mut removed_touched,
            "struct",
            "deletes",
            "github.com/x/y.Old",
        );
        assert_eq!(
            verify_decision(&removed_touched),
            Ok(Vec::new()),
            "a removed claim touched by a deletes is covered"
        );

        // Reconcile a deletion by repointing the claim in the same delta: the
        // old target is deleted, the new target created, and only the new
        // target survives — both delta ends are touched and no drift remains.
        let mut repointed = verify_inputs_baseline();
        repointed.delta.added_claims = vec![(
            "solution.component.legacy".into(),
            "github.com/x/y.New".into(),
        )];
        repointed.delta.removed_claims = vec![(
            "solution.component.legacy".into(),
            "github.com/x/y.Old".into(),
        )];
        repointed.delta.surviving_claims = vec![(
            "solution.component.legacy".into(),
            "github.com/x/y.New".into(),
        )];
        touch(&mut repointed, "struct", "deletes", "github.com/x/y.Old");
        touch(&mut repointed, "struct", "creates", "github.com/x/y.New");
        assert_eq!(
            verify_decision(&repointed),
            Ok(Vec::new()),
            "a repointed claim reconciled in the delta clears deletion drift"
        );

        // Deleting code in a different package is not the claimed code: the
        // package path stays exact.
        let mut other_package_delete = verify_inputs_baseline();
        other_package_delete.delta.surviving_claims = vec![(
            "solution.component.owned".into(),
            "github.com/x/y/Owned".into(),
        )];
        touch(
            &mut other_package_delete,
            "struct",
            "deletes",
            "github.com/x/z/Owned",
        );
        assert_eq!(
            verify_decision(&other_package_delete),
            Ok(Vec::new()),
            "a delete under a different package path must not drift the claim"
        );

        type Case = (&'static str, fn(&mut VerifyInputs), Vec<&'static str>);
        let cases: Vec<Case> = vec![
            (
                "package identity stays exact",
                |i| {
                    i.scanned.insert("github.com/x/y.Store".into());
                    i.delta.added_claims = vec![(
                        "solution.component.pkg".into(),
                        "github.com/x/y.Store".into(),
                    )];
                    touch(i, "struct", "modifies", "github.com/x/z.Store");
                },
                vec![
                    "coverage incomplete: solution node `solution.component.pkg` implemented-by `github.com/x/y.Store` is touched by no plan task",
                    "add one with `--verb modifies --fqn github.com/x/y.Store`",
                ],
            ),
            (
                "crate identity stays exact",
                |i| {
                    i.delta.added_claims =
                        vec![("solution.component.crate".into(), "rust.apg.cover".into())];
                    touch(i, "struct", "modifies", "rust.other.cover");
                },
                vec![
                    "coverage incomplete: solution node `solution.component.crate` implemented-by `rust.apg.cover` is touched by no plan task",
                    "add one with `--verb creates --fqn rust.apg.cover`",
                ],
            ),
            (
                "module path stays exact",
                |i| {
                    i.delta.added_claims =
                        vec![("solution.component.module".into(), "rust.apg.cover".into())];
                    touch(i, "struct", "modifies", "rust.apg.sub.cover");
                },
                vec![
                    "solution node `solution.component.module` implemented-by `rust.apg.cover` is touched by no plan task",
                    "add one with `--verb creates --fqn rust.apg.cover`",
                ],
            ),
            (
                "uncovered added claim names the scanned-universe verb",
                |i| {
                    i.scanned.insert("rust.apg.x".into());
                    i.delta.added_claims =
                        vec![("solution.component.x".into(), "rust.apg.x".into())];
                },
                vec![
                    "coverage incomplete: solution node `solution.component.x` implemented-by `rust.apg.x` is touched by no plan task",
                    "add one with `--verb modifies --fqn rust.apg.x`",
                ],
            ),
            (
                "uncovered removed claim is an obligation too",
                |i| {
                    i.delta.removed_claims = vec![(
                        "solution.component.legacy".into(),
                        "github.com/x/y.Old".into(),
                    )];
                },
                vec![
                    "coverage incomplete: solution node `solution.component.legacy` implemented-by `github.com/x/y.Old` is touched by no plan task",
                    "add one with `--verb creates --fqn github.com/x/y.Old`",
                ],
            ),
            (
                "surviving implemented-by claim on deleted code is deletion drift",
                |i| {
                    i.delta.surviving_claims = vec![(
                        "solution.component.owned".into(),
                        "github.com/x/y/Owned".into(),
                    )];
                    touch(i, "struct", "deletes", "github.com/x/y/Owned");
                },
                vec![
                    "coverage incomplete: solution node `solution.component.owned` still claims code `github.com/x/y/Owned` that a plan task `deletes`",
                    "reconcile or repoint the `implemented-by` claim",
                ],
            ),
            (
                "surviving details claim on deleted code is deletion drift",
                |i| {
                    i.delta.surviving_details_claims = vec![(
                        "implementation.note.design".into(),
                        "github.com/x/y/Owned".into(),
                    )];
                    touch(i, "struct", "deletes", "github.com/x/y/Owned");
                },
                vec![
                    "coverage incomplete: note `implementation.note.design` still claims code `github.com/x/y/Owned` through a `details` edge that a plan task `deletes`",
                    "reconcile or repoint the `details` edge",
                ],
            ),
            (
                "deletion drift tolerates the language root in the deleted target",
                |i| {
                    i.delta.surviving_claims =
                        vec![("solution.component.owned".into(), "apg.owned".into())];
                    touch(i, "struct", "deletes", "rust.apg.owned");
                },
                vec![
                    "coverage incomplete: solution node `solution.component.owned` still claims code `apg.owned` that a plan task `deletes`",
                ],
            ),
        ];
        for (case, mutate, needles) in cases {
            let mut inputs = verify_inputs_baseline();
            mutate(&mut inputs);
            let Err(problems) = verify_decision(&inputs) else {
                panic!("{case}: expected a blocked verdict, got green");
            };
            assert_eq!(problems.len(), 1, "{case}: {problems:?}");
            for needle in needles {
                assert!(
                    problems[0].contains(needle),
                    "{case}: {needle:?} missing from {problems:?}"
                );
            }
        }
    }

    /// Pure planned-add decision table: the node-kind refusal, the
    /// real-scanned-code refusal naming the injected label (default `code`),
    /// the already-declared re-add refusal naming the retired update and the
    /// grouped `planned rm` command (from the injected planned universe and
    /// from a `Record::PlannedNode` in the records), and the appended
    /// PlannedNode (+ parent Contains) records for an absent FQN. The label
    /// provider is only called on the Real refusal path.
    #[test]
    fn plan_add_planned_decision_table() {
        let records = || vec![phase(1, None)];
        let scanned: BTreeSet<String> = ["rust.apg.real"].into_iter().map(String::from).collect();
        let planned: BTreeSet<String> =
            ["rust.apg.pending"].into_iter().map(String::from).collect();
        let universes = || (scanned.clone(), planned.clone());
        let no_label = || None::<String>;
        let function_label = || Some("Function".to_string());

        // Node-kind check refuses first and never reads the label.
        let err = plan_add_planned_decision(
            &records(),
            "interface",
            "rust.apg.fresh",
            "fresh",
            None,
            universes(),
            || panic!("label read on a node-kind refusal"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node kind must be module/file/struct/function, got `interface`"
        );

        // Real scanned code refuses naming the injected label.
        let err = plan_add_planned_decision(
            &records(),
            "function",
            "rust.apg.real",
            "real",
            None,
            universes(),
            function_label,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.real` already resolves to a `Function` code node — a plan never plans existing code (plan the delta, not the present)"
        );

        // A label that resolves to None degrades to the default `code`.
        let err = plan_add_planned_decision(
            &records(),
            "function",
            "rust.apg.real",
            "real",
            None,
            universes(),
            no_label,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.real` already resolves to a `code` code node — a plan never plans existing code (plan the delta, not the present)"
        );

        // Already declared in the injected planned universe: names the retired
        // update and the grouped rm command for the project derived from the
        // plan records.
        let err = plan_add_planned_decision(
            &records(),
            "function",
            "rust.apg.pending",
            "pending",
            None,
            universes(),
            || panic!("label read on a pending refusal"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.pending` is already declared — updating a planned node is retired (remove it and re-declare it): `apg plan planned rm foo rust.apg.pending`"
        );

        // The records half of the planned universe: a Record::PlannedNode in
        // the plan records refuses the re-add even with an empty injected
        // planned set (task_verb_universes unions the two).
        let mut with_record = records();
        with_record.push(Record::PlannedNode {
            fqn: "rust.apg.recorded".into(),
            kind: "function".into(),
            name: "recorded".into(),
            parent: "rust.apg".into(),
        });
        let err = plan_add_planned_decision(
            &with_record,
            "function",
            "rust.apg.recorded",
            "recorded",
            None,
            (scanned.clone(), BTreeSet::new()),
            || panic!("label read on a pending refusal"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.recorded` is already declared — updating a planned node is retired (remove it and re-declare it): `apg plan planned rm foo rust.apg.recorded`"
        );

        // An absent FQN (Drift) is accepted: the PlannedNode alone when it has
        // no parent.
        let added = plan_add_planned_decision(
            &records(),
            "module",
            "rust.apg.fresh",
            "fresh",
            None,
            universes(),
            || panic!("label read on an accepted declaration"),
        )
        .unwrap();
        assert_eq!(
            added,
            vec![Record::PlannedNode {
                fqn: "rust.apg.fresh".into(),
                kind: "module".into(),
                name: "fresh".into(),
                parent: String::new(),
            }]
        );

        // With a parent it also appends the parent Contains record.
        let added = plan_add_planned_decision(
            &records(),
            "function",
            "rust.apg.fresh.run",
            "run",
            Some("rust.apg.fresh"),
            universes(),
            || panic!("label read on an accepted declaration"),
        )
        .unwrap();
        assert_eq!(
            added,
            vec![
                Record::PlannedNode {
                    fqn: "rust.apg.fresh.run".into(),
                    kind: "function".into(),
                    name: "run".into(),
                    parent: "rust.apg.fresh".into(),
                },
                Record::Contains {
                    from: "rust.apg.fresh".into(),
                    to: "rust.apg.fresh.run".into(),
                    properties: NodeProperties::default(),
                },
            ]
        );
    }

    /// Pure phase-add decision table: existing-phase refusal names both the
    /// update and rm follow-ups; a self-gate and a transitive Gates cycle are
    /// refused through `push_gate`; an accepted phase returns exactly the
    /// PlanPhase + plan Contains (+ prereq-ordered Gates) records to append.
    #[test]
    fn plan_add_phase_records_table() {
        let existing = vec![phase(1, None)];

        // Existing phase refuses, naming both follow-ups.
        let err = plan_add_phase_records("foo", &existing, "foo/plan", 1, "P1", "D", &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("apg plan phase update foo 1"), "{err}");
        assert!(err.contains("apg plan phase rm foo 1"), "{err}");

        // A self-gate is a cycle.
        let err = plan_add_phase_records("foo", &existing, "foo/plan", 2, "P2", "D", &[2])
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");

        // Transitive cycle: phase 1 is gated on 2, so adding phase 2 gated on 1
        // closes the cycle.
        let mut gated = existing.clone();
        gated.push(Record::Gates {
            from: "foo/plan.phase-01".into(),
            to: "foo/plan.phase-02".into(),
        });
        let err = plan_add_phase_records("foo", &gated, "foo/plan", 2, "P2", "D", &[1])
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");

        // No prereqs: exactly the PlanPhase and plan Contains records.
        let added = plan_add_phase_records("foo", &[], "foo/plan", 1, "P1", "D", &[]).unwrap();
        assert_eq!(
            added,
            vec![
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "D".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Contains {
                    from: "foo/plan".into(),
                    to: "foo/plan.phase-01".into(),
                    properties: NodeProperties::default(),
                },
            ]
        );

        // With prereqs: Gates edges follow in the given order, after the
        // PlanPhase and Contains records.
        let added =
            plan_add_phase_records("foo", &existing, "foo/plan", 2, "P2", "D", &[3, 1]).unwrap();
        assert_eq!(
            added,
            vec![
                Record::PlanPhase {
                    fqn: "foo/plan.phase-02".into(),
                    number: 2,
                    title: "P2".into(),
                    deliverable: "D".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Contains {
                    from: "foo/plan".into(),
                    to: "foo/plan.phase-02".into(),
                    properties: NodeProperties::default(),
                },
                Record::Gates {
                    from: "foo/plan.phase-02".into(),
                    to: "foo/plan.phase-03".into(),
                },
                Record::Gates {
                    from: "foo/plan.phase-02".into(),
                    to: "foo/plan.phase-01".into(),
                },
            ]
        );
    }

    /// Pure task-add decision table: a nonexistent phase and a latched
    /// (complete/terminal) phase refuse naming the phase FQN; an existing task
    /// refuses naming the update and rm follow-ups; assignment and operation
    /// validation read the injected universes; and an accepted task returns
    /// exactly the Task + AssignedTo + Implements + per-kind operation (+
    /// renames/moves Target) + phase Contains records to append.
    #[test]
    fn plan_add_task_records_table() {
        let scanned: BTreeSet<String> = ["rust.apg.real"].into_iter().map(String::from).collect();
        let planned: BTreeSet<String> =
            ["rust.apg.pending"].into_iter().map(String::from).collect();
        let agents: BTreeSet<String> = ["agent.implementer"]
            .into_iter()
            .map(String::from)
            .collect();
        let components: BTreeSet<String> = ["solution.component.x"]
            .into_iter()
            .map(String::from)
            .collect();
        let universes = || {
            (
                agents.clone(),
                components.clone(),
                scanned.clone(),
                planned.clone(),
            )
        };
        let assigned = || vec!["agent.implementer".to_string()];
        let op = |kind: &str, verb: &str, target: &str, new_fqn: &str| TaskOperation {
            kind: kind.into(),
            verb: verb.into(),
            target: target.into(),
            new_fqn: new_fqn.into(),
        };
        let existing_phase = vec![phase(1, None)];

        // Nonexistent phase refuses, naming the phase FQN.
        let err = plan_add_task_records(
            "foo",
            &[],
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no such phase"), "{err}");
        assert!(err.contains("foo/plan.phase-01"), "{err}");

        // A latched (complete/terminal) phase refuses, naming the phase.
        let err = plan_add_task_records(
            "foo",
            &[phase(1, Some(true))],
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("complete (terminal)"), "{err}");
        assert!(err.contains("foo/plan.phase-01"), "{err}");

        // Existing task refuses, naming both follow-ups.
        let err = plan_add_task_records(
            "foo",
            &[phase(1, None), task_record(1, 1, "planned")],
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("apg plan task update foo 1 1"), "{err}");
        assert!(err.contains("apg plan task rm foo 1 1"), "{err}");

        // Assignment validation reads the injected Agent roster.
        let err = plan_add_task_records(
            "foo",
            &existing_phase,
            1,
            1,
            "T1",
            &["agent.ghost".to_string()],
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("agent.ghost"), "{err}");
        assert!(err.contains("drift"), "{err}");
        assert!(err.contains("Agent roster"), "{err}");

        // Missing implements refuses.
        let err = plan_add_task_records(
            "foo",
            &existing_phase,
            1,
            1,
            "T1",
            &assigned(),
            None,
            &[],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("implements exactly one Component"), "{err}");

        // Implements outside the injected Component universe refuses.
        let err = plan_add_task_records(
            "foo",
            &existing_phase,
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.ghost"),
            &[],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is not a Component"), "{err}");

        // Operation validation reads the injected scanned/planned universes:
        // a creates over real scanned code refuses.
        let err = plan_add_task_records(
            "foo",
            &existing_phase,
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[op("function", "creates", "rust.apg.real", "")],
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already resolves to scanned code"), "{err}");

        // Minimal task: exactly Task + AssignedTo + Implements + Contains.
        let added = plan_add_task_records(
            "foo",
            &existing_phase,
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap();
        assert_eq!(
            added,
            vec![
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "T1".into(),
                    status: "planned".into(),
                },
                Record::AssignedTo {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "agent.implementer".into(),
                },
                Record::Implements {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "solution.component.x".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: NodeProperties::default(),
                },
            ]
        );

        // With operations incl. a renames destination: operation edge records
        // in operation order plus the Target record via push_task_operations,
        // then Contains.
        let added = plan_add_task_records(
            "foo",
            &existing_phase,
            1,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[
                op("function", "creates", "rust.apg.pending", ""),
                op("function", "renames", "rust.apg.real", "rust.apg.fresh"),
            ],
            universes(),
        )
        .unwrap();
        assert_eq!(
            added,
            vec![
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "T1".into(),
                    status: "planned".into(),
                },
                Record::AssignedTo {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "agent.implementer".into(),
                },
                Record::Implements {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "solution.component.x".into(),
                },
                Record::FunctionCreate {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "rust.apg.pending".into(),
                },
                Record::FunctionRename {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "rust.apg.real".into(),
                },
                Record::Target {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "rust.apg.fresh".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: NodeProperties::default(),
                },
            ]
        );
    }

    /// Pure task-update decision table: an absent task and a latched
    /// (complete/terminal) phase refuse before any validation; an omitted
    /// dimension keeps the stored edge set and a supplied dimension replaces
    /// only its own edges; status and incident `Reviews` edges survive;
    /// supplied operations replace the whole operation set including `Target`
    /// edges, and an empty operation set clears to target-less; a renames
    /// destination round-trips through the stored `Target` edge; and the
    /// validators read the injected universes (drift agent, empty implements,
    /// a target-less non-creates operation, and a creates over real code).
    #[test]
    fn plan_update_task_decision_table() {
        let task_fqn = "foo/plan.phase-01.task-1";
        let scanned: BTreeSet<String> = ["rust.apg.real"].into_iter().map(String::from).collect();
        let planned: BTreeSet<String> =
            ["rust.apg.pending"].into_iter().map(String::from).collect();
        let agents: BTreeSet<String> = ["agent.implementer", "agent.reviewer"]
            .into_iter()
            .map(String::from)
            .collect();
        let components: BTreeSet<String> = ["solution.component.x", "solution.component.y"]
            .into_iter()
            .map(String::from)
            .collect();
        let universes = || {
            (
                agents.clone(),
                components.clone(),
                scanned.clone(),
                planned.clone(),
            )
        };
        let op = |kind: &str, verb: &str, target: &str, new_fqn: &str| TaskOperation {
            kind: kind.into(),
            verb: verb.into(),
            target: target.into(),
            new_fqn: new_fqn.into(),
        };
        let one_agent = |who: &str| vec![who.to_string()];
        let base = || -> Vec<Record> {
            vec![
                phase(1, None),
                contains_record(1, 1),
                task_record(1, 1, "started"),
                Record::AssignedTo {
                    from: task_fqn.into(),
                    to: "agent.implementer".into(),
                },
                Record::Implements {
                    from: task_fqn.into(),
                    to: "solution.component.x".into(),
                },
                Record::FunctionCreate {
                    from: task_fqn.into(),
                    to: "rust.apg.pending".into(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: task_fqn.into(),
                },
            ]
        };
        let assigned_of = |records: &[Record]| -> Vec<String> {
            records
                .iter()
                .filter_map(|r| match r {
                    Record::AssignedTo { from, to } if from == task_fqn => Some(to.clone()),
                    _ => None,
                })
                .collect()
        };
        let implements_of = |records: &[Record]| -> Vec<String> {
            records
                .iter()
                .filter_map(|r| match r {
                    Record::Implements { from, to } if from == task_fqn => Some(to.clone()),
                    _ => None,
                })
                .collect()
        };
        let op_records = |records: &[Record]| -> Vec<Record> {
            records
                .iter()
                .filter(|r| match r {
                    Record::FunctionCreate { from, .. }
                    | Record::FunctionModify { from, .. }
                    | Record::FunctionDelete { from, .. }
                    | Record::FunctionRename { from, .. }
                    | Record::FunctionMove { from, .. }
                    | Record::Target { from, .. } => from == task_fqn,
                    _ => false,
                })
                .cloned()
                .collect()
        };

        // Absent task refuses before any validation.
        let err = plan_update_task_decision(
            "foo",
            &[phase(1, None)],
            1,
            1,
            Some("T1"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is not a task of `foo`"), "{err}");
        assert!(err.contains("apg plan task add foo 1 1"), "{err}");

        // A latched (complete/terminal) phase refuses, naming the phase.
        let latched = vec![
            phase(1, Some(true)),
            task_record(1, 1, "started"),
            Record::AssignedTo {
                from: task_fqn.into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: task_fqn.into(),
                to: "solution.component.x".into(),
            },
        ];
        let err = plan_update_task_decision(
            "foo",
            &latched,
            1,
            1,
            Some("T1"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("complete (terminal)"), "{err}");
        assert!(err.contains("foo/plan.phase-01"), "{err}");
        assert!(err.contains("may no longer be updated"), "{err}");

        // Every dimension omitted is a no-op rewrite: title, status and edges
        // all unchanged.
        let updated =
            plan_update_task_decision("foo", &base(), 1, 1, None, None, None, None, universes())
                .unwrap();
        assert_eq!(updated, base());

        // A title-only update changes the title and keeps the stored assigned,
        // implements, operations, status and Reviews records byte-identical.
        let updated = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            Some("T1 renamed"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap();
        let mut expected = base();
        for r in expected.iter_mut() {
            if let Record::Task { title, .. } = r {
                *title = "T1 renamed".into();
            }
        }
        assert_eq!(updated, expected);
        assert!(updated.contains(&Record::Task {
            fqn: task_fqn.into(),
            title: "T1 renamed".into(),
            status: "started".into(),
        }));
        assert!(updated.contains(&Record::Reviews {
            from: "foo/feedback-1".into(),
            to: task_fqn.into(),
        }));

        // Supplied assigned replaces only the assigned-to edge set.
        let updated = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            None,
            Some(&one_agent("agent.reviewer")),
            None,
            None,
            universes(),
        )
        .unwrap();
        assert_eq!(assigned_of(&updated), vec!["agent.reviewer".to_string()]);
        assert_eq!(
            implements_of(&updated),
            vec!["solution.component.x".to_string()]
        );
        assert_eq!(op_records(&updated), op_records(&base()));
        assert!(updated.contains(&task_record(1, 1, "started")));

        // Supplied implements replaces only the implements edge.
        let updated = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            None,
            None,
            Some("solution.component.y"),
            None,
            universes(),
        )
        .unwrap();
        assert_eq!(assigned_of(&updated), vec!["agent.implementer".to_string()]);
        assert_eq!(
            implements_of(&updated),
            vec!["solution.component.y".to_string()]
        );
        assert_eq!(op_records(&updated), op_records(&base()));

        let with_rename = || -> Vec<Record> {
            let mut records = base();
            records.push(Record::FunctionRename {
                from: task_fqn.into(),
                to: "rust.apg.real".into(),
            });
            records.push(Record::Target {
                from: task_fqn.into(),
                to: "rust.apg.fresh".into(),
            });
            records
        };

        // Omitted operations leave the stored rename + Target untouched (the
        // rebuild through task_operations_from_records validates them).
        let updated = plan_update_task_decision(
            "foo",
            &with_rename(),
            1,
            1,
            Some("T1 renamed"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap();
        assert_eq!(
            op_records(&updated),
            vec![
                Record::FunctionCreate {
                    from: task_fqn.into(),
                    to: "rust.apg.pending".into(),
                },
                Record::FunctionRename {
                    from: task_fqn.into(),
                    to: "rust.apg.real".into(),
                },
                Record::Target {
                    from: task_fqn.into(),
                    to: "rust.apg.fresh".into(),
                },
            ]
        );

        // Supplied operations replace the whole set, Target included, with a
        // renames destination carried as a new Target edge.
        let updated = plan_update_task_decision(
            "foo",
            &with_rename(),
            1,
            1,
            None,
            None,
            None,
            Some(&[op("function", "renames", "rust.apg.real", "rust.apg.other")]),
            universes(),
        )
        .unwrap();
        assert_eq!(
            op_records(&updated),
            vec![
                Record::FunctionRename {
                    from: task_fqn.into(),
                    to: "rust.apg.real".into(),
                },
                Record::Target {
                    from: task_fqn.into(),
                    to: "rust.apg.other".into(),
                },
            ]
        );

        // Supplied empty operations clear the operation set to target-less,
        // keeping the assignment, implements and Reviews edges.
        let updated = plan_update_task_decision(
            "foo",
            &with_rename(),
            1,
            1,
            None,
            None,
            None,
            Some(&[]),
            universes(),
        )
        .unwrap();
        assert!(op_records(&updated).is_empty());
        assert_eq!(assigned_of(&updated), vec!["agent.implementer".to_string()]);
        assert_eq!(
            implements_of(&updated),
            vec!["solution.component.x".to_string()]
        );
        assert!(updated.contains(&Record::Reviews {
            from: "foo/feedback-1".into(),
            to: task_fqn.into(),
        }));

        // A non-creates operation with an empty target is refused.
        let err = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            None,
            None,
            None,
            Some(&[op("function", "modifies", "", "")]),
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "function modifies operation edge requires a target FQN"
        );

        // A creates over real scanned code is refused.
        let err = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            None,
            None,
            None,
            Some(&[op("function", "creates", "rust.apg.real", "")]),
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already resolves to scanned code"), "{err}");

        // Assignment validation reads the injected Agent roster (drift).
        let err = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            None,
            Some(&one_agent("agent.ghost")),
            None,
            None,
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "assigned Agent `agent.ghost` is drift — it is absent from the branch graph's Agent roster (route the task to the agent-builder)"
        );

        // Effective implements cleared with `Some("")` is refused before any
        // mutation.
        let err = plan_update_task_decision(
            "foo",
            &base(),
            1,
            1,
            None,
            None,
            Some(""),
            None,
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "a task implements exactly one Component — pass --implements <component-fqn>"
        );

        // Omitted dimensions are still re-validated: a stored drift assignment
        // refuses a title-only update.
        let mut drifted = base();
        for r in drifted.iter_mut() {
            if let Record::AssignedTo { to, .. } = r {
                *to = "agent.ghost".into();
            }
        }
        let err = plan_update_task_decision(
            "foo",
            &drifted,
            1,
            1,
            Some("T1"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("agent.ghost"), "{err}");
        assert!(err.contains("drift"), "{err}");
    }

    /// Pure planned-update decision table: the absent-planned-node refusal, the
    /// node-kind refusal, the Real-scanned-code refusal naming the injected
    /// label (default `code`), acceptance while the FQN is not Real, in-place
    /// kind/name/parent update, and the parent Contains repoint with set
    /// semantics while every other incident edge survives. The label provider
    /// is only called on the Real refusal path.
    #[test]
    fn plan_update_planned_decision_table() {
        let fqn = "rust.apg.fresh";
        let scanned: BTreeSet<String> = ["rust.apg.real"].into_iter().map(String::from).collect();
        let planned: BTreeSet<String> =
            ["rust.apg.pending"].into_iter().map(String::from).collect();
        let universes = || (scanned.clone(), planned.clone());
        let base = || -> Vec<Record> {
            vec![
                phase(1, None),
                Record::PlannedNode {
                    fqn: fqn.into(),
                    kind: "module".into(),
                    name: "fresh".into(),
                    parent: "rust.apg".into(),
                },
                Record::PlannedNode {
                    fqn: "rust.apg.real".into(),
                    kind: "function".into(),
                    name: "real".into(),
                    parent: "rust.apg".into(),
                },
                Record::Contains {
                    from: "rust.apg".into(),
                    to: fqn.into(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "rust.apg.other".into(),
                    to: fqn.into(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: fqn.into(),
                    to: "rust.apg.fresh.run".into(),
                    properties: NodeProperties::default(),
                },
                Record::FunctionCreate {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: fqn.into(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: fqn.into(),
                },
            ]
        };
        let planned_node = |records: &[Record], fqn: &str| -> Option<(String, String, String)> {
            records.iter().find_map(|r| match r {
                Record::PlannedNode {
                    fqn: pf,
                    kind,
                    name,
                    parent,
                } if pf == fqn => Some((kind.clone(), name.clone(), parent.clone())),
                _ => None,
            })
        };
        let contains_targeting = |records: &[Record], fqn: &str| -> Vec<Record> {
            records
                .iter()
                .filter(|r| matches!(r, Record::Contains { to, .. } if to == fqn))
                .cloned()
                .collect()
        };

        // Absent planned node refuses before any validation.
        let err = plan_update_planned_decision(
            &[phase(1, None)],
            fqn,
            None,
            None,
            None,
            universes(),
            || panic!("label read on an absent refusal"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "update planned: `rust.apg.fresh` is not declared in this plan (declare it first with `apg plan planned add <project> <kind> rust.apg.fresh`)"
        );

        // Invalid kind refuses before classification, never reading the label.
        let err = plan_update_planned_decision(
            &base(),
            fqn,
            Some("interface"),
            None,
            None,
            universes(),
            || panic!("label read on a node-kind refusal"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node kind must be module/file/struct/function, got `interface`"
        );

        // Real scanned code refuses naming the injected label, even though the
        // records carry a PlannedNode at the FQN (scanned wins).
        let err = plan_update_planned_decision(
            &base(),
            "rust.apg.real",
            None,
            None,
            None,
            universes(),
            || Some("Function".to_string()),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.real` already resolves to a `Function` code node — a plan never plans existing code (plan the delta, not the present)"
        );

        // A label that resolves to None degrades to the default `code`.
        let err = plan_update_planned_decision(
            &base(),
            "rust.apg.real",
            None,
            None,
            None,
            universes(),
            || None,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.real` already resolves to a `code` code node — a plan never plans existing code (plan the delta, not the present)"
        );

        // Supplied fields replace, omitted fields keep; the records' own
        // PlannedNode makes the FQN Pending, so the label is never consulted.
        let updated = plan_update_planned_decision(
            &base(),
            fqn,
            Some("function"),
            Some("freshness"),
            None,
            universes(),
            || panic!("label read on a pending update"),
        )
        .unwrap();
        assert_eq!(
            planned_node(&updated, fqn),
            Some(("function".into(), "freshness".into(), "rust.apg".into()))
        );

        // A supplied parent repoints the parent Contains with set semantics:
        // every Contains targeting the FQN is dropped whatever its source, the
        // new parent pushed; every other incident edge survives.
        let updated = plan_update_planned_decision(
            &base(),
            fqn,
            None,
            None,
            Some("rust.apg.module"),
            universes(),
            || panic!("label read on a pending update"),
        )
        .unwrap();
        assert_eq!(
            planned_node(&updated, fqn),
            Some(("module".into(), "fresh".into(), "rust.apg.module".into()))
        );
        assert_eq!(
            contains_targeting(&updated, fqn),
            vec![Record::Contains {
                from: "rust.apg.module".into(),
                to: fqn.into(),
                properties: NodeProperties::default(),
            }]
        );
        assert!(updated.contains(&Record::Contains {
            from: fqn.into(),
            to: "rust.apg.fresh.run".into(),
            properties: NodeProperties::default(),
        }));
        assert!(updated.contains(&Record::FunctionCreate {
            from: "foo/plan.phase-01.task-1".into(),
            to: fqn.into(),
        }));
        assert!(updated.contains(&Record::Reviews {
            from: "foo/feedback-1".into(),
            to: fqn.into(),
        }));
        assert!(updated.contains(&phase(1, None)));
        assert_eq!(
            planned_node(&updated, "rust.apg.real"),
            Some(("function".into(), "real".into(), "rust.apg".into()))
        );
        assert_eq!(updated.len(), base().len() - 1);

        // An empty parent clears the parent and drops every Contains targeting
        // the FQN, pushing none.
        let updated =
            plan_update_planned_decision(&base(), fqn, None, None, Some(""), universes(), || {
                panic!("label read on a pending update")
            })
            .unwrap();
        assert_eq!(
            planned_node(&updated, fqn),
            Some(("module".into(), "fresh".into(), String::new()))
        );
        assert!(contains_targeting(&updated, fqn).is_empty());
    }

    /// Pure phase-remove decision table: the absent-phase refusal, the
    /// terminal-latch refusal on the plain path AND with `force`, the
    /// dependent-task refusal naming every task and the `--force` escape, the
    /// `--force` cascade sweeping the phase, its tasks, incident edges,
    /// target-bound Feedback and orphaned Notes, the no-task phase removing
    /// alone without `--force`, and a persist error leaving the caller's records
    /// unchanged while propagating the error.
    #[test]
    fn plan_rm_phase_decision_table() {
        let base = || -> Vec<Record> {
            vec![
                phase(1, None),
                task_record(1, 1, "planned"),
                task_record(1, 2, "done"),
                contains_record(1, 1),
                contains_record(1, 2),
                Record::Feedback {
                    fqn: "foo/feedback-1".into(),
                    body: "needs work".into(),
                    status: "open".into(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                },
                Record::Note {
                    fqn: "foo/plan.note-1".into(),
                    body: "orphan".into(),
                    kind: String::new(),
                    properties: NodeProperties::default(),
                },
                Record::Details {
                    from: "foo/plan.note-1".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: NodeProperties::default(),
                },
                phase(2, None),
            ]
        };

        // Absent phase refuses before touching persist.
        let mut records = base();
        let err = plan_rm_phase_decision("foo", &mut records, 9, false, |_| {
            panic!("persist called on an absent-phase refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no phase 9 in plan `foo` — nothing to remove (`foo/plan.phase-09`)"
        );
        assert_eq!(records, base());

        // Terminal latch refuses on the plain path and with --force alike.
        let latched = || vec![phase(1, Some(true)), task_record(1, 1, "done")];
        for force in [false, true] {
            let mut records = latched();
            let err = plan_rm_phase_decision("foo", &mut records, 1, force, |_| {
                panic!("persist called on a terminal-latch refusal")
            })
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so it may no longer be removed"
            );
            assert_eq!(records, latched());
        }

        // Dependent tasks refuse without --force, naming each task and the
        // escape; persist is not called.
        let mut records = base();
        let err = plan_rm_phase_decision("foo", &mut records, 1, false, |_| {
            panic!("persist called on a dependent-task refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "phase 1 of `foo` still has dependent tasks: foo/plan.phase-01.task-1, foo/plan.phase-01.task-2 — pass --force to cascade the phase and its tasks (plus dependent feedback/notes)"
        );
        assert_eq!(records, base());

        // --force cascades the phase, its tasks, their incident edges, the
        // Feedback reviewing a removed task (and its Reviews edge), and the
        // Note orphaned by the cascade; the unrelated phase survives.
        let mut records = base();
        let calls = std::cell::Cell::new(0);
        let seen = std::cell::RefCell::new(Vec::<Vec<Record>>::new());
        plan_rm_phase_decision("foo", &mut records, 1, true, |candidate| {
            calls.set(calls.get() + 1);
            seen.borrow_mut().push(candidate.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        let candidate = seen.into_inner().pop().unwrap();
        assert_eq!(candidate, records);
        assert_eq!(candidate, vec![phase(2, None)]);

        // A phase with no tasks is removed alone without --force.
        let mut records = vec![phase(1, None), phase(2, None)];
        plan_rm_phase_decision("foo", &mut records, 1, false, |candidate| {
            assert_eq!(candidate, &[phase(2, None)][..]);
            Ok(())
        })
        .unwrap();
        assert_eq!(records, vec![phase(2, None)]);

        // A persist error propagates and leaves the caller's records unchanged.
        let mut records = base();
        let err = plan_rm_phase_decision("foo", &mut records, 1, true, |candidate| {
            assert_eq!(candidate, &[phase(2, None)][..]);
            anyhow::bail!("disk full")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert_eq!(records, base());
    }

    /// Pure task-remove decision table: the absent-task refusal, the
    /// terminal-latch refusal on the plain path AND with `force`, the
    /// done-status and incident-Feedback refusals naming each reason and the
    /// `--force` escape, both reasons joined by `; `, the `--force` cascade
    /// sweeping the task, its Contains edge, the reviewing Feedback and its
    /// `Reviews` edge and the orphaned Note while an unrelated task/phase
    /// survives, a task that is neither done nor feedback-bearing removing
    /// WITHOUT `--force`, and a persist error leaving the caller's records
    /// unchanged while propagating the error.
    #[test]
    fn plan_rm_task_decision_table() {
        let base = || -> Vec<Record> {
            vec![
                phase(1, None),
                task_record(1, 1, "planned"),
                task_record(1, 2, "done"),
                contains_record(1, 1),
                contains_record(1, 2),
                Record::Feedback {
                    fqn: "foo/feedback-1".into(),
                    body: "needs work".into(),
                    status: "open".into(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                },
                Record::Note {
                    fqn: "foo/plan.note-1".into(),
                    body: "orphan".into(),
                    kind: String::new(),
                    properties: NodeProperties::default(),
                },
                Record::Details {
                    from: "foo/plan.note-1".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: NodeProperties::default(),
                },
                phase(2, None),
            ]
        };

        // Absent task refuses before touching persist.
        let mut records = base();
        let err = plan_rm_task_decision("foo", &mut records, 1, 9, false, |_| {
            panic!("persist called on an absent-task refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no task 9 in phase 1 of `foo` — nothing to remove (`foo/plan.phase-01.task-9`)"
        );
        assert_eq!(records, base());

        // Terminal latch refuses on the plain path and with --force alike.
        let latched = || vec![phase(1, Some(true)), task_record(1, 1, "done")];
        for force in [false, true] {
            let mut records = latched();
            let err = plan_rm_task_decision("foo", &mut records, 1, 1, force, |_| {
                panic!("persist called on a terminal-latch refusal")
            })
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "task 1 under phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so the task may no longer be removed"
            );
            assert_eq!(records, latched());
        }

        // A done task refuses without --force, naming the status and the escape.
        let mut records = base();
        let err = plan_rm_task_decision("foo", &mut records, 1, 2, false, |_| {
            panic!("persist called on a done-status refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "task `foo/plan.phase-01.task-2` cannot be removed — it is `done`; pass --force to cascade the task and its incident feedback/notes"
        );
        assert_eq!(records, base());

        // Incident feedback refuses without --force, naming the feedback FQN.
        let mut records = base();
        let err = plan_rm_task_decision("foo", &mut records, 1, 1, false, |_| {
            panic!("persist called on an incident-feedback refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "task `foo/plan.phase-01.task-1` cannot be removed — it has incident feedback: foo/feedback-1; pass --force to cascade the task and its incident feedback/notes"
        );
        assert_eq!(records, base());

        // A done task that also bears feedback lists both reasons, joined by "; ".
        let mut records = base();
        let done_feedback = {
            let idx = records
                .iter()
                .position(
                    |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"),
                )
                .unwrap();
            records[idx] = task_record(1, 1, "done");
            records.clone()
        };
        let err = plan_rm_task_decision("foo", &mut records, 1, 1, false, |_| {
            panic!("persist called on a done+feedback refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "task `foo/plan.phase-01.task-1` cannot be removed — it is `done`; it has incident feedback: foo/feedback-1; pass --force to cascade the task and its incident feedback/notes"
        );
        assert_eq!(records, done_feedback);

        // --force cascades the task, its Contains edge, the Feedback reviewing
        // it (and its Reviews edge) and the Note orphaned by the cascade; the
        // unrelated task and phase survive.
        let mut records = base();
        let calls = std::cell::Cell::new(0);
        let seen = std::cell::RefCell::new(Vec::<Vec<Record>>::new());
        plan_rm_task_decision("foo", &mut records, 1, 1, true, |candidate| {
            calls.set(calls.get() + 1);
            seen.borrow_mut().push(candidate.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        let candidate = seen.into_inner().pop().unwrap();
        assert_eq!(candidate, records);
        assert_eq!(
            candidate,
            vec![
                phase(1, None),
                task_record(1, 2, "done"),
                contains_record(1, 2),
                phase(2, None),
            ]
        );

        // A task that is not done and bears no feedback removes without --force.
        let mut records = vec![
            phase(1, None),
            task_record(1, 1, "planned"),
            contains_record(1, 1),
            phase(2, None),
        ];
        plan_rm_task_decision("foo", &mut records, 1, 1, false, |candidate| {
            assert_eq!(candidate, &[phase(1, None), phase(2, None)][..]);
            Ok(())
        })
        .unwrap();
        assert_eq!(records, vec![phase(1, None), phase(2, None)]);

        // A persist error propagates and leaves the caller's records unchanged.
        let mut records = base();
        let expected = [
            phase(1, None),
            task_record(1, 2, "done"),
            contains_record(1, 2),
            phase(2, None),
        ];
        let err = plan_rm_task_decision("foo", &mut records, 1, 1, true, |candidate| {
            assert_eq!(candidate, &expected[..]);
            anyhow::bail!("disk full")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert_eq!(records, base());
    }

    /// Pure planned-remove decision table: the absent-planned-node refusal, the
    /// creates-target refusal naming the creating task FQNs (sorted, deduped)
    /// and the `--force` escape, the `--force` cascade sweeping the PlannedNode,
    /// its parent Contains edge, its incident creates/Reviews/Details edges,
    /// the reviewing Feedback and its Reviews edge and the orphaned Note while
    /// an unrelated planned node and phase survive, a planned node with no
    /// creating task removing WITHOUT `--force`, and a persist error leaving the
    /// caller's records unchanged while propagating the error.
    #[test]
    fn plan_rm_planned_decision_table() {
        let fqn = "rust.apg.fresh";
        let base = || -> Vec<Record> {
            vec![
                phase(1, None),
                Record::PlannedNode {
                    fqn: fqn.into(),
                    kind: "module".into(),
                    name: "fresh".into(),
                    parent: "rust.apg".into(),
                },
                Record::PlannedNode {
                    fqn: "rust.apg.other".into(),
                    kind: "function".into(),
                    name: "other".into(),
                    parent: "rust.apg".into(),
                },
                Record::Contains {
                    from: "rust.apg".into(),
                    to: fqn.into(),
                    properties: NodeProperties::default(),
                },
                Record::FunctionCreate {
                    from: "foo/plan.phase-01.task-2".into(),
                    to: fqn.into(),
                },
                Record::ModuleCreate {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: fqn.into(),
                },
                Record::FileCreate {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: fqn.into(),
                },
                Record::Feedback {
                    fqn: "foo/feedback-1".into(),
                    body: "needs work".into(),
                    status: "open".into(),
                    disposition: String::new(),
                },
                Record::Reviews {
                    from: "foo/feedback-1".into(),
                    to: fqn.into(),
                },
                Record::Note {
                    fqn: "foo/plan.note-1".into(),
                    body: "orphan".into(),
                    kind: String::new(),
                    properties: NodeProperties::default(),
                },
                Record::Details {
                    from: "foo/plan.note-1".into(),
                    to: fqn.into(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let surviving = || -> Vec<Record> {
            vec![
                phase(1, None),
                Record::PlannedNode {
                    fqn: "rust.apg.other".into(),
                    kind: "function".into(),
                    name: "other".into(),
                    parent: "rust.apg".into(),
                },
            ]
        };

        // Absent planned node refuses before touching persist.
        let mut records = base();
        let err = plan_rm_planned_decision("foo", &mut records, "rust.apg.missing", false, |_| {
            panic!("persist called on an absent-planned-node refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no planned node `rust.apg.missing` in plan `foo` — nothing to remove"
        );
        assert_eq!(records, base());

        // Creating tasks refuse without --force, naming each deduped task FQN
        // in sorted order and the escape; persist is not called.
        let mut records = base();
        let err = plan_rm_planned_decision("foo", &mut records, fqn, false, |_| {
            panic!("persist called on a creates-target refusal")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "planned node `rust.apg.fresh` is targeted by a creates task: foo/plan.phase-01.task-1, foo/plan.phase-01.task-2 — pass --force to remove the planned node and its parent Contains edge"
        );
        assert_eq!(records, base());

        // --force cascades the planned node, its parent Contains edge, its
        // creates/Reviews/Details edges, the reviewing Feedback and the
        // orphaned Note; the unrelated planned node and phase survive.
        let mut records = base();
        let calls = std::cell::Cell::new(0);
        let seen = std::cell::RefCell::new(Vec::<Vec<Record>>::new());
        plan_rm_planned_decision("foo", &mut records, fqn, true, |candidate| {
            calls.set(calls.get() + 1);
            seen.borrow_mut().push(candidate.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        let candidate = seen.into_inner().pop().unwrap();
        assert_eq!(candidate, records);
        assert_eq!(candidate, surviving());

        // A planned node with no creating task removes without --force.
        let mut records = vec![
            phase(1, None),
            Record::PlannedNode {
                fqn: "rust.apg.other".into(),
                kind: "function".into(),
                name: "other".into(),
                parent: "rust.apg".into(),
            },
        ];
        plan_rm_planned_decision("foo", &mut records, "rust.apg.other", false, |candidate| {
            assert_eq!(candidate, &[phase(1, None)][..]);
            Ok(())
        })
        .unwrap();
        assert_eq!(records, vec![phase(1, None)]);

        // A persist error propagates and leaves the caller's records unchanged.
        let mut records = base();
        let err = plan_rm_planned_decision("foo", &mut records, fqn, true, |candidate| {
            assert_eq!(candidate, &surviving()[..]);
            anyhow::bail!("disk full")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert_eq!(records, base());
    }

    /// Pure task-status decision table: the four-value transition matrix over
    /// records for the `started`/`done`/`cancelled` targets with each target's
    /// own refusal wording, the absent-task refusal naming the task and
    /// project, the unknown-target refusal, the frozen-latch guard naming the
    /// terminal phase and the task for each target while a sibling latched
    /// phase does not freeze this task, a non-terminal (`Some(false)`) phase
    /// admitting the move, a task FQN without a `.task-` suffix falling through
    /// the latch guard to not-found, and the in-place status write leaving
    /// other tasks untouched.
    #[test]
    fn task_status_decision_table() {
        const TASK: &str = "foo/plan.phase-01.task-1";
        let base = |status: &str| -> Vec<Record> {
            vec![
                phase(1, None),
                task_record(1, 1, status),
                task_record(1, 2, "planned"),
            ]
        };
        let refusal = |target: &str| -> &'static str {
            match target {
                "started" => "only a `planned` task may start",
                "done" => "only a `started` task may be done",
                _ => "only a `planned` or `started` task may be cancelled",
            }
        };

        // The full transition matrix: each (from, target) pair either writes
        // the target onto the task (leaving its sibling planned) or refuses
        // with that target's own wording and leaves the records unchanged.
        for (from, target, ok) in [
            ("planned", "started", true),
            ("planned", "cancelled", true),
            ("planned", "done", false),
            ("started", "done", true),
            ("started", "cancelled", true),
            ("started", "started", false),
            ("done", "started", false),
            ("done", "done", false),
            ("done", "cancelled", false),
            ("cancelled", "started", false),
            ("cancelled", "done", false),
            ("cancelled", "cancelled", false),
        ] {
            let mut records = base(from);
            let result = task_status_decision("foo", &mut records, TASK, target);
            if ok {
                result.unwrap();
                assert_eq!(records, base(target), "from={from} target={target}");
                assert_eq!(records[2], task_record(1, 2, "planned"));
            } else {
                let err = result.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("task `{TASK}` is `{from}` — {}", refusal(target)),
                    "from={from} target={target}"
                );
                assert_eq!(records, base(from), "from={from} target={target}");
            }
        }

        // An absent task refuses naming the task and the plan.
        let mut records = base("planned");
        let err = task_status_decision("foo", &mut records, "foo/plan.phase-01.task-9", "done")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "task `foo/plan.phase-01.task-9` not found in plan `foo`"
        );
        assert_eq!(records, base("planned"));

        // An unknown target word refuses before reading the records.
        let mut records = base("planned");
        let err = task_status_decision("foo", &mut records, TASK, "planned").unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown task status `planned` — the target must be `started`, `done` or `cancelled`"
        );
        assert_eq!(records, base("planned"));

        // A task whose target phase carries its stored completion latch is
        // refused for every target, naming the terminal phase and the task.
        for (from, target) in [
            ("planned", "started"),
            ("started", "done"),
            ("started", "cancelled"),
        ] {
            let latched = || {
                vec![
                    phase(1, Some(true)),
                    task_record(1, 1, from),
                    task_record(1, 2, "planned"),
                ]
            };
            let mut records = latched();
            let err = task_status_decision("foo", &mut records, TASK, target).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "task `{TASK}` — its phase `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so the task may no longer be {target}"
                )
            );
            assert_eq!(records, latched());
        }

        // A different latched phase does not freeze this task.
        let mut records = vec![
            phase(1, None),
            task_record(1, 1, "started"),
            phase(2, Some(true)),
        ];
        task_status_decision("foo", &mut records, TASK, "done").unwrap();
        assert_eq!(
            records,
            vec![
                phase(1, None),
                task_record(1, 1, "done"),
                phase(2, Some(true)),
            ]
        );

        // An explicitly non-terminal phase (`completion: Some(false)`) is not
        // latched and admits the move.
        let mut records = vec![phase(1, Some(false)), task_record(1, 1, "planned")];
        task_status_decision("foo", &mut records, TASK, "started").unwrap();
        assert_eq!(
            records,
            vec![phase(1, Some(false)), task_record(1, 1, "started")]
        );

        // A task FQN with no `.task-` suffix falls through the latch guard to
        // the not-found refusal even when a phase is latched.
        let mut records = vec![phase(1, Some(true)), task_record(1, 1, "planned")];
        let err =
            task_status_decision("foo", &mut records, "foo/plan.phase-01", "done").unwrap_err();
        assert_eq!(
            err.to_string(),
            "task `foo/plan.phase-01` not found in plan `foo`"
        );
        assert_eq!(
            records,
            vec![phase(1, Some(true)), task_record(1, 1, "planned")]
        );
    }

    /// Pure `plan_update_phase_at` decision table: the absent-phase refusal,
    /// the latched (complete/terminal) phase refusal, in-place title-only and
    /// deliverable-only updates preserving the task `Contains` edge and every
    /// `Gates` edge, an omitted (`None`) `prereqs` leaving the outgoing gates
    /// untouched, `--prereq` replacing only the phase's own outgoing `Gates`
    /// set (once, with an incoming gate from a later phase surviving), and a
    /// cycle-forming prereq refused through `push_gate` with the records
    /// unchanged.
    #[test]
    fn plan_update_phase_table() {
        let gate = |from: u32, to: u32| Record::Gates {
            from: format!("foo/plan.phase-{from:02}"),
            to: format!("foo/plan.phase-{to:02}"),
        };
        let base = || -> Vec<Record> {
            vec![
                phase(1, None),
                phase(2, None),
                phase(3, None),
                phase(4, None),
                contains_record(1, 1),
                task_record(1, 1, "started"),
                gate(1, 2),
                gate(3, 1),
            ]
        };
        let gates_from = |records: &[Record], n: u32| -> Vec<String> {
            let from = format!("foo/plan.phase-{n:02}");
            records
                .iter()
                .filter_map(|r| match r {
                    Record::Gates { from: f, to } if f == &from => Some(to.clone()),
                    _ => None,
                })
                .collect()
        };

        // Absent phase refuses before any mutation.
        let mut records = base();
        let err = plan_update_phase_at("foo", &mut records, 9, Some("X"), Some("Y"), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "update phase: `foo/plan.phase-09` is not a phase of `foo` (author it first with `apg plan phase add foo 9 …`)"
        );
        assert_eq!(records, base());

        // A latched (complete/terminal) phase refuses before any mutation.
        let mut latched = vec![
            phase(1, Some(true)),
            contains_record(1, 1),
            task_record(1, 1, "done"),
        ];
        let before = latched.clone();
        let err = plan_update_phase_at(
            "foo",
            &mut latched,
            1,
            Some("X"),
            Some("Y"),
            Some(&["2".to_string()]),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "update phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so its title, deliverable and prereqs may no longer be updated"
        );
        assert_eq!(latched, before);

        // Title-only update is in place: the task Contains edge and both Gates
        // edges (outgoing and incoming) survive untouched.
        let mut records = base();
        plan_update_phase_at("foo", &mut records, 1, Some("P1 renamed"), None, None).unwrap();
        let mut expected = base();
        if let Record::PlanPhase { title, .. } = &mut expected[0] {
            *title = "P1 renamed".into();
        }
        assert_eq!(records, expected);
        assert!(records.contains(&contains_record(1, 1)));
        assert!(records.contains(&task_record(1, 1, "started")));
        assert_eq!(
            gates_from(&records, 1),
            vec!["foo/plan.phase-02".to_string()]
        );
        assert!(records.contains(&gate(3, 1)), "incoming gate survives");

        // Deliverable-only update keeps the title and everything else.
        let mut records = base();
        plan_update_phase_at("foo", &mut records, 1, None, Some("D1 renamed"), None).unwrap();
        let mut expected = base();
        if let Record::PlanPhase { deliverable, .. } = &mut expected[0] {
            *deliverable = "D1 renamed".into();
        }
        assert_eq!(records, expected);

        // An omitted prereqs leaves the outgoing gates untouched.
        let mut records = base();
        plan_update_phase_at("foo", &mut records, 1, None, None, None).unwrap();
        assert_eq!(records, base());

        // --prereq replaces only this phase's outgoing set (no duplicate of
        // phase 2, the new phase 4 added), and the incoming gate 3 -> 1 stays.
        let mut records = base();
        let prereqs = vec!["2".to_string(), "4".to_string()];
        plan_update_phase_at("foo", &mut records, 1, None, None, Some(&prereqs)).unwrap();
        assert_eq!(
            gates_from(&records, 1),
            vec![
                "foo/plan.phase-02".to_string(),
                "foo/plan.phase-04".to_string(),
            ]
        );
        assert_eq!(
            gates_from(&records, 1)
                .iter()
                .filter(|t| *t == "foo/plan.phase-02")
                .count(),
            1,
            "the old outgoing edge is replaced, not duplicated"
        );
        assert!(records.contains(&gate(3, 1)), "incoming gate survives");

        // A cycle-forming prereq is refused through push_gate; with no
        // outgoing edge of its own to remove, the records are unchanged.
        let mut cyclic = vec![phase(1, None), phase(2, None), gate(2, 1)];
        let before = cyclic.clone();
        let err = plan_update_phase_at("foo", &mut cyclic, 1, None, None, Some(&["2".to_string()]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("would create a cycle"), "{err}");
        assert!(err.contains("01 → 02"), "{err}");
        assert_eq!(cyclic, before);
    }

    /// Pure lazy-load table over the in-memory store: a predecessor-written
    /// phase file carrying the retired `plan` line beside a real `plan_phase`
    /// record loads exactly that `PlanPhase` (the `plan` line skipped by name,
    /// never deserialized), and a companion carrying the same retired line
    /// beside a real `Feedback` loads exactly that `Feedback`.
    #[test]
    fn load_store_with_io_skips_retired_plan_line_beside_a_real_record() {
        const LEGACY_PLAN: &str = "{\"type\":\"plan\",\"fqn\":\"foo/plan\",\"title\":\"Legacy\",\"strategy\":\"the old single file\"}\n";
        let apg_root = Path::new("/mem/apg");
        let store_dir = apg_root.join(".trans").join("plan");

        // A phase file: the retired `plan` line is skipped while the
        // neighbouring real `plan_phase` record still loads.
        let phase_path = store_dir.join("phase-1.jsonl");
        let io = LegacyLineIo {
            inner: MemStoreIo::default(),
            path: phase_path.clone(),
            legacy: LEGACY_PLAN.into(),
        };
        io.inner
            .write(&phase_path, &[phase(1, None)], false)
            .unwrap();
        let loaded = load_store_with_io(&io, apg_root, "foo").unwrap();
        assert_eq!(
            loaded,
            vec![phase(1, None)],
            "exactly the real record loads: {loaded:?}"
        );
        assert_eq!(
            io.read(&phase_path).unwrap().unwrap().lines().count(),
            2,
            "the legacy line is present beside the real record"
        );

        // A companion: the retired `plan` line is skipped while the
        // neighbouring real Feedback still loads.
        let companion = apg_root.join(".trans").join("plans").join("foo.jsonl");
        let feedback = Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "b".into(),
            status: "open".into(),
            disposition: String::new(),
        };
        let io = LegacyLineIo {
            inner: MemStoreIo::default(),
            path: companion.clone(),
            legacy: LEGACY_PLAN.into(),
        };
        io.inner
            .write(&companion, std::slice::from_ref(&feedback), false)
            .unwrap();
        let loaded = load_store_with_io(&io, apg_root, "foo").unwrap();
        assert_eq!(
            loaded,
            vec![feedback],
            "exactly the real feedback loads: {loaded:?}"
        );
    }

    /// Frozen-phase guard matrix over the new add/update/rm/status decisions:
    /// with a latched phase (its stored completion latch set), every write into
    /// it is refused naming the terminal phase — `plan_add_task_records`,
    /// `plan_update_task_decision`, `plan_rm_phase_decision` and
    /// `plan_rm_task_decision` (plain and `--force`), and
    /// `task_status_decision` for every target — while an unlatched sibling
    /// phase is still authorable, updatable and status-movable, and adding a
    /// new sibling phase beside the latched one is legal.
    #[test]
    fn frozen_phase_guard_matrix_decisions() {
        const LATCHED_TASK: &str = "foo/plan.phase-01.task-1";
        const SIBLING_TASK: &str = "foo/plan.phase-02.task-1";
        let agents: BTreeSet<String> = ["agent.implementer"]
            .into_iter()
            .map(String::from)
            .collect();
        let components: BTreeSet<String> = ["solution.component.x"]
            .into_iter()
            .map(String::from)
            .collect();
        let universes = || {
            (
                agents.clone(),
                components.clone(),
                BTreeSet::new(),
                BTreeSet::new(),
            )
        };
        let assigned = || vec!["agent.implementer".to_string()];
        let latched = || -> Vec<Record> {
            vec![
                phase(1, Some(true)),
                contains_record(1, 1),
                task_record(1, 1, "started"),
                Record::AssignedTo {
                    from: LATCHED_TASK.into(),
                    to: "agent.implementer".into(),
                },
                Record::Implements {
                    from: LATCHED_TASK.into(),
                    to: "solution.component.x".into(),
                },
                phase(2, None),
            ]
        };
        let terminal = |err: anyhow::Error| -> String {
            let msg = err.to_string();
            assert!(msg.contains("complete (terminal)"), "{msg}");
            assert!(msg.contains("foo/plan.phase-01"), "{msg}");
            msg
        };

        // Adding a task into the latched phase refuses.
        let err = plan_add_task_records(
            "foo",
            &latched(),
            1,
            2,
            "T2",
            &assigned(),
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap_err();
        assert_eq!(
            terminal(err),
            "task under phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so no task may be added to it"
        );

        // Updating a task of the latched phase refuses.
        let err = plan_update_task_decision(
            "foo",
            &latched(),
            1,
            1,
            Some("T1 renamed"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap_err();
        assert_eq!(
            terminal(err),
            "task 1 under phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so its title, assignment, implements and operation edges may no longer be updated"
        );

        // Removing the latched phase refuses on the plain path and with --force.
        for force in [false, true] {
            let mut records = latched();
            let before = records.clone();
            let err = plan_rm_phase_decision("foo", &mut records, 1, force, |_| {
                panic!("persist called on a terminal-latch refusal")
            })
            .unwrap_err();
            assert_eq!(
                terminal(err),
                "phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so it may no longer be removed"
            );
            assert_eq!(records, before);
        }

        // Removing a task of the latched phase refuses on both paths too.
        for force in [false, true] {
            let mut records = latched();
            let before = records.clone();
            let err = plan_rm_task_decision("foo", &mut records, 1, 1, force, |_| {
                panic!("persist called on a terminal-latch refusal")
            })
            .unwrap_err();
            assert_eq!(
                terminal(err),
                "task 1 under phase 1 of `foo` — `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so the task may no longer be removed"
            );
            assert_eq!(records, before);
        }

        // Moving a task of the latched phase's status refuses for every target.
        for target in ["started", "done", "cancelled"] {
            let mut records = latched();
            let before = records.clone();
            let err = task_status_decision("foo", &mut records, LATCHED_TASK, target).unwrap_err();
            assert_eq!(
                terminal(err),
                format!(
                    "task `{LATCHED_TASK}` — its phase `foo/plan.phase-01` is complete (terminal): its stored completion latch is set, so the task may no longer be {target}"
                )
            );
            assert_eq!(records, before);
        }

        // The unlatched sibling phase is still authorable: a task lands in it.
        let added = plan_add_task_records(
            "foo",
            &latched(),
            2,
            1,
            "T1",
            &assigned(),
            Some("solution.component.x"),
            &[],
            universes(),
        )
        .unwrap();
        let mut records = latched();
        records.extend(added);
        assert!(records.contains(&task_record(2, 1, "planned")));

        // ... and updatable.
        let updated = plan_update_task_decision(
            "foo",
            &records,
            2,
            1,
            Some("T1 renamed"),
            None,
            None,
            None,
            universes(),
        )
        .unwrap();
        assert!(updated.contains(&Record::Task {
            fqn: SIBLING_TASK.into(),
            title: "T1 renamed".into(),
            status: "planned".into(),
        }));
        assert!(
            updated.contains(&phase(1, Some(true))),
            "the latched phase is untouched"
        );

        // ... and status-movable.
        let mut records = updated;
        task_status_decision("foo", &mut records, SIBLING_TASK, "started").unwrap();
        assert!(records.contains(&Record::Task {
            fqn: SIBLING_TASK.into(),
            title: "T1 renamed".into(),
            status: "started".into(),
        }));
        assert!(records.contains(&phase(1, Some(true))));

        // A new sibling phase beside the latched one is legal — it is its own
        // phase, not a write into the latched phase.
        let added =
            plan_add_phase_records("foo", &latched(), "foo/plan", 3, "P3", "D", &[]).unwrap();
        assert_eq!(
            added,
            vec![
                phase(3, None),
                Record::Contains {
                    from: "foo/plan".into(),
                    to: "foo/plan.phase-03".into(),
                    properties: NodeProperties::default(),
                },
            ]
        );
    }
}
