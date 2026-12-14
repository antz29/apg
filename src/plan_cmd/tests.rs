use super::*;
use crate::layers::NodeProperties;
use crate::testutil::{nf, task_recs};

/// These operate on in-memory `Record`/`NodeFile` values (validation,
/// rendering, edge linking, coverage semantics).
mod unit {
    use super::*;
    use crate::plan_cmd::store::{
        ProgressRecord, bucket_records, fold_progress, task_status_or_planned,
    };
    use std::collections::BTreeMap;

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
            no_claims: no_claims.into_iter().collect(),
        }
    }

    #[test]
    fn link_phase_edges_keeps_all_gates_and_preserves_other_phases() {
        // Regression: the removal ran inside the loop (only the last edge
        // survived) and removed edges incident to the phase (incoming Gates
        // from a later phase were severed).
        let mut records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            // A later phase gating this one: incoming edge, must survive.
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
        ];
        link_phase_edges("foo/plan.phase-01", &["3".into()], &mut records).unwrap();
        // Outgoing Gates set; the incoming phase-02 → phase-01 gate survives.
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-01" && to == "foo/plan.phase-03"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Gates { from, to }
                if from == "foo/plan.phase-02" && to == "foo/plan.phase-01"
        )));
        // Linking phase-01 to gate phase-02 would close the incoming
        // phase-02 → phase-01 gate into a cycle — rejected.
        assert!(link_phase_edges("foo/plan.phase-01", &["2".into()], &mut records,).is_err());
        // Re-linking replaces, never duplicates.
        link_phase_edges("foo/plan.phase-01", &["4".into()], &mut records).unwrap();
        let gates: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                Record::Gates { from, to } if from == "foo/plan.phase-01" => Some(to.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(gates, vec!["foo/plan.phase-04"]);
    }

    /// A task's assignment contract: exactly one `assigned-to` Agent and exactly
    /// one `implements` Component drawn from the solution layer. Any Agent in
    /// the branch graph's roster is assignable (the roster is not partitioned by
    /// role), and an assigned Agent the roster lacks is classified as drift.
    ///
    /// The validator takes the already-narrowed effective Component as an
    /// `Option<&str>`, so "none" (`None`) and "empty" (`Some("")`) are the two
    /// zero-Component shapes it refuses; a second Component cannot reach it
    /// because the CLI wrappers refuse a repeated `--implements` before the
    /// effective value is narrowed.
    ///
    /// Pure in-memory: the roster is the `BTreeSet` of `agent.<file-stem>` FQNs
    /// the branch graph's Agent nodes carry, the components the solution
    /// layer's Component FQNs.
    #[test]
    fn task_assignment_validation() {
        let roster: BTreeSet<String> = [
            "agent.implementer".to_string(),
            "agent.reviewer".to_string(),
        ]
        .into();
        let components: BTreeSet<String> = [
            "solution.component.app".to_string(),
            "solution.component.other".to_string(),
        ]
        .into();
        let assign = |agent: &str| vec![agent.to_string()];
        let app = Some("solution.component.app");

        // The accepted shape: one roster Agent beside one solution Component.
        validate_task_assignment(&assign("agent.implementer"), app, &roster, &components).unwrap();

        // No implements Component is refused — every task names exactly one.
        let err =
            validate_task_assignment(&assign("agent.implementer"), None, &roster, &components)
                .unwrap_err()
                .to_string();
        assert!(err.contains("exactly one Component"), "{err}");

        // An empty Component FQN is refused too — it names no Component.
        let err =
            validate_task_assignment(&assign("agent.implementer"), Some(""), &roster, &components)
                .unwrap_err()
                .to_string();
        assert!(err.contains("exactly one Component"), "{err}");

        // A Component outside the solution layer is refused.
        let err = validate_task_assignment(
            &assign("agent.implementer"),
            Some("solution.component.ghost"),
            &roster,
            &components,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is not a Component"), "{err}");

        // Any roster Agent is assignable to any task.
        validate_task_assignment(&assign("agent.reviewer"), app, &roster, &components).unwrap();

        // Exactly one assigned-to Agent: none, empty and two are refused.
        assert!(validate_task_assignment(&[], app, &roster, &components).is_err());
        assert!(validate_task_assignment(&assign(""), app, &roster, &components).is_err());
        assert!(
            validate_task_assignment(
                &[
                    "agent.implementer".to_string(),
                    "agent.reviewer".to_string()
                ],
                app,
                &roster,
                &components
            )
            .is_err()
        );

        // An assigned Agent absent from the branch graph's Agent roster is drift.
        let err = validate_task_assignment(&assign("agent.ghost"), app, &roster, &components)
            .unwrap_err()
            .to_string();
        assert!(err.contains("drift"), "{err}");
    }

    /// A task's operation contract (SPEC §5): an empty edge set is a valid
    /// target-less activity; `creates` accepts a planned or still-absent target
    /// but refuses real scanned code; `modifies` accepts real scanned code and a
    /// planned node (a planned target is licensed at verify by an earlier
    /// `creates`), while `deletes` requires real scanned code (a planned or
    /// absent FQN is refused); `renames`/`moves` validate BOTH FQNs — a live
    /// source and a destination that collides with no existing code. Pure
    /// in-memory: the caller supplies the two code universes as `BTreeSet`s.
    #[test]
    fn task_operations_validation() {
        use crate::plan_cmd::authoring::{TaskOperation, validate_task_operations};

        let scanned: BTreeSet<String> = [
            "rust.apg.cmd_scan".to_string(),
            "rust.apg.plan_cmd.authoring.validate_task_assignment".to_string(),
        ]
        .into();
        let planned: BTreeSet<String> =
            ["rust.apg.plan_cmd.authoring.validate_task_operations".to_string()].into();
        let op = |kind: &str, verb: &str, target: &str, new_fqn: &str| TaskOperation {
            kind: kind.to_string(),
            verb: verb.to_string(),
            target: target.to_string(),
            new_fqn: new_fqn.to_string(),
        };
        let check = |ops: &[TaskOperation]| validate_task_operations(ops, &scanned, &planned);

        // An empty edge set is a valid target-less activity.
        assert!(check(&[]).is_ok());

        // creates: planned and absent targets are valid; real code is refused.
        assert!(
            check(&[op(
                "function",
                "creates",
                "rust.apg.plan_cmd.authoring.validate_task_operations",
                ""
            )])
            .is_ok()
        );
        assert!(
            check(&[op(
                "function",
                "creates",
                "rust.apg.plan_cmd.authoring.task_operations_validation",
                ""
            )])
            .is_ok()
        );
        let err = check(&[op("function", "creates", "rust.apg.cmd_scan", "")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("already resolves to scanned code"), "{err}");

        // modifies accepts real scanned code and a planned node; deletes
        // requires real scanned code.
        for verb in ["modifies", "deletes"] {
            assert!(check(&[op("function", verb, "rust.apg.cmd_scan", "")]).is_ok());
        }
        assert!(
            check(&[op(
                "function",
                "modifies",
                "rust.apg.plan_cmd.authoring.validate_task_operations",
                "",
            )])
            .is_ok()
        );
        let err = check(&[op(
            "function",
            "deletes",
            "rust.apg.plan_cmd.authoring.validate_task_operations",
            "",
        )])
        .unwrap_err()
        .to_string();
        assert!(err.contains("planned node"), "{err}");

        // Both verbs refuse a target absent from the scanned graph.
        for verb in ["modifies", "deletes"] {
            let err = check(&[op(
                "function",
                verb,
                "rust.apg.plan_cmd.authoring.task_operations_validation",
                "",
            )])
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
        }

        // renames/moves validate both FQNs: a live source and a non-colliding
        // destination.
        for verb in ["renames", "moves"] {
            assert!(check(&[op("function", verb, "rust.apg.cmd_scan", "rust.apg.fresh")]).is_ok());
            let err = check(&[op(
                "function",
                verb,
                "rust.apg.cmd_scan",
                "rust.apg.plan_cmd.authoring.validate_task_assignment",
            )])
            .unwrap_err()
            .to_string();
            assert!(err.contains("must not collide"), "{verb}: {err}");
            let err = check(&[op(
                "function",
                verb,
                "rust.apg.plan_cmd.authoring.task_operations_validation",
                "rust.apg.fresh",
            )])
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("does not resolve in the scanned graph"),
                "{verb}: {err}"
            );
            let err = check(&[op("function", verb, "rust.apg.cmd_scan", "")])
                .unwrap_err()
                .to_string();
            assert!(err.contains("destination-fqn"), "{verb}: {err}");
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
                review_status: None,
                reviewed_revision: None,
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

        let out = render_phase_tasks(&records, "foo/plan.phase-01");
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
        // stage position: no green review is recorded here, so the stage is
        // `plan` with the done/total task count and no outstanding feedback.
        assert!(out.contains("review: none\n"), "{out}");
        assert!(
            out.contains("stage: plan — 1/2 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// The phase section's review/stage lines read the phase's recorded green
    /// review (its status and short revision), its task statuses and its
    /// outstanding (not `resolved`) feedback: a green review with tasks not yet
    /// done is at `implement`, while every task done is at
    /// `implementation review`. Only unresolved feedback is counted.
    #[test]
    fn render_phase_tasks_reports_review_state_and_stage_position() {
        let mixed_phase = "foo/plan.phase-02";
        let done_task = "foo/plan.phase-02.task-1";
        let open_task = "foo/plan.phase-02.task-2";
        let complete_phase = "foo/plan.phase-03";
        let complete_task = "foo/plan.phase-03.task-1";
        let records = vec![
            // A green review on a content revision; the render shows its short
            // form. One task is done and one planned, so the stage is
            // `implement`.
            Record::PlanPhase {
                fqn: mixed_phase.into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                review_status: Some("green".into()),
                reviewed_revision: Some("deadbeefcafebabe".into()),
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
            // A reviewed phase whose every task is done sits at
            // `implementation review`.
            Record::PlanPhase {
                fqn: complete_phase.into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                review_status: Some("green".into()),
                reviewed_revision: Some("0123456789abcdef".into()),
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

        let mixed = render_phase_tasks(&records, mixed_phase);
        assert!(mixed.contains("review: green @ deadbeef\n"), "{mixed}");
        assert!(
            mixed.contains("stage: implement — 1/2 tasks done, 1 outstanding feedback\n"),
            "{mixed}"
        );

        let complete = render_phase_tasks(&records, complete_phase);
        assert!(
            complete.contains("review: green @ 01234567\n"),
            "{complete}"
        );
        assert!(
            complete.contains(
                "stage: implementation review — 1/1 tasks done, 0 outstanding feedback\n"
            ),
            "{complete}"
        );
    }

    /// A cancelled-out phase is terminal in the task-list stage exactly like a
    /// done one: every task `cancelled` under a green review at the current
    /// revision reaches `implementation review`, never `implement`.
    #[test]
    fn render_phase_tasks_stages_an_all_cancelled_phase_at_implementation_review() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "cancelled".into();
            }
        }
        review_green_at_current(&mut records, 1);
        let out = render_phase_tasks(&records, "foo/plan.phase-01");
        assert!(
            out.contains("stage: implementation review — 1/1 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// With no recorded review the stage stays `plan` however many tasks are
    /// terminal — a cancelled-out phase has not left plan review yet.
    #[test]
    fn render_phase_tasks_stages_an_unreviewed_all_cancelled_phase_at_plan() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "cancelled".into();
            }
        }
        let out = render_phase_tasks(&records, "foo/plan.phase-01");
        assert!(out.contains("review: none\n"), "{out}");
        assert!(
            out.contains("stage: plan — 1/1 tasks done, 0 outstanding feedback\n"),
            "{out}"
        );
    }

    /// `cancelled` counts as terminal beside `done`: a phase mixing a `done`, a
    /// `cancelled` and a still-`planned` task under a green review sits at
    /// `implement` with two of three counted, never at `implementation review`.
    #[test]
    fn render_phase_tasks_stages_a_mixed_phase_at_implement() {
        let phase = "foo/plan.phase-01";
        let mut records = vec![Record::PlanPhase {
            fqn: phase.into(),
            number: 1,
            title: "P".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            review_status: None,
            reviewed_revision: None,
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
        review_green_at_current(&mut records, 1);
        let out = render_phase_tasks(&records, phase);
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
            review_status: None,
            reviewed_revision: None,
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

        let out = render_phase_tasks(&records, phase);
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
                    review_status: None,
                    reviewed_revision: None,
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
        let err = crate::plan_cmd::render::render_phase_tasks_checked(&records(non_numeric), phase)
            .unwrap_err()
            .to_string();
        assert!(err.contains(non_numeric), "{err}");
        assert!(err.contains("`xyz`"), "{err}");

        // A task FQN with no `.task-<k>` segment names the FQN.
        let no_segment = "foo/plan.phase-01.badtask";
        let err = crate::plan_cmd::render::render_phase_tasks_checked(&records(no_segment), phase)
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
                review_status: None,
                reviewed_revision: None,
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

        let own = render_phase_tasks(&records, fqn);
        assert!(own.contains(&format!("- [ ] `{task_fqn}`")), "{own}");

        // The old `<project>/plan.phase-{n:02}` form is a different FQN: no
        // `Contains` edge names it, so no task renders.
        let padded = render_phase_tasks(&records, "foo/plan.phase-07");
        assert!(!padded.contains(task_fqn), "{padded}");
        assert!(padded.contains("0/0 tasks done"), "{padded}");
    }

    #[test]
    fn plan_add_phase_rejects_transitive_gate_cycle() {
        // Phase-1 gates on phase-2, phase-2 gates on phase-3. Adding
        // phase-1 → phase-3 closes 1 → 3 → 2 → 1 — the same
        // `cycle_closing_path` machinery `apg plan link` uses now guards the
        // `plan add phase --prereq` path too (REVIEW: the add arm used to push
        // Gates with no cycle check). Mirrors the spec-side phase_gate_edge
        // test.
        let records = vec![
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: String::new(),
                status: String::new(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: String::new(),
                status: String::new(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: String::new(),
                status: String::new(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Gates {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-02".into(),
            },
        ];
        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-03", &records).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("would create a cycle"), "got: {msg}");
        assert!(msg.contains("01 → 03"), "got: {msg}");
        // A self-gate is rejected (dedicated cycle path).
        let err = push_gate("foo/plan.phase-01", "foo/plan.phase-01", &records).unwrap_err();
        assert!(
            format!("{err:#}").contains("would create a cycle"),
            "got: {err:#}"
        );
        // A benign gate (phase-01 → phase-04) closes nothing.
        push_gate("foo/plan.phase-01", "foo/plan.phase-04", &records).unwrap();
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
            review_status: None,
            reviewed_revision: None,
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
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D2".into(),
                status: "pending".into(),
                review_status: None,
                reviewed_revision: None,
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

    /// Apply `change` to a clone of `base` and assert phase 1's revision moves
    /// away from `expected`.
    fn assert_flipped(base: &[Record], expected: &str, change: impl FnOnce(&mut Vec<Record>)) {
        let mut records = base.to_vec();
        change(&mut records);
        assert_ne!(phase_review_revision(&records, 1), expected);
    }

    /// `phase_review_revision` is deterministic (record order never matters) and
    /// scoped to the named phase: a sibling phase and its task change nothing.
    #[test]
    fn phase_review_revision_is_deterministic_and_ignores_siblings() {
        let base = review_fixture();
        let rev = phase_review_revision(&base, 1);

        // Same records, any storage order -> the same revision.
        let mut reordered = base.clone();
        reordered.reverse();
        assert_eq!(phase_review_revision(&reordered, 1), rev);

        // An absent phase still has a stable revision of its (empty) state.
        assert_eq!(
            phase_review_revision(&base, 3),
            phase_review_revision(&reordered, 3)
        );
        assert_ne!(phase_review_revision(&base, 3), rev);

        // Changing phase 2 — title/deliverable/status, its task, a new Gates
        // edge — leaves phase 1's revision untouched.
        let p2 = find(&base, |r| matches!(r, Record::PlanPhase { number: 2, .. }));
        let t2 = find(
            &base,
            |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-02.task-1"),
        );
        let mut sibling = base.clone();
        if let Record::PlanPhase {
            title,
            deliverable,
            status,
            ..
        } = &mut sibling[p2]
        {
            *title = "P2 changed".into();
            *deliverable = "D2 changed".into();
            *status = "done".into();
        }
        if let Record::Task { title, status, .. } = &mut sibling[t2] {
            *title = "T2 changed".into();
            *status = "done".into();
        }
        sibling.push(Record::Gates {
            from: "foo/plan.phase-02".into(),
            to: "foo/plan.phase-03".into(),
        });
        assert_eq!(phase_review_revision(&sibling, 1), rev);
    }

    /// Every input the revision covers — the phase's own fields, its `Gates`
    /// edge, and each task's title, assignment edges and
    /// operation edges — moves it. A task's status does not: it lives in
    /// `progress.jsonl` (see `phase_review_revision_ignores_task_status`).
    #[test]
    fn phase_review_revision_tracks_phase_and_task_changes() {
        let base = review_fixture();
        let rev = phase_review_revision(&base, 1);
        let p1 = find(&base, |r| matches!(r, Record::PlanPhase { number: 1, .. }));
        let t1 = find(
            &base,
            |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"),
        );

        // Phase title / deliverable / status.
        assert_flipped(&base, &rev, |r| {
            if let Record::PlanPhase { title, .. } = &mut r[p1] {
                *title = "P1 changed".into();
            }
        });
        assert_flipped(&base, &rev, |r| {
            if let Record::PlanPhase { deliverable, .. } = &mut r[p1] {
                *deliverable = "D1 changed".into();
            }
        });
        assert_flipped(&base, &rev, |r| {
            if let Record::PlanPhase { status, .. } = &mut r[p1] {
                *status = "done".into();
            }
        });

        // An added outbound Gates edge.
        assert_flipped(&base, &rev, |r| {
            r.push(Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-03".into(),
            });
        });

        // Task title, and its assignment/implements edges.
        assert_flipped(&base, &rev, |r| {
            if let Record::Task { title, .. } = &mut r[t1] {
                *title = "T1 changed".into();
            }
        });
        assert_flipped(&base, &rev, |r| {
            r.push(Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.other".into(),
            });
        });
        assert_flipped(&base, &rev, |r| {
            r.push(Record::Implements {
                from: "foo/plan.phase-01.task-1".into(),
                to: "solution.component.other".into(),
            });
        });

        // A changed operation-edge target and an added operation edge.
        let op = find(&base, |r| matches!(r, Record::FileModify { .. }));
        assert_flipped(&base, &rev, |r| {
            if let Record::FileModify { to, .. } = &mut r[op] {
                *to = "src/b.rs".into();
            }
        });
        assert_flipped(&base, &rev, |r| {
            r.push(Record::FileCreate {
                from: "foo/plan.phase-01.task-1".into(),
                to: "src/c.rs".into(),
            });
        });
    }

    /// A task's status lives in `progress.jsonl`, not in the plan definition:
    /// flipping it moves no revision, while editing the task's title does. A
    /// sibling phase's records never touch this phase's revision.
    #[test]
    fn phase_review_revision_ignores_task_status() {
        let base = review_fixture();
        let rev = phase_review_revision(&base, 1);
        let t1 = find(
            &base,
            |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"),
        );

        // Both transition directions leave the revision identical.
        for status in ["done", "cancelled"] {
            let mut records = base.clone();
            if let Record::Task { status: s, .. } = &mut records[t1] {
                *s = status.into();
            }
            assert_eq!(phase_review_revision(&records, 1), rev);
        }

        // Editing the task definition still moves it.
        assert_flipped(&base, &rev, |r| {
            if let Record::Task { title, .. } = &mut r[t1] {
                *title = "T1 changed".into();
            }
        });

        // Adding another phase's full record set changes nothing here.
        let mut with_third = base.clone();
        with_third.extend([
            Record::PlanPhase {
                fqn: "foo/plan.phase-03".into(),
                number: 3,
                title: "P3".into(),
                deliverable: "D3".into(),
                status: "pending".into(),
                review_status: None,
                reviewed_revision: None,
                completion: None,
            },
            Record::Contains {
                from: "foo/plan.phase-03".into(),
                to: "foo/plan.phase-03.task-1".into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: "foo/plan.phase-03.task-1".into(),
                title: "T3".into(),
                status: "planned".into(),
            },
        ]);
        assert_eq!(phase_review_revision(&with_third, 1), rev);
    }

    /// The stored completion latch is a milestone, not plan content: flipping it
    /// from `None` to `Some(true)` leaves `phase_review_revision` unchanged, so
    /// a review recorded before the latch stays green at its current revision.
    #[test]
    fn phase_review_revision_ignores_a_stored_completion_latch() {
        let base = review_fixture();
        let rev = phase_review_revision(&base, 1);
        let p1 = find(&base, |r| matches!(r, Record::PlanPhase { number: 1, .. }));

        let mut latched = base.clone();
        if let Record::PlanPhase { completion, .. } = &mut latched[p1] {
            *completion = Some(true);
        }
        assert_eq!(phase_review_revision(&latched, 1), rev);
    }

    /// `green_review_gate` is empty only when every phase is green at its current
    /// revision; a never-reviewed phase is unreviewed and a review whose recorded
    /// revision no longer matches (a phase or task edited after review) is stale.
    #[test]
    fn green_review_gate_flags_unreviewed_and_stale_reviews() {
        let review = |records: &mut Vec<Record>, number: u32| {
            let rev = phase_review_revision(records, number);
            let idx = find(
                records,
                |r| matches!(r, Record::PlanPhase { number: n, .. } if *n == number),
            );
            if let Record::PlanPhase {
                review_status,
                reviewed_revision,
                ..
            } = &mut records[idx]
            {
                *review_status = Some("green".into());
                *reviewed_revision = Some(rev);
            }
        };

        // Both phases reviewed green at their current revision -> no flags.
        let mut records = review_fixture();
        review(&mut records, 1);
        review(&mut records, 2);
        assert_eq!(green_review_gate(&records), (Vec::new(), Vec::new()));

        // A never-reviewed phase is unreviewed.
        let mut unreviewed = records.clone();
        let p1 = find(&unreviewed, |r| {
            matches!(r, Record::PlanPhase { number: 1, .. })
        });
        if let Record::PlanPhase {
            review_status,
            reviewed_revision,
            ..
        } = &mut unreviewed[p1]
        {
            *review_status = None;
            *reviewed_revision = None;
        }
        assert_eq!(green_review_gate(&unreviewed), (vec![1], Vec::new()));

        // A recorded revision that no longer matches is stale.
        let mut stale = records.clone();
        if let Record::PlanPhase {
            reviewed_revision, ..
        } = &mut stale[p1]
        {
            *reviewed_revision = Some("superseded-revision".into());
        }
        assert_eq!(green_review_gate(&stale), (Vec::new(), vec![1]));

        // A status-only flip after its review leaves it green (status is not
        // plan content), while editing a task definition makes it stale.
        let t1 = find(
            &records,
            |r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"),
        );
        let mut flipped = records.clone();
        if let Record::Task { status, .. } = &mut flipped[t1] {
            *status = "done".into();
        }
        assert_eq!(green_review_gate(&flipped), (Vec::new(), Vec::new()));

        let mut edited = records.clone();
        if let Record::Task { title, .. } = &mut edited[t1] {
            *title = "T1 changed".into();
        }
        assert_eq!(green_review_gate(&edited), (Vec::new(), vec![1]));
    }

    /// Record a green review at `number`'s current revision — the shape
    /// `plan review` writes, so the stored revision matches what
    /// `phase_review_revision` recomputes.
    fn review_green_at_current(records: &mut [Record], number: u32) {
        let rev = phase_review_revision(records, number);
        let idx = find(
            records,
            |r| matches!(r, Record::PlanPhase { number: n, .. } if *n == number),
        );
        if let Record::PlanPhase {
            review_status,
            reviewed_revision,
            ..
        } = &mut records[idx]
        {
            *review_status = Some("green".into());
            *reviewed_revision = Some(rev);
        }
    }

    /// `phase_completion` is `Ok(())` — the empty reason set — when every task
    /// is terminal and the review is green at the current revision; a
    /// caller-supplied `blocking` set with nothing in it adds no reason.
    #[test]
    fn phase_completion_accepts_an_all_done_phase() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "done".into();
            }
        }
        review_green_at_current(&mut records, 1);
        assert_eq!(phase_completion(&records, &BTreeSet::new(), 1), Ok(()));
    }

    /// `cancelled` is terminal exactly like `done`: an abandoned-out phase is
    /// complete once reviewed green at its current revision.
    #[test]
    fn phase_completion_accepts_a_cancelled_only_phase() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "cancelled".into();
            }
        }
        review_green_at_current(&mut records, 1);
        assert_eq!(phase_completion(&records, &BTreeSet::new(), 1), Ok(()));
    }

    /// A review recorded at an older revision is stale: editing a task
    /// definition after the review moves `phase_review_revision`, so the
    /// recorded revision no longer matches and the phase is unfinished.
    #[test]
    fn phase_completion_refuses_a_stale_review() {
        let mut records = review_fixture();
        for r in &mut records {
            if let Record::Task { status, .. } = r {
                *status = "done".into();
            }
        }
        review_green_at_current(&mut records, 1);
        let task = records
            .iter_mut()
            .find(|r| matches!(r, Record::Task { fqn, .. } if fqn == "foo/plan.phase-01.task-1"))
            .expect("fixture task present");
        if let Record::Task { title, .. } = task {
            *title = "T1 changed".into();
        }
        let err = phase_completion(&records, &BTreeSet::new(), 1).unwrap_err();
        assert_eq!(
            err,
            vec!["phase 1 has no green review at its current revision".to_string()]
        );
    }

    /// A phase whose `Contains`-derived task set is empty is never complete,
    /// even when its review is green at its current revision.
    #[test]
    fn phase_completion_refuses_a_zero_task_phase() {
        let mut records = vec![Record::PlanPhase {
            fqn: "foo/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: "D1".into(),
            status: "pending".into(),
            review_status: None,
            reviewed_revision: None,
            completion: None,
        }];
        review_green_at_current(&mut records, 1);
        let err = phase_completion(&records, &BTreeSet::new(), 1).unwrap_err();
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
        review_green_at_current(&mut records, 1);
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
        let err = phase_completion(&records, &blocking, 1).unwrap_err();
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
        review_green_at_current(&mut records, 1);
        records.push(Record::Reviews {
            from: "foo/feedback-task".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        let blocking: BTreeSet<String> = ["foo/feedback-task".to_string()].into();
        let err = phase_completion(&records, &blocking, 1).unwrap_err();
        assert_eq!(
            err,
            vec!["feedback `foo/feedback-task` blocks phase 1".to_string()]
        );
    }

    /// The stored latch short-circuits every derived condition: a phase with no
    /// tasks, no review and an unresolved `Feedback` on it fails all three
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
                review_status: None,
                reviewed_revision: None,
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
            phase_completion(&records, &blocking, 1),
            Err(vec![
                "phase 1 has no tasks — a phase whose task set is empty is never complete"
                    .to_string(),
                "phase 1 has no green review at its current revision".to_string(),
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
        assert_eq!(phase_completion(&latched, &blocking, 1), Ok(()));
    }

    /// The `PlanPhase` record's review fields are optional on the wire: an old
    /// JSONL line without them loads as `None`, an unreviewed record omits them
    /// on serialize, and a reviewed record round-trips both.
    #[test]
    fn plan_phase_record_serde_round_trips_review_fields() {
        // Old JSONL lines predate the review fields.
        let old: Record = serde_json::from_str(
            r#"{"type":"plan_phase","fqn":"foo/plan.phase-01","number":1,"title":"P1","deliverable":"D1","status":"pending"}"#,
        )
        .unwrap();
        let Record::PlanPhase {
            review_status,
            reviewed_revision,
            ..
        } = &old
        else {
            panic!("expected a PlanPhase record, got {old:?}");
        };
        assert!(review_status.is_none());
        assert!(reviewed_revision.is_none());

        // An unreviewed record omits the keys (skip_serializing_if).
        let wire = serde_json::to_string(&old).unwrap();
        assert!(!wire.contains("review_status"), "{wire}");
        assert!(!wire.contains("reviewed_revision"), "{wire}");

        // A reviewed record round-trips both fields.
        let reviewed = Record::PlanPhase {
            fqn: "foo/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: "D1".into(),
            status: "pending".into(),
            review_status: Some("green".into()),
            reviewed_revision: Some("abc123".into()),
            completion: None,
        };
        let json = serde_json::to_string(&reviewed).unwrap();
        assert_eq!(serde_json::from_str::<Record>(&json).unwrap(), reviewed);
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

    /// Folding progress lines keeps the last line per FQN, and a task with no
    /// line stays absent (the store reads it as `planned`).
    #[test]
    fn progress_record_fold_is_last_wins_per_fqn() {
        let statuses = fold_progress(vec![
            ProgressRecord {
                fqn: "foo/plan.phase-01.task-1".into(),
                status: "planned".into(),
            },
            ProgressRecord {
                fqn: "foo/plan.phase-01.task-1".into(),
                status: "done".into(),
            },
        ]);
        assert_eq!(
            statuses.get("foo/plan.phase-01.task-1").map(String::as_str),
            Some("done")
        );
        assert!(!statuses.contains_key("foo/plan.phase-01.task-2"));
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

    /// The read-side normaliser maps a task with no stored status (the empty
    /// string) and the legacy stored `pending` to `planned`, passing every live
    /// status through unchanged.
    #[test]
    fn task_status_or_planned_reads_unset_and_legacy_pending_as_planned() {
        assert_eq!(task_status_or_planned(""), "planned");
        assert_eq!(task_status_or_planned("pending"), "planned");
        assert_eq!(task_status_or_planned("planned"), "planned");
        assert_eq!(task_status_or_planned("started"), "started");
        assert_eq!(task_status_or_planned("done"), "done");
        assert_eq!(task_status_or_planned("cancelled"), "cancelled");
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
            review_status: None,
            reviewed_revision: None,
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
        let out = render_phase_tasks(&records, phase);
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
                review_status: None,
                reviewed_revision: None,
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

    /// A folded `resolved` item whose trusted resolve sha trails the target's
    /// recomputed sha blocks — the content moved after it was resolved — and
    /// the blocker set names the item by FQN.
    #[test]
    fn feedback_gate_blocks_resolved_item_behind_the_target_sha_and_names_it() {
        let item = "foo/feedback-1";
        let blocked = feedback_gate(
            &BTreeMap::from([(
                item.to_string(),
                ("resolved".to_string(), Some("sha-before".to_string())),
            )]),
            &BTreeMap::new(),
            &BTreeMap::from([(item.to_string(), "sha-after".to_string())]),
        );
        assert_eq!(blocked, vec![item]);
    }

    /// A folded `resolved` item whose trusted sha matches the target's
    /// recomputed sha passes; the folded log outranks a stale mirror status for
    /// the same item.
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

    /// A mirror `resolved` item with no opened event has no trusted sha and is
    /// never sha-blocked — a differing recomputed target sha must not block it,
    /// because it predates the event log.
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
}
