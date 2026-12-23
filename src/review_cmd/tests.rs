use super::*;

/// Builds the graph-label set a [`classify_filable_target`] call sees.
fn label_set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// One transient record set for the `review list` decision tables: a code
/// target, the bare plan target, an item with no `Reviews` edge, and a durable
/// layer target.
fn list_records() -> Vec<Record> {
    vec![
        Record::Feedback {
            fqn: "p/feedback-1".into(),
            body: "code target".into(),
            status: "actioned".into(),
            disposition: "fixed".into(),
        },
        Record::Feedback {
            fqn: "p/feedback-2".into(),
            body: "bare plan target".into(),
            status: "open".into(),
            disposition: String::new(),
        },
        Record::Feedback {
            fqn: "p/feedback-3".into(),
            body: "no target".into(),
            status: "open".into(),
            disposition: String::new(),
        },
        Record::Feedback {
            fqn: "p/feedback-4".into(),
            body: "durable target".into(),
            status: "resolved".into(),
            disposition: String::new(),
        },
        Record::Reviews {
            from: "p/feedback-1".into(),
            to: "rust.apg.here".into(),
        },
        Record::Reviews {
            from: "p/feedback-2".into(),
            to: "p/plan".into(),
        },
        Record::Reviews {
            from: "p/feedback-4".into(),
            to: "requirements.requirement.r".into(),
        },
    ]
}

/// Pure in-memory record-list logic of the transient feedback surface.
mod unit {
    use super::*;

    /// `global.constraint.feedback-follows-its-target`: a Feedback dies with
    /// its `Reviews` target — the item and its `Reviews` edge are removed,
    /// every other item and edge survives, on a whole-tree scan and a
    /// restricted scan's delta alike.
    #[test]
    fn prune_feedback_for_departed_targets_filters_the_record_set() {
        let records = vec![
            Record::Module {
                fqn: "rust.apg".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "reviews a departed target".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-2".into(),
                body: "reviews a still-present target".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "rust.apg.gone".into(),
            },
            Record::Reviews {
                from: "foo/feedback-2".into(),
                to: "rust.apg.here".into(),
            },
        ];
        let departed: BTreeSet<String> = ["rust.apg.gone".to_string()].into_iter().collect();

        let (kept, removed) = prune_feedback_for_departed_targets(&records, &departed);
        // Exactly the one item whose target departed, counted once.
        assert_eq!(removed, 1);
        assert_eq!(kept.len(), records.len() - 2);
        // The surviving feedback and its Reviews edge are intact.
        assert!(kept.contains(&Record::Feedback {
            fqn: "foo/feedback-2".into(),
            body: "reviews a still-present target".into(),
            status: "open".into(),
            disposition: String::new(),
        }));
        assert!(kept.contains(&Record::Reviews {
            from: "foo/feedback-2".into(),
            to: "rust.apg.here".into(),
        }));
        // The departed target's feedback and its Reviews edge are gone.
        assert!(!kept.contains(&Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "reviews a departed target".into(),
            status: "open".into(),
            disposition: String::new(),
        }));
        assert!(!kept.contains(&Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "rust.apg.gone".into(),
        }));
        // A non-Feedback record is never touched.
        assert!(kept.contains(&Record::Module {
            fqn: "rust.apg".into(),
        }));

        // A departed target's feedback is pruned with no whole-tree gate: the
        // delta's departed set alone decides (a restricted scan prunes too).
        let (kept_again, removed_again) = prune_feedback_for_departed_targets(&records, &departed);
        assert_eq!(removed_again, 1);
        assert_eq!(kept_again, kept);

        // A feedback item carrying two Reviews edges loses every edge when any
        // target departed; a Reviews edge with no matching Feedback record is
        // never a prune candidate; an empty departed set prunes nothing.
        let records = vec![
            Record::Feedback {
                fqn: "foo/feedback-3".into(),
                body: "two targets".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Feedback {
                fqn: "foo/feedback-4".into(),
                body: "only present".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-3".into(),
                to: "rust.apg.gone".into(),
            },
            Record::Reviews {
                from: "foo/feedback-3".into(),
                to: "rust.apg.here".into(),
            },
            Record::Reviews {
                from: "foo/feedback-4".into(),
                to: "rust.apg.here".into(),
            },
            Record::Reviews {
                from: "not-a-feedback".into(),
                to: "rust.apg.gone".into(),
            },
        ];
        let (kept, removed) = prune_feedback_for_departed_targets(&records, &departed);
        assert_eq!(removed, 1);
        assert_eq!(kept.len(), records.len() - 3);
        assert!(kept.contains(&Record::Feedback {
            fqn: "foo/feedback-4".into(),
            body: "only present".into(),
            status: "open".into(),
            disposition: String::new(),
        }));
        assert!(kept.contains(&Record::Reviews {
            from: "foo/feedback-4".into(),
            to: "rust.apg.here".into(),
        }));
        assert!(kept.contains(&Record::Reviews {
            from: "not-a-feedback".into(),
            to: "rust.apg.gone".into(),
        }));
        assert!(
            !kept
                .iter()
                .any(|r| matches!(r, Record::Feedback { fqn, .. } if fqn == "foo/feedback-3"))
        );
        let (all_kept, none_removed) =
            prune_feedback_for_departed_targets(&records, &BTreeSet::new());
        assert_eq!(none_removed, 0);
        assert_eq!(all_kept, records);
    }

    /// The `review add` usage names the four review-filable target classes and
    /// the refused surface, so a reviewer sees what a target may be.
    #[test]
    fn review_add_usage_names_filable_target_classes() {
        let usage = review_add(&[])
            .expect_err("no target positional refuses with the usage")
            .to_string();
        for expected in [
            "usage: apg review add <target-fqn>",
            "located code (Module/File/Struct/Function)",
            "durable layer node (<layer>.<type>.<name>)",
            "plan-family node (<project>/plan, <project>/plan.phase-<n>, \
             <project>/plan.phase-<n>.task-<k>)",
            "Agent definition (agent.<stem>)",
            "planned code nodes, Feedback nodes and UnresolvedTargets are refused",
        ] {
            assert!(
                usage.contains(expected),
                "review add usage must name `{expected}`, got:\n{usage}"
            );
        }
    }

    /// `classify_filable_target` over the label/target-shape matrix: the four
    /// filable classes, label-priority order, and `Absent` for an unlabelled
    /// target.
    #[test]
    fn classify_filable_target_label_and_shape_decision_table() {
        let empty = label_set(&[]);
        let project = Some("p");

        // The bare plan is recognised from shape alone, before any label lookup.
        assert_eq!(
            classify_filable_target("p/plan", &empty, None).unwrap(),
            FilableTarget::PlanFamily {
                project: "p".into(),
                tier: Layer::Plans,
            }
        );

        // Every code label needs --project and routes to the Implementation mirror.
        for label in ["Module", "Struct", "Function", "File", "UnresolvedTarget"] {
            let labels = label_set(&[label]);
            assert_eq!(
                classify_filable_target("rust.apg.x", &labels, project).unwrap(),
                FilableTarget::Code {
                    project: "p".into(),
                    tier: Layer::Implementation,
                },
                "label {label}"
            );
            let err = classify_filable_target("rust.apg.x", &labels, None)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("rust.apg.x") && err.contains("--project"),
                "label {label} refusal: {err}"
            );
        }

        // A non-code target carrying '/' is plan-family and derives its project
        // from the FQN's first segment (an explicit --project is ignored).
        assert_eq!(
            classify_filable_target(
                "p/plan.phase-01",
                &label_set(&["PlanPhase"]),
                Some("ignored")
            )
            .unwrap(),
            FilableTarget::PlanFamily {
                project: "p".into(),
                tier: Layer::Plans,
            }
        );
        assert_eq!(
            classify_filable_target("p/plan.phase-01.task-1", &label_set(&["Task"]), None).unwrap(),
            FilableTarget::PlanFamily {
                project: "p".into(),
                tier: Layer::Plans,
            }
        );

        // A non-code target without '/' is a durable layer node routed by
        // feedback_tier, needing --project.
        for (target, tier) in [
            ("requirements.requirement.r", Layer::Requirements),
            ("domain.service.s", Layer::Domain),
            ("solution.component.c", Layer::Solution),
            ("implementation.note.n", Layer::Implementation),
            ("global.constraint.c", Layer::Global),
        ] {
            assert_eq!(
                classify_filable_target(target, &label_set(&["Constraint"]), project).unwrap(),
                FilableTarget::DurableLayer {
                    project: "p".into(),
                    tier,
                },
                "{target}"
            );
        }
        let err = classify_filable_target(
            "requirements.requirement.r",
            &label_set(&["Constraint"]),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("durable layer node") && err.contains("--project"),
            "durable refusal: {err}"
        );

        // An Agent definition is its own class, by label or by the agent. FQN
        // shape, and refuses without --project like any no-slash non-code target.
        assert_eq!(
            classify_filable_target("agent.reviewer", &label_set(&["Agent"]), project).unwrap(),
            FilableTarget::Agent {
                project: "p".into(),
                tier: Layer::Global,
            }
        );
        assert_eq!(
            classify_filable_target("agent.reviewer", &label_set(&["Requirement"]), project)
                .unwrap(),
            FilableTarget::Agent {
                project: "p".into(),
                tier: Layer::Global,
            }
        );
        let err = classify_filable_target("agent.reviewer", &label_set(&["Agent"]), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("agent.reviewer") && err.contains("--project"),
            "agent refusal: {err}"
        );

        // The first label in schema order decides: Struct (code) precedes
        // Requirement, and Agent precedes Requirement.
        assert_eq!(
            classify_filable_target(
                "rust.apg.x",
                &label_set(&["Requirement", "Struct"]),
                project
            )
            .unwrap(),
            FilableTarget::Code {
                project: "p".into(),
                tier: Layer::Implementation,
            }
        );
        assert_eq!(
            classify_filable_target("agent.foo", &label_set(&["Requirement", "Agent"]), project)
                .unwrap(),
            FilableTarget::Agent {
                project: "p".into(),
                tier: Layer::Global,
            }
        );

        // No label at all, or only an unrecognised label, is absent.
        assert_eq!(
            classify_filable_target("rust.apg.x", &empty, project).unwrap(),
            FilableTarget::Absent
        );
        assert_eq!(
            classify_filable_target("rust.apg.x", &label_set(&["Bogus"]), project).unwrap(),
            FilableTarget::Absent
        );
        assert_eq!(
            classify_filable_target("p/plan.phase-01", &empty, None).unwrap(),
            FilableTarget::Absent
        );
    }

    /// The absent-target refusal names the target beside the searched project
    /// context, with the detached-branch placeholder when no branch is known.
    #[test]
    fn absent_target_refusal_names_target_and_searched_project_context() {
        let root = Path::new("/repo/main");
        let msg = absent_target_refusal("rust.apg.gone", root, Some("feature/x")).to_string();
        assert!(
            msg.contains("review target `rust.apg.gone` does not exist"),
            "{msg}"
        );
        assert!(msg.contains("/repo/main"), "{msg}");
        assert!(msg.contains("branch `feature/x`"), "{msg}");
        let detached = absent_target_refusal("rust.apg.gone", root, None).to_string();
        assert!(detached.contains("branch `<detached>`"), "{detached}");
    }

    /// `feedback_tier` routes by FQN prefix: the plan family to Plans, each
    /// durable layer prefix to its mirror, and everything else (code, Agent, a
    /// plan target of another project) to Global.
    #[test]
    fn feedback_tier_routes_target_shapes_to_mirror_layers() {
        assert_eq!(feedback_tier("p/plan", "p"), Layer::Plans);
        assert_eq!(feedback_tier("p/plan.phase-1", "p"), Layer::Plans);
        assert_eq!(feedback_tier("p/plan.phase-01.task-2", "p"), Layer::Plans);
        assert_eq!(
            feedback_tier("requirements.requirement.r", "p"),
            Layer::Requirements
        );
        assert_eq!(feedback_tier("domain.service.s", "p"), Layer::Domain);
        assert_eq!(feedback_tier("solution.component.c", "p"), Layer::Solution);
        assert_eq!(
            feedback_tier("implementation.note.n", "p"),
            Layer::Implementation
        );
        assert_eq!(feedback_tier("global.constraint.c", "p"), Layer::Global);
        for target in [
            "other/plan",
            "rust.apg.here",
            "agent.reviewer",
            "requirementsx.x.y",
        ] {
            assert_eq!(feedback_tier(target, "p"), Layer::Global, "{target}");
        }
    }

    /// The lifecycle transition table: action carries its claim disposition,
    /// resolve clears it, reject reopens as `open`/`rejected`; add and list
    /// carry no transition.
    #[test]
    fn lifecycle_transition_status_and_disposition_decision_table() {
        assert_eq!(
            ReviewVerb::Action.lifecycle_transition(Some("fixed")),
            Some(("actioned", Some("fixed")))
        );
        assert_eq!(
            ReviewVerb::Action.lifecycle_transition(Some("wont-fix")),
            Some(("actioned", Some("wont-fix")))
        );
        assert_eq!(ReviewVerb::Action.lifecycle_transition(None), None);
        assert_eq!(
            ReviewVerb::Resolve.lifecycle_transition(None),
            Some(("resolved", None))
        );
        assert_eq!(
            ReviewVerb::Resolve.lifecycle_transition(Some("fixed")),
            Some(("resolved", None))
        );
        assert_eq!(
            ReviewVerb::Reject.lifecycle_transition(None),
            Some(("open", Some("rejected")))
        );
        assert_eq!(ReviewVerb::Add.lifecycle_transition(None), None);
        assert_eq!(ReviewVerb::List.lifecycle_transition(None), None);

        assert_eq!(
            ReviewVerb::Resolve.set_transition(),
            Some(("resolved", None))
        );
        assert_eq!(
            ReviewVerb::Reject.set_transition(),
            Some(("open", Some("rejected")))
        );
        for verb in [ReviewVerb::Add, ReviewVerb::Action, ReviewVerb::List] {
            assert_eq!(verb.set_transition(), None, "{verb:?}");
        }
    }

    /// `action_disposition`: --fix wins over --wont-fix, and neither flag refuses.
    #[test]
    fn action_disposition_selects_fixed_or_wont_fix() {
        assert_eq!(action_disposition(true, false).unwrap(), "fixed");
        assert_eq!(action_disposition(false, true).unwrap(), "wont-fix");
        assert_eq!(action_disposition(true, true).unwrap(), "fixed");
        let err = action_disposition(false, false).unwrap_err().to_string();
        assert!(err.contains("--fix or --wont-fix"), "{err}");
    }

    /// The latched-phase decision table: the latch is read for a phase and its
    /// tasks, and a reject (`open`) is refused only on a latched target while
    /// resolve/action and unlatched/non-plan targets stay allowed.
    #[test]
    fn reject_on_latched_phase_refusal_decision_table() {
        let phase = "p/plan.phase-01";
        let task = "p/plan.phase-01.task-1";
        let latched = vec![Record::PlanPhase {
            fqn: phase.into(),
            number: 1,
            title: "P1".into(),
            deliverable: "d".into(),
            status: "done".into(),
            completion: Some(true),
        }];
        let unlatched = vec![
            Record::PlanPhase {
                fqn: phase.into(),
                number: 1,
                title: "P1".into(),
                deliverable: "d".into(),
                status: "done".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "p/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "d".into(),
                status: "done".into(),
                completion: Some(false),
            },
        ];

        assert_eq!(latched_phase_of_target(phase, "p", &latched), Some(phase));
        assert_eq!(latched_phase_of_target(task, "p", &latched), Some(phase));
        assert_eq!(latched_phase_of_target("p/plan", "p", &latched), None);
        assert_eq!(latched_phase_of_target(phase, "p", &unlatched), None);
        assert_eq!(
            latched_phase_of_target("requirements.requirement.r", "p", &latched),
            None
        );

        for target in [phase, task] {
            let err =
                reject_on_latched_phase_refusal("p/feedback-7", target, "p", "open", &latched)
                    .unwrap_err()
                    .to_string();
            assert!(err.contains("review reject `p/feedback-7`"), "{err}");
            assert!(err.contains(target), "{err}");
            assert!(err.contains(phase), "{err}");
            assert!(err.contains("complete (terminal)"), "{err}");
        }
        assert!(
            reject_on_latched_phase_refusal("p/feedback-7", phase, "p", "resolved", &latched)
                .is_ok()
        );
        assert!(
            reject_on_latched_phase_refusal("p/feedback-7", task, "p", "actioned", &latched)
                .is_ok()
        );
        assert!(
            reject_on_latched_phase_refusal("p/feedback-7", phase, "p", "open", &unlatched).is_ok()
        );
        assert!(
            reject_on_latched_phase_refusal(
                "p/feedback-7",
                "requirements.requirement.r",
                "p",
                "open",
                &latched,
            )
            .is_ok()
        );
    }

    /// `review_list_rows` pairs every Feedback with its Reviews target (or
    /// none, for an item with no edge) and filters to a named target.
    #[test]
    fn review_list_rows_pair_targets_and_filter_to_named_target() {
        let records = list_records();
        let rows = review_list_rows(&records, None);
        assert_eq!(
            rows,
            vec![
                ReviewListRow {
                    fqn: "p/feedback-1".into(),
                    status: "actioned".into(),
                    disposition: "fixed".into(),
                    target: Some("rust.apg.here".into()),
                },
                ReviewListRow {
                    fqn: "p/feedback-2".into(),
                    status: "open".into(),
                    disposition: String::new(),
                    target: Some("p/plan".into()),
                },
                ReviewListRow {
                    fqn: "p/feedback-3".into(),
                    status: "open".into(),
                    disposition: String::new(),
                    target: None,
                },
                ReviewListRow {
                    fqn: "p/feedback-4".into(),
                    status: "resolved".into(),
                    disposition: String::new(),
                    target: Some("requirements.requirement.r".into()),
                },
            ]
        );

        let filtered = review_list_rows(&records, Some("rust.apg.here"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].fqn, "p/feedback-1");
        let filtered = review_list_rows(&records, Some("p/plan"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].fqn, "p/feedback-2");
        // A named target never matches an item with no Reviews edge.
        assert!(review_list_rows(&records, Some("p/feedback-3")).is_empty());
        assert!(review_list_rows(&records, Some("p/does-not-exist")).is_empty());
    }

    /// `review_target_display` markers: `(no target)`, the bare plan as itself
    /// while the store carries a phase, present targets, and `(removed target)`.
    #[test]
    fn review_target_display_marks_absent_and_bare_plan_targets() {
        let bare = "p/plan";
        let present: BTreeSet<String> = ["rust.apg.here".to_string()].into_iter().collect();
        assert_eq!(
            review_target_display(None, bare, true, &present),
            "(no target)"
        );
        assert_eq!(
            review_target_display(Some(bare), bare, true, &present),
            bare
        );
        assert_eq!(
            review_target_display(Some(bare), bare, false, &present),
            "p/plan (removed target)"
        );
        assert_eq!(
            review_target_display(Some("rust.apg.here"), bare, true, &present),
            "rust.apg.here"
        );
        assert_eq!(
            review_target_display(Some("requirements.requirement.r"), bare, true, &present),
            "requirements.requirement.r (removed target)"
        );
    }

    /// `plan_store_has_phases` reads only `PlanPhase` records, and
    /// `review_list_targets_to_resolve` skips the bare plan exactly when the
    /// store proves it and dedupes the remaining targets.
    #[test]
    fn review_list_targets_to_resolve_and_phase_probe_decision_table() {
        assert!(!plan_store_has_phases(&[]));
        assert!(!plan_store_has_phases(&list_records()));
        assert!(plan_store_has_phases(&[Record::PlanPhase {
            fqn: "p/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: String::new(),
            status: String::new(),
            completion: None,
        }]));

        let rows = review_list_rows(&list_records(), None);
        let proven = review_list_targets_to_resolve(&rows, "p/plan", true);
        assert_eq!(proven.len(), 2);
        assert!(proven.contains("rust.apg.here"));
        assert!(proven.contains("requirements.requirement.r"));
        assert!(!proven.contains("p/plan"));
        let unproven = review_list_targets_to_resolve(&rows, "p/plan", false);
        assert_eq!(unproven.len(), 3);
        assert!(unproven.contains("p/plan"));
        assert!(unproven.contains("rust.apg.here"));
        assert!(unproven.contains("requirements.requirement.r"));
    }

    /// The dispatch decision: an empty slice refuses with the usage naming the
    /// five verbs, an unknown token refuses naming the verb, and each known
    /// verb routes to its `ReviewVerb` with extra arguments ignored.
    #[test]
    fn review_dispatch_usage_unknown_and_per_verb_routing() {
        let err = review_dispatch(&[])
            .expect_err("missing subcommand refuses with the usage")
            .to_string();
        assert!(
            err.contains("usage: apg review <add|action|resolve|reject|list>"),
            "{err}"
        );
        for verb in ["add", "action", "resolve", "reject", "list"] {
            assert!(err.contains(verb), "usage must name {verb}: {err}");
        }

        let err = review_dispatch(&["bogus".to_string()])
            .expect_err("unknown subcommand refuses")
            .to_string();
        assert!(
            err.contains("unknown apg review subcommand: bogus"),
            "{err}"
        );

        let cases = [
            (vec!["add"], ReviewVerb::Add),
            (vec!["add", "rust.apg.x", "--body", "b"], ReviewVerb::Add),
            (vec!["action", "p/feedback-1", "--fix"], ReviewVerb::Action),
            (vec!["resolve", "p/feedback-1"], ReviewVerb::Resolve),
            (vec!["reject", "p/feedback-1"], ReviewVerb::Reject),
            (vec!["list"], ReviewVerb::List),
            (vec!["list", "rust.apg.here", "--durable"], ReviewVerb::List),
        ];
        for (args, expected) in cases {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            assert_eq!(review_dispatch(&args).unwrap(), expected, "args {args:?}");
        }
    }

    /// The dispatch-level context guard: every mutating verb runs it before any
    /// target or store resolution; the read `list` stays unguarded on main.
    #[test]
    fn context_guard_requires_project_context_for_mutations_only() {
        for verb in [
            ReviewVerb::Add,
            ReviewVerb::Action,
            ReviewVerb::Resolve,
            ReviewVerb::Reject,
        ] {
            assert!(
                verb.requires_project_context(),
                "{verb:?} must run the project-context guard"
            );
        }
        assert!(!ReviewVerb::List.requires_project_context());
    }

    /// The feedback lifecycle event constructors: `opened` on add, and the
    /// actioned/resolved/rejected transitions each name the current target sha
    /// and the feedback FQN; an unknown status refuses.
    #[test]
    fn feedback_lifecycle_events_name_sha_and_feedback() {
        assert_eq!(
            feedback_opened_event("sha-open", "p/feedback-1"),
            StampEvent::FeedbackOpened {
                sha: "sha-open".into(),
                feedback: "p/feedback-1".into(),
            }
        );
        assert_eq!(
            feedback_transition_event("actioned", "sha-a", "p/feedback-1").unwrap(),
            StampEvent::FeedbackActioned {
                sha: "sha-a".into(),
                feedback: "p/feedback-1".into(),
            }
        );
        assert_eq!(
            feedback_transition_event("resolved", "sha-r", "p/feedback-1").unwrap(),
            StampEvent::FeedbackResolved {
                sha: "sha-r".into(),
                feedback: "p/feedback-1".into(),
            }
        );
        assert_eq!(
            feedback_transition_event("open", "sha-o", "p/feedback-1").unwrap(),
            StampEvent::FeedbackRejected {
                sha: "sha-o".into(),
                feedback: "p/feedback-1".into(),
            }
        );
        let err = feedback_transition_event("bogus", "sha", "p/feedback-1")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown feedback status `bogus`"), "{err}");
    }

    /// `folded_feedback_status` takes the folded event status when the item has
    /// a `feedback-opened` event, and falls back to the requested status only
    /// when the event log carries no opened event for it.
    #[test]
    fn folded_feedback_status_prefers_event_log_over_requested_status() {
        let fqn = "p/feedback-1";
        let events = vec![
            (
                1,
                StampEvent::FeedbackOpened {
                    sha: "sha-open".into(),
                    feedback: fqn.into(),
                },
            ),
            (
                2,
                StampEvent::FeedbackActioned {
                    sha: "sha-a".into(),
                    feedback: fqn.into(),
                },
            ),
        ];
        assert_eq!(folded_feedback_status(&events, fqn, "resolved"), "actioned");
        assert_eq!(folded_feedback_status(&events, fqn, "open"), "actioned");
        assert_eq!(
            folded_feedback_status(&events, "p/feedback-2", "resolved"),
            "resolved"
        );
        assert_eq!(folded_feedback_status(&[], fqn, "open"), "open");
    }
}

/// Two or more pure decision units wired together, still with no I/O.
mod int {
    use super::*;

    /// `review_dispatch` → the verb's context-guard and transition decisions.
    #[test]
    fn dispatch_then_context_guard_and_transition_routing() {
        let verb = |args: &[&str]| -> ReviewVerb {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            review_dispatch(&args).expect("known verb")
        };

        assert!(verb(&["add", "rust.apg.x", "--body", "b"]).requires_project_context());
        assert!(verb(&["action", "p/feedback-1", "--fix"]).requires_project_context());
        assert!(verb(&["resolve", "p/feedback-1"]).requires_project_context());
        assert!(verb(&["reject", "p/feedback-1"]).requires_project_context());
        assert!(!verb(&["list"]).requires_project_context());

        assert_eq!(
            verb(&["resolve", "p/feedback-1"]).set_transition(),
            Some(("resolved", None))
        );
        assert_eq!(
            verb(&["reject", "p/feedback-1"]).set_transition(),
            Some(("open", Some("rejected")))
        );
        assert_eq!(verb(&["add", "rust.apg.x"]).set_transition(), None);
        assert_eq!(verb(&["list"]).set_transition(), None);

        let action = verb(&["action", "p/feedback-1", "--wont-fix"]);
        assert_eq!(
            action.lifecycle_transition(Some(action_disposition(false, true).unwrap())),
            Some(("actioned", Some("wont-fix")))
        );
    }

    /// `review_list_rows` → `plan_store_has_phases`/`review_list_targets_to_resolve`
    /// → `review_target_display`, rendering the four marker cases.
    #[test]
    fn list_rows_feed_target_resolution_and_display_markers() {
        let records = list_records();
        let rows = review_list_rows(&records, None);
        assert_eq!(rows.len(), 4);

        let with_phase = [Record::PlanPhase {
            fqn: "p/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: String::new(),
            status: String::new(),
            completion: None,
        }];
        let has_phases = plan_store_has_phases(&with_phase);
        assert!(has_phases);
        let to_resolve = review_list_targets_to_resolve(&rows, "p/plan", has_phases);
        assert_eq!(to_resolve.len(), 2);
        assert!(!to_resolve.contains("p/plan"));
        assert!(to_resolve.contains("rust.apg.here"));
        assert!(to_resolve.contains("requirements.requirement.r"));

        let present: BTreeSet<String> = ["rust.apg.here".to_string()].into_iter().collect();
        let rendered: Vec<String> = rows
            .iter()
            .map(|row| review_target_display(row.target.as_deref(), "p/plan", has_phases, &present))
            .collect();
        assert_eq!(
            rendered,
            vec![
                "rust.apg.here".to_string(),
                "p/plan".to_string(),
                "(no target)".to_string(),
                "requirements.requirement.r (removed target)".to_string(),
            ]
        );

        // A phase-less store does not prove the bare plan: it is resolved like
        // any other target and renders as removed while absent from `present`.
        assert!(!plan_store_has_phases(&records));
        let phase_less = review_list_targets_to_resolve(&rows, "p/plan", false);
        assert!(phase_less.contains("p/plan"));
        assert_eq!(
            review_target_display(Some("p/plan"), "p/plan", false, &present),
            "p/plan (removed target)"
        );
    }

    /// The event constructors wired into the fold: opened → open, then each
    /// transition names the current target sha and the feedback FQN and folds to
    /// the status the log says, with a final resolve winning.
    #[test]
    fn lifecycle_events_constructed_then_folded_to_feedback_status() {
        let fqn = "p/feedback-1";
        let mut events = vec![(1, feedback_opened_event("sha-open", fqn))];
        assert_eq!(folded_feedback_status(&events, fqn, "resolved"), "open");

        for (status, target_sha, expected) in [
            ("actioned", "sha-a", "actioned"),
            ("resolved", "sha-r", "resolved"),
            ("open", "sha-o", "open"),
        ] {
            let event = feedback_transition_event(status, target_sha, fqn).unwrap();
            match &event {
                StampEvent::FeedbackActioned { sha, feedback }
                | StampEvent::FeedbackResolved { sha, feedback }
                | StampEvent::FeedbackRejected { sha, feedback } => {
                    assert_eq!(
                        (sha.as_str(), feedback.as_str()),
                        (target_sha, fqn),
                        "after {status}"
                    );
                }
                other => panic!("unexpected transition event {other:?}"),
            }
            let seq = events.len() as u64 + 1;
            events.push((seq, event));
            assert_eq!(
                folded_feedback_status(&events, fqn, "actioned"),
                expected,
                "after {status}"
            );
        }

        let seq = events.len() as u64 + 1;
        events.push((
            seq,
            feedback_transition_event("resolved", "sha-final", fqn).unwrap(),
        ));
        assert_eq!(
            folded_feedback_status(&events, fqn, "open"),
            "resolved",
            "the fold is the authority after a final resolve"
        );
    }
}
