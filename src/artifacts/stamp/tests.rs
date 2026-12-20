//! Pure in-memory tests for the stamp event model, the audit-state fold and the
//! content sha.
//!
//! Nothing here touches the redb log, the spec lock or the filesystem: the fold
//! is a pure function of the seq-ordered event list, the event model is
//! exercised through serde alone, and `content_sha` is handed its bytes.

use crate::git::state::{IndexEntry, StatusCollection};
use crate::layers::NodeFile;
use crate::schema::Record;
use crate::testutil::{in_edge, node, out_edge};

use super::event::StampEvent;
use super::gate::{Stage, predecessor_requirements};
use super::relevant_set::StampName;
use super::sha::ResolvedEntry;

/// Every event variant, in the order [`WIRE_KINDS`] names them.
fn every_variant() -> [StampEvent; 5] {
    [
        StampEvent::StampIssued {
            sha: "abc123".into(),
            name: "sign-off".into(),
            signer: "alice".into(),
        },
        StampEvent::FeedbackOpened {
            sha: "abc123".into(),
            feedback: "stamp-store/feedback-1".into(),
        },
        StampEvent::FeedbackActioned {
            sha: "abc123".into(),
            feedback: "stamp-store/feedback-1".into(),
        },
        StampEvent::FeedbackResolved {
            sha: "abc123".into(),
            feedback: "stamp-store/feedback-1".into(),
        },
        StampEvent::FeedbackRejected {
            sha: "abc123".into(),
            feedback: "stamp-store/feedback-1".into(),
        },
    ]
}

/// The wire `kind` each [`every_variant`] event serialises to.
const WIRE_KINDS: [&str; 5] = [
    "stamp-issued",
    "feedback-opened",
    "feedback-actioned",
    "feedback-resolved",
    "feedback-rejected",
];

/// The resolved entries for `(path, bytes)` pairs, in the order given.
fn entries(spec: &[(&str, &[u8])]) -> Vec<ResolvedEntry> {
    spec.iter()
        .map(|(path, bytes)| ResolvedEntry {
            path: (*path).into(),
            bytes: bytes.to_vec(),
        })
        .collect()
}

/// The owned form of `paths` — the slices [`merge_tracked_paths`] takes.
fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).into()).collect()
}

/// A `NodeFile` fixture carrying body, two properties, two out-edges (one
/// with edge properties) and one in-edge — the in-memory subject
/// [`node_content_bytes`] folds.
fn node_fixture() -> NodeFile {
    let mut fixture = node("requirements", "requirement", "place-order");
    fixture.body = "Place orders".into();
    fixture
        .properties
        .insert("feature".into(), "ordering".into());
    fixture.properties.insert("short-id".into(), "REQ-1".into());
    let mut parent = out_edge("requires", "requirements.requirement.parent");
    parent.properties.insert("kind".into(), "core".into());
    fixture.out = vec![
        parent,
        out_edge("contains", "requirements.requirement.child"),
    ];
    fixture
        .in_edges
        .push(in_edge("driven-by", "domain.service.orders"));
    fixture
}

/// A status collection whose index carries one entry per path — the in-memory
/// stand-in for a `git status` walk, so [`relevant_paths`] has real paths to
/// filter with no repository, index or filesystem behind them.
fn status_with_paths(paths: &[&str]) -> StatusCollection {
    StatusCollection {
        index: paths
            .iter()
            .map(|path| IndexEntry {
                path: (*path).into(),
                mode: 0o100644,
                oid: "0".repeat(40),
                flags: 0,
            })
            .collect(),
        ..Default::default()
    }
}

/// A plan's `plan_phase` record numbered `number`, carrying `status`.
fn phase(project: &str, number: u32, status: &str) -> Record {
    Record::PlanPhase {
        fqn: format!("{project}/plan.phase-{number:02}"),
        number,
        title: format!("Phase {number}"),
        deliverable: format!("deliverable {number}"),
        status: status.into(),
        completion: None,
    }
}

/// A `task` record task `k` under `project`'s phase `number`, with `status`.
fn task(project: &str, number: u32, k: u32, status: &str) -> Record {
    Record::Task {
        fqn: format!("{project}/plan.phase-{number:02}.task-{k}"),
        title: format!("task {k}"),
        status: status.into(),
    }
}

/// A phase→task `contains` record — the edge [`phase_completion`] derives a
/// phase's task set from.
fn contains(project: &str, number: u32, k: u32) -> Record {
    Record::Contains {
        from: format!("{project}/plan.phase-{number:02}"),
        to: format!("{project}/plan.phase-{number:02}.task-{k}"),
        properties: Default::default(),
    }
}

/// A phase `number`, stored `pending`, with one `done` task `k` — the
/// recorded-progress shape
/// [`plan_definition_text`](super::relevant_set::plan_definition_text) clears,
/// so every plan name projects the phase's declared content alone.
fn derived_complete_phase(project: &str, number: u32, k: u32) -> Vec<Record> {
    vec![
        phase(project, number, "pending"),
        contains(project, number, k),
        task(project, number, k, "done"),
    ]
}

/// The derived-complete records for phase `number` carrying the stored
/// `completion` latch — the state a phase reaches once it owns a non-empty
/// task set, every task is `done` or `cancelled`, a valid
/// `review:implementation-phase-<n>` stamp is present and zero open Feedback
/// reviews the phase or its tasks.
fn latched_complete_phase(project: &str, number: u32, k: u32) -> Vec<Record> {
    let mut records = derived_complete_phase(project, number, k);
    if let Record::PlanPhase { completion, .. } = &mut records[0] {
        *completion = Some(true);
    }
    records
}

/// A `planned_node` record of `kind` at `fqn`, under `parent`.
fn planned(fqn: &str, kind: &str, parent: &str) -> Record {
    Record::PlannedNode {
        fqn: fqn.into(),
        kind: kind.into(),
        name: String::new(),
        parent: parent.into(),
    }
}

/// The rendered `review:` spelling a predecessor name carries — the vocabulary
/// [`predecessor_requirements`] may return, restated here so the order
/// assertion checks a spelling rather than trusting the production renderer.
fn rendered_review(name: StampName) -> &'static str {
    match name {
        StampName::Requirements => "review:requirements",
        StampName::Domain => "review:domain",
        StampName::Solution => "review:solution",
        StampName::Global => "review:global",
        StampName::PlanSkeleton => "review:plan-skeleton",
        other => panic!("a predecessor name is a tier or plan name, never {other:?}"),
    }
}

/// Asserts one row of the pinned predecessor table: `stage` returns exactly
/// `expected`, in ascending rendered-name order (`review:global` before
/// `review:solution`), one entry per name, and never a plan-boundary name.
fn assert_predecessors(stage: Stage, global_touched: bool, expected: &[StampName]) {
    let names = predecessor_requirements(stage, global_touched);
    assert_eq!(
        names, expected,
        "{stage:?} under global_touched={global_touched}"
    );

    let rendered: Vec<&str> = names.iter().copied().map(rendered_review).collect();
    let mut sorted = rendered.clone();
    sorted.sort_unstable();
    assert_eq!(
        rendered, sorted,
        "{stage:?} returned names out of rendered order"
    );
    sorted.dedup();
    assert_eq!(sorted.len(), names.len(), "{stage:?} repeated a name");

    assert!(
        !names.iter().any(|name| matches!(
            name,
            StampName::PhasePreStart(_) | StampName::ImplementationPhase(_)
        )),
        "{stage:?} returned a phase-boundary name"
    );
}

mod unit {
    use std::collections::BTreeMap;

    use crate::layers::Layer;

    use super::super::fold::fold_events;
    use super::super::gate::{effective_stamp, required_stamp_names};
    use super::super::identity::merge_tracked_paths;
    use super::super::relevant_set::{
        StampName, feedback_plan_definition_text, feedback_target_paths, layers,
        node_content_bytes, parse_name, plan_definition_text, plan_touched_files, relevant_paths,
        relevant_prefixes,
    };
    use super::super::sha::content_sha;
    use super::*;

    /// Every variant survives a JSON round-trip unchanged: serde's
    /// internally-tagged representation loses nothing.
    #[test]
    fn stamp_event_json_round_trips_every_variant() {
        for event in every_variant() {
            let json = serde_json::to_string(&event).expect("serialising a stamp event");
            let back: StampEvent =
                serde_json::from_str(&json).expect("deserialising a stamp event");
            assert_eq!(back, event, "round-trip changed the event");
        }
    }

    /// The serialised `kind` is the kebab-case wire value, and every variant
    /// carries the sha it concerns.
    #[test]
    fn stamp_event_wire_kind_and_sha_are_present_on_every_variant() {
        for (event, kind) in every_variant().into_iter().zip(WIRE_KINDS) {
            let value = serde_json::to_value(&event).expect("serialising a stamp event");
            assert_eq!(value["kind"].as_str(), Some(kind));
            assert_eq!(value["sha"].as_str(), Some("abc123"));
        }
    }

    /// The fold sorts its entries first, so any permutation of the same set
    /// yields the same sha.
    #[test]
    fn permuted_entry_order_yields_one_sha() {
        let spec = [
            ("apg/layers/domain/service.md", &b"service"[..]),
            ("apg/layers/requirements/req.md", &b"requirement"[..]),
            ("apg/layers/global/law.md", &b"law"[..]),
        ];
        let forward = entries(&spec);
        let mut reversed = entries(&spec);
        reversed.reverse();

        assert_eq!(content_sha(&forward), content_sha(&reversed));
    }

    /// Path and content are length-prefixed, so entry pairs that alias under a
    /// naive concatenation (`"ab" + "c"` and `"a" + "bc"`) hash differently.
    #[test]
    fn shifted_path_content_boundaries_yield_different_shas() {
        let ab_c = entries(&[("ab", &b"c"[..])]);
        let a_bc = entries(&[("a", &b"bc"[..])]);

        assert_ne!(content_sha(&ab_c), content_sha(&a_bc));
    }

    /// The layer sets nest: every layer a narrower name covers is covered by a
    /// broader one, so a broader stamp never hashes less than a narrower one —
    /// and `global` is in all three, since the laws bind every tier.
    #[test]
    fn layer_sets_grow_cumulatively_and_always_hold_global() {
        let requirements = layers(StampName::Requirements);
        let domain = layers(StampName::Domain);
        let solution = layers(StampName::Solution);

        assert!(requirements.iter().all(|layer| domain.contains(layer)));
        assert!(domain.iter().all(|layer| solution.contains(layer)));
        for set in [requirements, domain, solution] {
            assert!(
                set.contains(&Layer::Global),
                "{set:?} omits the global layer"
            );
        }
    }

    /// The prefixes are the layer dirs under `apg/layers/`, so they nest the
    /// same way, and every name reaches `apg/layers/global`.
    #[test]
    fn relevant_prefixes_grow_cumulatively_and_include_the_global_layer() {
        let requirements = relevant_prefixes(StampName::Requirements);
        let domain = relevant_prefixes(StampName::Domain);
        let solution = relevant_prefixes(StampName::Solution);

        assert!(requirements.iter().all(|prefix| domain.contains(prefix)));
        assert!(domain.iter().all(|prefix| solution.contains(prefix)));
        for prefixes in [&requirements, &domain, &solution] {
            assert!(
                prefixes
                    .iter()
                    .any(|prefix| prefix.as_str() == "apg/layers/global"),
                "{prefixes:?} omits apg/layers/global"
            );
        }
    }

    /// A global path is relevant to every name, a domain path only from `Domain`
    /// up, and a path outside the layer tree is relevant to none.
    #[test]
    fn relevant_paths_hold_the_global_path_and_grow_cumulatively() {
        const GLOBAL: &str = "apg/layers/global/constraint/law.json";
        const DOMAIN: &str = "apg/layers/domain/service/service.json";
        let status = status_with_paths(&[
            "apg/layers/requirements/requirement/req.json",
            DOMAIN,
            "apg/layers/solution/component/component.json",
            GLOBAL,
            "src/main.rs",
        ]);

        let requirements = relevant_paths(StampName::Requirements, &status);
        let domain = relevant_paths(StampName::Domain, &status);
        let solution = relevant_paths(StampName::Solution, &status);

        for paths in [&requirements, &domain, &solution] {
            assert!(
                paths.iter().any(|path| path.as_str() == GLOBAL),
                "{paths:?} omits {GLOBAL}"
            );
        }
        assert!(requirements.iter().all(|path| domain.contains(path)));
        assert!(domain.iter().all(|path| solution.contains(path)));
        assert!(!requirements.iter().any(|path| path.as_str() == DOMAIN));
        assert!(domain.iter().any(|path| path.as_str() == DOMAIN));
        assert!(solution.iter().any(|path| path.as_str() == DOMAIN));
        assert!(solution.iter().all(|path| !path.starts_with("src/")));
    }

    /// A located code target's paths are the file(s) its FQN resolves to in the
    /// caller's code-path map: a struct or function its one source file, a file
    /// itself, a module every file it directly contains — and an FQN the map
    /// does not hold selects nothing.
    #[test]
    fn feedback_target_paths_select_a_located_code_nodes_containing_file() {
        let mut code_paths = BTreeMap::new();
        code_paths.insert(
            "rust.apg.cmd_scan".to_string(),
            vec!["src/scan.rs".to_string()],
        );
        code_paths.insert("src/main.rs".to_string(), vec!["src/main.rs".to_string()]);
        code_paths.insert(
            "rust.apg".to_string(),
            vec!["src/main.rs".to_string(), "src/lib.rs".to_string()],
        );

        assert_eq!(
            feedback_target_paths("rust.apg.cmd_scan", "demo", &code_paths, &[]),
            strings(&["src/scan.rs"])
        );
        assert_eq!(
            feedback_target_paths("src/main.rs", "demo", &code_paths, &[]),
            strings(&["src/main.rs"])
        );
        assert_eq!(
            feedback_target_paths("rust.apg", "demo", &code_paths, &[]),
            strings(&["src/lib.rs", "src/main.rs"])
        );
        assert!(feedback_target_paths("rust.apg.absent", "demo", &code_paths, &[]).is_empty());
    }

    /// A durable authored target is its own node file under the layer tree,
    /// derived from its FQN's layer, type and name.
    #[test]
    fn feedback_target_paths_map_a_durable_node_to_its_own_node_file() {
        for (target, node_file) in [
            (
                "domain.service.checkout",
                "apg/layers/domain/service/checkout.json",
            ),
            (
                "requirements.requirement.place-order",
                "apg/layers/requirements/requirement/place-order.json",
            ),
        ] {
            assert_eq!(
                feedback_target_paths(target, "demo", &BTreeMap::new(), &[]),
                strings(&[node_file]),
                "{target}"
            );
        }
    }

    /// An `agent.<stem>` target is its `.opencode/agents/<stem>.md` definition
    /// file, the source a review of that agent reads; a malformed agent target
    /// and the non-filable shapes — `Feedback`, an `UnresolvedTarget` — select
    /// no path.
    #[test]
    fn feedback_target_paths_map_an_agent_to_its_definition_file() {
        assert_eq!(
            feedback_target_paths(
                "agent.implementation-phase-reviewer",
                "demo",
                &BTreeMap::new(),
                &[],
            ),
            strings(&[".opencode/agents/implementation-phase-reviewer.md"])
        );

        for target in [
            "agent.",
            "agent.has/slash",
            "demo/feedback-1",
            "fmt.Errorf",
            "rust.apg.planned_fn",
        ] {
            assert!(
                feedback_target_paths(target, "demo", &BTreeMap::new(), &[]).is_empty(),
                "{target}"
            );
        }
    }

    /// A plan-family target selects the plan store's content files — what the
    /// corresponding plan name's sha reads — and drops `progress.jsonl`, so a
    /// task's status flip never moves a plan target's filing set.
    #[test]
    fn feedback_target_paths_return_the_plan_store_content_and_drop_progress() {
        let store = strings(&[
            "apg/.trans/plan/phase-01.jsonl",
            "apg/.trans/plan/tasks-01.jsonl",
            "apg/.trans/plan/planned.jsonl",
            "apg/.trans/plan/progress.jsonl",
        ]);

        for target in ["demo/plan.phase-01", "demo/plan.phase-01.task-2"] {
            assert_eq!(
                feedback_target_paths(target, "demo", &BTreeMap::new(), &store),
                strings(&[
                    "apg/.trans/plan/phase-01.jsonl",
                    "apg/.trans/plan/planned.jsonl",
                    "apg/.trans/plan/tasks-01.jsonl",
                ]),
                "{target}"
            );
        }
    }

    /// A plan-family feedback target folds its definition alone: a task target
    /// its task record, edges and the planned node its creates name; a phase
    /// target the phase definition and its tasks; the whole plan every phase
    /// and task — never a sibling, a later phase or an unrelated record.
    #[test]
    fn feedback_plan_definition_text_folds_task_phase_and_plan_alone() {
        let task_one = "demo/plan.phase-01.task-1";
        let task_two = "demo/plan.phase-01.task-2";
        let task_three = "demo/plan.phase-02.task-1";

        let records = [
            phase("demo", 1, "done"),
            phase("demo", 2, "done"),
            task("demo", 1, 1, "done"),
            task("demo", 1, 2, "done"),
            task("demo", 2, 1, "done"),
            contains("demo", 1, 1),
            Record::AssignedTo {
                from: task_one.into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: task_one.into(),
                to: "solution.component.relevant-set-resolver".into(),
            },
            Record::FileCreate {
                from: task_one.into(),
                to: "src/one.rs".into(),
            },
            Record::FileModify {
                from: task_one.into(),
                to: "src/a.rs".into(),
            },
            Record::Target {
                from: task_one.into(),
                to: "src/moved.rs".into(),
            },
            Record::FileCreate {
                from: task_two.into(),
                to: "src/two.rs".into(),
            },
            Record::FileModify {
                from: task_three.into(),
                to: "src/other.rs".into(),
            },
            Record::Gates {
                from: "demo/plan.phase-02".into(),
                to: "demo/plan.phase-01".into(),
            },
            planned("src/one.rs", "file", ""),
            planned("src/two.rs", "file", ""),
            planned("src/unrelated.rs", "file", ""),
            Record::Component {
                fqn: "solution.component.relevant-set-resolver".into(),
                name: "relevant-set-resolver".into(),
                body: String::new(),
                properties: Default::default(),
            },
            Record::Feedback {
                fqn: "demo/feedback-1".into(),
                body: "a review item".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "demo/feedback-1".into(),
                to: "demo/plan.phase-01".into(),
            },
        ];

        let render = |expected: &[Record]| {
            let mut lines: Vec<String> = expected
                .iter()
                .map(|record| serde_json::to_string(record).expect("plan record serialises"))
                .collect();
            lines.sort();
            lines.join("\n")
        };

        let expected_task = render(&[
            task("demo", 1, 1, ""),
            Record::AssignedTo {
                from: task_one.into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: task_one.into(),
                to: "solution.component.relevant-set-resolver".into(),
            },
            Record::FileCreate {
                from: task_one.into(),
                to: "src/one.rs".into(),
            },
            Record::FileModify {
                from: task_one.into(),
                to: "src/a.rs".into(),
            },
            Record::Target {
                from: task_one.into(),
                to: "src/moved.rs".into(),
            },
            planned("src/one.rs", "file", ""),
        ]);
        assert_eq!(
            feedback_plan_definition_text(task_one, "demo", &records).unwrap(),
            Some(expected_task),
            "a task target must fold its task record, edges and created planned node alone"
        );

        let expected_phase = render(&[
            phase("demo", 1, ""),
            task("demo", 1, 1, ""),
            task("demo", 1, 2, ""),
            Record::AssignedTo {
                from: task_one.into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: task_one.into(),
                to: "solution.component.relevant-set-resolver".into(),
            },
            Record::FileCreate {
                from: task_one.into(),
                to: "src/one.rs".into(),
            },
            Record::FileModify {
                from: task_one.into(),
                to: "src/a.rs".into(),
            },
            Record::Target {
                from: task_one.into(),
                to: "src/moved.rs".into(),
            },
            Record::FileCreate {
                from: task_two.into(),
                to: "src/two.rs".into(),
            },
            planned("src/one.rs", "file", ""),
            planned("src/two.rs", "file", ""),
        ]);
        assert_eq!(
            feedback_plan_definition_text("demo/plan.phase-01", "demo", &records).unwrap(),
            Some(expected_phase),
            "a phase target must fold the phase definition and its tasks alone"
        );

        let expected_plan = render(&[
            phase("demo", 1, ""),
            phase("demo", 2, ""),
            task("demo", 1, 1, ""),
            task("demo", 1, 2, ""),
            task("demo", 2, 1, ""),
            Record::AssignedTo {
                from: task_one.into(),
                to: "agent.implementer".into(),
            },
            Record::Implements {
                from: task_one.into(),
                to: "solution.component.relevant-set-resolver".into(),
            },
            Record::FileCreate {
                from: task_one.into(),
                to: "src/one.rs".into(),
            },
            Record::FileModify {
                from: task_one.into(),
                to: "src/a.rs".into(),
            },
            Record::Target {
                from: task_one.into(),
                to: "src/moved.rs".into(),
            },
            Record::FileCreate {
                from: task_two.into(),
                to: "src/two.rs".into(),
            },
            Record::FileModify {
                from: task_three.into(),
                to: "src/other.rs".into(),
            },
            Record::Gates {
                from: "demo/plan.phase-02".into(),
                to: "demo/plan.phase-01".into(),
            },
            planned("src/one.rs", "file", ""),
            planned("src/two.rs", "file", ""),
            planned("src/unrelated.rs", "file", ""),
        ]);
        assert_eq!(
            feedback_plan_definition_text("demo/plan", "demo", &records).unwrap(),
            Some(expected_plan),
            "the whole-plan target must fold every phase and task"
        );

        assert_eq!(
            feedback_plan_definition_text(
                "rust.apg.artifacts.stamp.relevant_set",
                "demo",
                &records
            )
            .unwrap(),
            None,
            "a code target is not plan-family"
        );
    }

    /// The skeleton arm selects phase metadata alone, so authoring a task leaves
    /// it untouched — while that phase's own arm and the holistic arm both pick
    /// the task up.
    #[test]
    fn skeleton_projection_ignores_an_added_task_while_phase_and_holistic_capture_it() {
        let base = [phase("demo", 1, "pending"), phase("demo", 2, "pending")];
        let mut with_task = base.to_vec();
        with_task.push(task("demo", 1, 1, "pending"));

        let skeleton = |records: &[Record]| plan_definition_text(StampName::PlanSkeleton, records);

        assert_eq!(
            skeleton(&base),
            skeleton(&with_task),
            "the skeleton moved when a task was added"
        );
        assert_ne!(
            plan_definition_text(StampName::PlanPhase(1), &base),
            plan_definition_text(StampName::PlanPhase(1), &with_task),
            "the phase arm ignored its own task"
        );
        assert_ne!(
            plan_definition_text(StampName::PlanHolistic, &base),
            plan_definition_text(StampName::PlanHolistic, &with_task),
            "the holistic arm ignored a phase's task"
        );
    }

    /// Progress — a phase's status and a task's status — is cleared and feedback
    /// records dropped, so neither a status clear nor an added feedback item
    /// moves any arm's text.
    #[test]
    fn status_review_and_feedback_never_move_a_plan_names_definition() {
        let base = [phase("demo", 1, "done"), task("demo", 1, 1, "done")];
        let cleared = [phase("demo", 1, ""), task("demo", 1, 1, "")];

        let mut with_feedback = base.to_vec();
        with_feedback.push(Record::Feedback {
            fqn: "demo/feedback-1".into(),
            body: "a review item".into(),
            status: "open".into(),
            disposition: String::new(),
        });
        with_feedback.push(Record::Reviews {
            from: "demo/feedback-1".into(),
            to: "demo/plan.phase-01".into(),
        });

        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanHolistic,
        ] {
            let text = plan_definition_text(name, &base);
            assert_eq!(
                text,
                plan_definition_text(name, &cleared),
                "{name:?}: clearing status moved the definition"
            );
            assert_eq!(
                text,
                plan_definition_text(name, &with_feedback),
                "{name:?}: an added feedback item moved the definition"
            );
        }
    }

    /// The stored completion latch is cleared beside status, so a latch flip
    /// never moves any arm's text — the two fixtures differ only in
    /// `completion`.
    #[test]
    fn completion_latch_never_moves_a_plan_names_definition() {
        let unlatched = derived_complete_phase("demo", 1, 1);
        let latched = latched_complete_phase("demo", 1, 1);

        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanHolistic,
        ] {
            let text = plan_definition_text(name, &unlatched);
            assert_eq!(
                text,
                plan_definition_text(name, &latched),
                "{name:?}: flipping the completion latch moved the definition"
            );
        }
    }

    /// The holistic arm's definition is a superset of each single phase's: every
    /// line a phase name projects is present in the whole-plan projection.
    #[test]
    fn holistic_definition_contains_every_phases_definition() {
        let records = [
            phase("demo", 1, "done"),
            task("demo", 1, 1, "done"),
            phase("demo", 2, "done"),
            task("demo", 2, 1, "done"),
        ];
        let phase_one = plan_definition_text(StampName::PlanPhase(1), &records);
        let phase_two = plan_definition_text(StampName::PlanPhase(2), &records);
        let holistic = plan_definition_text(StampName::PlanHolistic, &records);
        let holistic_lines: Vec<&str> = holistic.lines().collect();

        for phase_text in [&phase_one, &phase_two] {
            for line in phase_text.lines() {
                assert!(
                    holistic_lines.contains(&line),
                    "holistic omits a phase line: {line}"
                );
            }
        }
        assert_ne!(phase_one, phase_two, "the two phases projected identically");
        assert!(
            holistic.lines().count() > phase_one.lines().count(),
            "holistic did not cover more than one phase"
        );
    }

    /// A plan name never restates its layers: every plan arm covers exactly the
    /// `Solution` layer set and its prefixes.
    #[test]
    fn plan_names_cover_the_solution_layer_set() {
        let solution_layers = layers(StampName::Solution);
        let solution_prefixes = relevant_prefixes(StampName::Solution);

        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanHolistic,
        ] {
            assert_eq!(
                layers(name),
                solution_layers,
                "{name:?} restated its layers"
            );
            assert_eq!(
                relevant_prefixes(name),
                solution_prefixes,
                "{name:?} restated its prefixes"
            );
        }
    }

    /// Every resolution arm of `plan_touched_files` lands a file: a `file`
    /// target is its path, a planned struct/function walks its parent chain to
    /// the planned file, scanned code resolves through `code_paths`, a
    /// rename/move destination is included — and the excluded trees are dropped.
    #[test]
    fn touched_files_resolve_each_target_form_and_drop_the_excluded_trees() {
        const TASK: &str = "demo/plan.phase-01.task-1";
        let records = [
            phase("demo", 1, "done"),
            task("demo", 1, 1, "done"),
            planned("src/planned.rs", "file", ""),
            planned("demo.proj.Store", "struct", "src/planned.rs"),
            planned("demo.proj.Store.load", "function", "demo.proj.Store"),
            Record::FileModify {
                from: TASK.into(),
                to: "src/a.rs".into(),
            },
            Record::StructCreate {
                from: TASK.into(),
                to: "demo.proj.Store".into(),
            },
            Record::FunctionCreate {
                from: TASK.into(),
                to: "demo.proj.Store.load".into(),
            },
            Record::ModuleModify {
                from: TASK.into(),
                to: "rust.apg".into(),
            },
            Record::FileRename {
                from: TASK.into(),
                to: "src/old.rs".into(),
            },
            Record::Target {
                from: TASK.into(),
                to: "src/new.rs".into(),
            },
            Record::FileModify {
                from: TASK.into(),
                to: "apg/backlog/item.md".into(),
            },
            Record::FileModify {
                from: TASK.into(),
                to: "apg/logs/log.txt".into(),
            },
        ];
        let mut code_paths = BTreeMap::new();
        code_paths.insert(
            "rust.apg".to_string(),
            vec!["src/main.rs".to_string(), "src/lib.rs".to_string()],
        );

        let touched = plan_touched_files(StampName::PlanPhase(1), &records, &code_paths);

        let expected: Vec<String> = [
            "src/a.rs",
            "src/lib.rs",
            "src/main.rs",
            "src/new.rs",
            "src/old.rs",
            "src/planned.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(touched, expected);
    }

    /// A `file` target that is not repository-relative contributes no path: an
    /// absolute FQN, an empty one and a path carrying a `.` or `..` segment are
    /// all dropped, while a repository-relative path still lands — and the
    /// backlog filter keeps dropping `apg/backlog/**` and `apg/logs/**`.
    #[test]
    fn touched_files_drop_non_repository_relative_paths() {
        const TASK: &str = "demo/plan.phase-01.task-1";
        let file_modify = |to: &str| Record::FileModify {
            from: TASK.into(),
            to: to.into(),
        };
        let records = [
            phase("demo", 1, "done"),
            task("demo", 1, 1, "done"),
            Record::FileCreate {
                from: TASK.into(),
                to: "/todo/new.ts".into(),
            },
            file_modify(""),
            file_modify("./todo/dot.ts"),
            file_modify("todo/../up.ts"),
            file_modify("todo/new.ts"),
            file_modify("apg/backlog/item.md"),
            file_modify("apg/logs/log.txt"),
        ];
        let code_paths = BTreeMap::new();

        let touched = plan_touched_files(StampName::PlanPhase(1), &records, &code_paths);

        assert_eq!(touched, vec!["todo/new.ts".to_string()]);
    }

    /// The union keeps both halves — an index-only staged addition and a
    /// HEAD-only staged deletion — admits a path carried by both once, and
    /// returns the set sorted, so input order and duplication both vanish.
    #[test]
    fn merge_tracked_paths_keeps_both_halves_sorted_and_deduplicated() {
        let index = strings(&[
            "src/lib.rs",                 // staged addition: index only
            "apg/layers/global/law.json", // tracked in both halves
            "tests/e2e.rs",
        ]);
        let head = strings(&[
            "src/gone.rs", // staged deletion: still in HEAD, no longer indexed
            "tests/e2e.rs",
            "apg/layers/global/law.json",
        ]);

        assert_eq!(
            merge_tracked_paths(&index, &head),
            strings(&[
                "apg/layers/global/law.json",
                "src/gone.rs",
                "src/lib.rs",
                "tests/e2e.rs",
            ])
        );
        assert!(merge_tracked_paths(&[], &[]).is_empty());
    }

    /// Each excluded prefix's root and every path under it is dropped from
    /// whichever half carries it, while a path that merely shares the prefix's
    /// leading characters survives.
    #[test]
    fn merge_tracked_paths_drops_the_excluded_trees() {
        let index = strings(&["apg/backlog/item.md", "apg/logs/change.log", "src/main.rs"]);
        let head = strings(&[
            "apg/backlog",
            "apg/logs",
            "apg/logs/old.log",
            "apg/backlogged.md",
        ]);

        assert_eq!(
            merge_tracked_paths(&index, &head),
            strings(&["apg/backlogged.md", "src/main.rs"])
        );
    }

    /// The grant table's key set equals the reviewer-agent stems shipped in
    /// [`crate::install::AGENTS`], in both directions: a missing reviewer row or
    /// an author/builder/navigator/researcher row on either side fails.
    ///
    /// The `AGENTS` side derives reviewers from the stem convention — a
    /// definition-file stem ending in `-review` or `-reviewer` — not from the
    /// grant table. The three reviewer templates grant `apg_stamp`; this pin
    /// only asserts that the derived set and the grant keys agree.
    #[test]
    fn grant_table_keys_equal_the_reviewer_agent_stems() {
        use crate::install::AGENTS;

        use super::super::grant::GRANTS;

        let mut keys: Vec<String> = GRANTS
            .iter()
            .map(|(agent, _)| (*agent).to_owned())
            .collect();
        keys.sort();

        let mut reviewers: Vec<String> = AGENTS
            .iter()
            .filter_map(|(file, _)| {
                let stem = file.strip_suffix(".md")?;
                let reviewer = stem.ends_with("-review") || stem.ends_with("-reviewer");
                reviewer.then(|| format!("agent.{stem}"))
            })
            .collect();
        reviewers.sort();

        assert_eq!(
            keys, reviewers,
            "the grant table's signers and the shipped reviewer agents diverged"
        );
    }

    /// While any phase is not `done`, the required set is the six tier names plus
    /// the whole plan boundary: skeleton, holistic and one name per phase.
    #[test]
    fn required_names_list_every_tier_and_plan_boundary_while_phases_remain() {
        let records = [
            phase("demo", 1, "pending"),
            phase("demo", 2, "pending"),
            phase("demo", 3, "pending"),
        ];

        let names = required_stamp_names(&records, false);

        assert_eq!(
            names.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:plan-holistic",
                "review:plan-phase-1",
                "review:plan-phase-2",
                "review:plan-phase-3",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ]
        );
    }

    /// The membership keys on the stored completion latch alone: a phase whose
    /// derived verdict is already complete but which carries no latch keeps its
    /// per-phase name, as do the remaining open phases and both whole-plan
    /// names — derived completeness never drops a name, and the stored `status`
    /// still says `pending`.
    #[test]
    fn an_unlatched_derived_complete_phase_keeps_its_per_phase_name() {
        let mut records = derived_complete_phase("demo", 1, 1);
        records.extend([phase("demo", 2, "pending"), phase("demo", 3, "pending")]);

        let names = required_stamp_names(&records, false);

        for rendered in [
            "review:plan-phase-1",
            "review:plan-phase-2",
            "review:plan-phase-3",
            "review:plan-holistic",
            "review:plan-skeleton",
        ] {
            assert!(names.contains_key(rendered), "{rendered} dropped");
        }
    }

    /// A stored `done` phase carrying no latch keeps its per-phase name and the
    /// whole boundary: the stored `status` never drops a name, only the latch
    /// does.
    #[test]
    fn a_stored_done_phase_without_a_current_green_review_keeps_its_name() {
        let records = [phase("demo", 1, "done"), phase("demo", 2, "done")];

        let names = required_stamp_names(&records, false);

        for rendered in [
            "review:plan-phase-1",
            "review:plan-phase-2",
            "review:plan-holistic",
            "review:plan-skeleton",
        ] {
            assert!(names.contains_key(rendered), "{rendered} dropped");
        }
    }

    /// An unresolved `Feedback` keeps an otherwise derived-complete phase
    /// unlatched, so it never drops its per-phase name — the stored latch is
    /// what drops it, never derived completeness alone.
    #[test]
    fn an_unresolved_feedback_keeps_a_derived_complete_phases_name() {
        let mut records = derived_complete_phase("demo", 1, 1);
        records.extend([
            Record::Feedback {
                fqn: "demo/feedback-1".into(),
                body: "a review item".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "demo/feedback-1".into(),
                to: "demo/plan.phase-01".into(),
            },
        ]);

        let names = required_stamp_names(&records, false);

        for rendered in [
            "review:plan-phase-1",
            "review:plan-holistic",
            "review:plan-skeleton",
        ] {
            assert!(names.contains_key(rendered), "{rendered} dropped");
        }
    }

    /// The stored latch wins over an unresolved `Feedback`: a latched phase drops
    /// its per-phase name even while an open item names it, while the remaining
    /// unlatched phase keeps its own name and the whole plan boundary.
    #[test]
    fn a_latched_phase_drops_its_name_under_an_unresolved_feedback() {
        let mut records = latched_complete_phase("demo", 1, 1);
        records.extend([
            phase("demo", 2, "pending"),
            Record::Feedback {
                fqn: "demo/feedback-1".into(),
                body: "a review item".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "demo/feedback-1".into(),
                to: "demo/plan.phase-01".into(),
            },
        ]);

        let names = required_stamp_names(&records, false);

        assert!(
            !names.contains_key("review:plan-phase-1"),
            "a latched phase kept its per-phase name under an unresolved Feedback"
        );
        for rendered in [
            "review:plan-phase-2",
            "review:plan-holistic",
            "review:plan-skeleton",
        ] {
            assert!(names.contains_key(rendered), "{rendered} dropped");
        }
    }

    /// The plan boundary is required while any phase lacks the latch — a latched
    /// phase beside an unlatched one keeps both whole-plan names — and drops only
    /// once every phase is latched, when the set is the six tier names alone.
    #[test]
    fn the_plan_boundary_drops_only_once_every_phase_is_latched() {
        let mut mixed = latched_complete_phase("demo", 1, 1);
        mixed.push(phase("demo", 2, "pending"));

        let names = required_stamp_names(&mixed, false);

        assert!(
            !names.contains_key("review:plan-phase-1"),
            "a latched phase kept its per-phase name beside an unlatched one"
        );
        for rendered in [
            "review:plan-phase-2",
            "review:plan-holistic",
            "review:plan-skeleton",
        ] {
            assert!(names.contains_key(rendered), "{rendered} dropped");
        }

        let mut every = latched_complete_phase("demo", 1, 1);
        every.extend(latched_complete_phase("demo", 2, 1));

        let names = required_stamp_names(&every, false);

        assert_eq!(
            names.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:requirements",
                "review:solution",
            ]
        );
    }

    /// `review:global` tracks the flag exactly — present when the global layer
    /// moved, absent when it did not — in both a live and a complete plan.
    #[test]
    fn review_global_is_exactly_the_global_touched_flag() {
        let live = [phase("demo", 1, "pending")];
        let complete = [phase("demo", 1, "done")];

        for records in [live.as_slice(), complete.as_slice()] {
            assert!(
                required_stamp_names(records, true).contains_key("review:global"),
                "touched plan omitted review:global"
            );
            assert!(
                !required_stamp_names(records, false).contains_key("review:global"),
                "untouched plan required review:global"
            );
        }
    }

    /// A requirements-layer write demands `review:global` exactly when the
    /// branch's delta touches `apg/layers/global/**` — the one layer-write row
    /// that sources [`StampName::Global`], so both calls of the arm are pinned.
    #[test]
    fn requirements_layer_write_needs_global_only_when_the_delta_touches_the_global_layer() {
        assert_predecessors(Stage::LayerWrite(Layer::Requirements), false, &[]);
        assert_predecessors(
            Stage::LayerWrite(Layer::Requirements),
            true,
            &[StampName::Global],
        );
    }

    /// A domain write needs the requirements review and a solution write the
    /// domain one — the tier below, whatever the global delta did.
    #[test]
    fn domain_and_solution_layer_writes_need_the_tier_below_them() {
        for touched in [false, true] {
            assert_predecessors(
                Stage::LayerWrite(Layer::Domain),
                touched,
                &[StampName::Requirements],
            );
            assert_predecessors(
                Stage::LayerWrite(Layer::Solution),
                touched,
                &[StampName::Domain],
            );
        }
    }

    /// A plans-layer write and the plan's first record share one set: the
    /// solution review, plus the global review iff the delta touches the laws.
    #[test]
    fn plans_layer_write_and_phase_add_share_the_same_pair() {
        for stage in [Stage::LayerWrite(Layer::Plans), Stage::PhaseAdd] {
            assert_predecessors(stage, false, &[StampName::Solution]);
            assert_predecessors(stage, true, &[StampName::Global, StampName::Solution]);
        }
    }

    /// The two exempt layer writes demand nothing in either flag state — the
    /// exemptions come from the map rather than from a second table.
    #[test]
    fn implementation_and_global_layer_writes_need_no_predecessor() {
        for stage in [
            Stage::LayerWrite(Layer::Implementation),
            Stage::LayerWrite(Layer::Global),
        ] {
            for touched in [false, true] {
                assert_predecessors(stage, touched, &[]);
            }
        }
    }

    /// The first task add into an empty phase needs the plan skeleton alone;
    /// the global flag is inert on that row.
    #[test]
    fn first_task_add_needs_the_plan_skeleton_alone() {
        for touched in [false, true] {
            assert_predecessors(Stage::FirstTaskAdd, touched, &[StampName::PlanSkeleton]);
        }
    }

    /// With no phase records there is no plan boundary at all: only the six tier
    /// names, plus `review:global` when the flag is set.
    #[test]
    fn no_phase_records_yields_only_the_tier_names() {
        let names = required_stamp_names(&[], false);

        assert_eq!(
            names.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:requirements",
                "review:solution",
            ]
        );
        assert!(!names.keys().any(|name| name.starts_with("review:plan-")));

        let touched = required_stamp_names(&[], true);
        assert!(touched.contains_key("review:global"));
        assert_eq!(touched.len(), names.len() + 1);
    }

    /// The map is deterministic and self-consistent: iteration is ascending
    /// rendered order, every key is the exact spelling `parse_name` accepts, and
    /// the value it carries is the `StampName` `parse_name` yields for that key.
    #[test]
    fn required_names_are_sorted_parseable_and_round_trip_through_parse_name() {
        let records = [phase("demo", 10, "pending"), phase("demo", 2, "pending")];

        let names = required_stamp_names(&records, true);
        let rendered: Vec<&str> = names.keys().map(String::as_str).collect();

        let mut sorted = rendered.clone();
        sorted.sort_unstable();
        assert_eq!(rendered, sorted, "the map iterates out of rendered order");

        for (name, stamp) in &names {
            let (parsed, kind) = parse_name(name)
                .unwrap_or_else(|e| panic!("required name `{name}` did not parse: {e}"));
            assert_eq!(parsed, *stamp, "`{name}` carried a different StampName");
            assert_eq!(
                Some(kind),
                name.split_once(':').map(|(kind, _)| kind),
                "`{name}` parsed under a kind its spelling does not carry"
            );
        }
    }

    /// The empty-log pure half: the fold holds no stamps, so every required name
    /// is missing — the absent-log `gate_refusal` path, minus the I/O.
    #[test]
    fn an_empty_log_leaves_every_required_name_missing() {
        let state = fold_events(&[], &[]);
        assert!(state.stamps.is_empty());
        assert!(state.feedback.is_empty());

        let required = required_stamp_names(&[phase("demo", 1, "pending")], true);
        assert!(!required.is_empty());
        assert!(
            required.keys().all(|name| !state.stamps.contains_key(name)),
            "an empty log reported a required name as stamped"
        );
    }

    /// A required name is matched by its parsed `(StampName, kind)` identity, not
    /// its rendered spelling: a padded `review:plan-phase-01` recorded event
    /// satisfies the canonical `review:plan-phase-1` requirement, and a later
    /// canonical event supersedes the earlier padded one by seq.
    #[test]
    fn required_stamp_matches_across_accepted_spellings_and_takes_the_highest_seq() {
        let events = [
            (
                1,
                StampEvent::StampIssued {
                    sha: "padded".into(),
                    name: "review:plan-phase-01".into(),
                    signer: "alice".into(),
                },
            ),
            (
                2,
                StampEvent::StampIssued {
                    sha: "canonical".into(),
                    name: "review:plan-phase-1".into(),
                    signer: "bob".into(),
                },
            ),
        ];
        let required = (StampName::PlanPhase(1), "review");

        assert_eq!(
            effective_stamp(&events, required),
            Some("canonical"),
            "a later canonical event did not supersede the earlier padded one"
        );
        assert_eq!(
            effective_stamp(&events[..1], required),
            Some("padded"),
            "the padded spelling did not satisfy the canonical requirement"
        );
        assert_eq!(
            effective_stamp(&events, (StampName::PlanPhase(1), "lint")),
            None,
            "an event under another kind satisfied the requirement"
        );
    }

    /// A node file in, its canonical structured bytes out: the body, the
    /// sorted properties map and the out-edges sorted by
    /// `(kind, target, properties)` — each string behind a fixed-width
    /// little-endian `u64` length prefix and each sequence behind its count;
    /// the in-edges are not encoded.
    #[test]
    fn node_content_bytes_encodes_the_canonical_structured_form() {
        let fixture = node_fixture();
        let mut expected = Vec::new();
        let push_str = |bytes: &mut Vec<u8>, s: &str| {
            bytes.extend_from_slice(&(s.len() as u64).to_le_bytes());
            bytes.extend_from_slice(s.as_bytes());
        };
        push_str(&mut expected, "Place orders");
        expected.extend_from_slice(&2u64.to_le_bytes());
        for (key, value) in [("feature", "ordering"), ("short-id", "REQ-1")] {
            push_str(&mut expected, key);
            push_str(&mut expected, value);
        }
        expected.extend_from_slice(&2u64.to_le_bytes());
        let no_properties: &[(&str, &str)] = &[];
        let core: &[(&str, &str)] = &[("kind", "core")];
        for (kind, target, properties) in [
            ("contains", "requirements.requirement.child", no_properties),
            ("requires", "requirements.requirement.parent", core),
        ] {
            push_str(&mut expected, kind);
            push_str(&mut expected, target);
            expected.extend_from_slice(&(properties.len() as u64).to_le_bytes());
            for (key, value) in properties {
                push_str(&mut expected, key);
                push_str(&mut expected, value);
            }
        }

        assert_eq!(node_content_bytes(&fixture), expected);
    }

    /// Every field the canonical bytes fold moves them — the body, a property
    /// value, and an out-edge's kind, target or properties — while an in-edge
    /// change (a later tier writing into this node's `in` half) leaves them
    /// byte-identical.
    #[test]
    fn node_content_bytes_track_body_properties_and_out_edges_not_in_edges() {
        let reference = node_content_bytes(&node_fixture());

        let mut body = node_fixture();
        body.body = "Place orders quickly".into();
        assert_ne!(
            node_content_bytes(&body),
            reference,
            "a body change must move the bytes"
        );

        let mut property = node_fixture();
        property
            .properties
            .insert("feature".into(), "billing".into());
        assert_ne!(
            node_content_bytes(&property),
            reference,
            "a property change must move the bytes"
        );

        let mut edge_kind = node_fixture();
        edge_kind.out[0].kind = "contains".into();
        assert_ne!(
            node_content_bytes(&edge_kind),
            reference,
            "an out-edge kind change must move the bytes"
        );

        let mut edge_target = node_fixture();
        edge_target.out[0].target = "requirements.requirement.other".into();
        assert_ne!(
            node_content_bytes(&edge_target),
            reference,
            "an out-edge target change must move the bytes"
        );

        let mut edge_properties = node_fixture();
        edge_properties.out[0]
            .properties
            .insert("kind".into(), "extended".into());
        assert_ne!(
            node_content_bytes(&edge_properties),
            reference,
            "an out-edge property change must move the bytes"
        );

        let mut added_in_edge = node_fixture();
        added_in_edge
            .in_edges
            .push(in_edge("driven-by", "domain.service.refunds"));
        assert_eq!(
            node_content_bytes(&added_in_edge),
            reference,
            "an added in-edge must not move the bytes"
        );

        let mut changed_in_edge = node_fixture();
        changed_in_edge.in_edges[0]
            .properties
            .insert("kind".into(), "core".into());
        assert_eq!(
            node_content_bytes(&changed_in_edge),
            reference,
            "an in-edge property change must not move the bytes"
        );
    }

    /// Out-edge order is normalised: the same out-edges inserted in any order
    /// yield the same canonical bytes.
    #[test]
    fn node_content_bytes_normalise_out_edge_order() {
        let forward = node_fixture();
        let mut reversed = node_fixture();
        reversed.out.reverse();

        assert_eq!(node_content_bytes(&forward), node_content_bytes(&reversed));
    }
}

mod int {
    use super::super::fold::fold_events;
    use super::*;

    /// A later `stamp-issued` under the same name wins by seq: the effective
    /// stamp is the last event's `(sha, signer)`, not a collection of both.
    #[test]
    fn later_stamp_under_the_same_name_supersedes_the_earlier() {
        let state = fold_events(
            &[
                (
                    1,
                    StampEvent::StampIssued {
                        sha: "first".into(),
                        name: "sign-off".into(),
                        signer: "alice".into(),
                    },
                ),
                (
                    2,
                    StampEvent::StampIssued {
                        sha: "second".into(),
                        name: "sign-off".into(),
                        signer: "bob".into(),
                    },
                ),
            ],
            &[],
        );
        assert_eq!(state.stamps.len(), 1);
        assert_eq!(
            state
                .stamps
                .get("sign-off")
                .map(|(sha, signer)| (sha.as_str(), signer.as_str())),
            Some(("second", "bob"))
        );
    }

    /// An `opened` event starts the item `open` with no trusted sha; an
    /// `actioned` event then moves it to `actioned` — still outstanding, still
    /// without a trusted sha.
    #[test]
    fn opened_feedback_starts_open_and_actioning_moves_it_to_actioned() {
        let feedback = "stamp-store/feedback-1";
        let items = strings(&[feedback]);
        let opened = fold_events(
            &[(
                1,
                StampEvent::FeedbackOpened {
                    sha: "filed".into(),
                    feedback: feedback.into(),
                },
            )],
            &items,
        );
        assert_eq!(
            opened
                .feedback
                .get(feedback)
                .map(|(status, sha)| (status.as_str(), sha.as_deref())),
            Some(("open", None))
        );

        let actioned = fold_events(
            &[
                (
                    1,
                    StampEvent::FeedbackOpened {
                        sha: "filed".into(),
                        feedback: feedback.into(),
                    },
                ),
                (
                    2,
                    StampEvent::FeedbackActioned {
                        sha: "actioning".into(),
                        feedback: feedback.into(),
                    },
                ),
            ],
            &items,
        );
        assert_eq!(
            actioned
                .feedback
                .get(feedback)
                .map(|(status, sha)| (status.as_str(), sha.as_deref())),
            Some(("actioned", None))
        );
    }

    /// A `resolved` event records its own sha as the item's trusted sha; a
    /// later `rejected` event reopens the item as `open` and drops that sha.
    #[test]
    fn a_resolve_records_its_sha_and_a_rejection_reopens_without_one() {
        let feedback = "p/feedback-1";
        let items = strings(&[feedback]);
        let opened = (
            1,
            StampEvent::FeedbackOpened {
                sha: "filed".into(),
                feedback: feedback.into(),
            },
        );
        let resolved = (
            2,
            StampEvent::FeedbackResolved {
                sha: "resolve-sha".into(),
                feedback: feedback.into(),
            },
        );

        let state = fold_events(&[opened.clone(), resolved.clone()], &items);
        assert_eq!(
            state
                .feedback
                .get(feedback)
                .map(|(status, sha)| (status.as_str(), sha.as_deref())),
            Some(("resolved", Some("resolve-sha")))
        );

        let rejected = (
            3,
            StampEvent::FeedbackRejected {
                sha: "rejecting".into(),
                feedback: feedback.into(),
            },
        );
        let state = fold_events(&[opened, resolved, rejected], &items);
        assert_eq!(
            state
                .feedback
                .get(feedback)
                .map(|(status, sha)| (status.as_str(), sha.as_deref())),
            Some(("open", None)),
            "a rejection kept the resolved item's trusted sha"
        );
    }

    /// The last resolve event wins: re-resolving a reopened item against the
    /// current content supersedes the earlier resolution's sha.
    #[test]
    fn the_latest_resolve_event_supplies_the_trusted_sha() {
        let feedback = "p/feedback-1";
        let state = fold_events(
            &[
                (
                    1,
                    StampEvent::FeedbackOpened {
                        sha: "filed".into(),
                        feedback: feedback.into(),
                    },
                ),
                (
                    2,
                    StampEvent::FeedbackResolved {
                        sha: "old-content".into(),
                        feedback: feedback.into(),
                    },
                ),
                (
                    3,
                    StampEvent::FeedbackRejected {
                        sha: "old-content".into(),
                        feedback: feedback.into(),
                    },
                ),
                (
                    4,
                    StampEvent::FeedbackResolved {
                        sha: "current-content".into(),
                        feedback: feedback.into(),
                    },
                ),
            ],
            &strings(&[feedback]),
        );
        assert_eq!(
            state
                .feedback
                .get(feedback)
                .map(|(status, sha)| (status.as_str(), sha.as_deref())),
            Some(("resolved", Some("current-content")))
        );
    }

    /// Without a `feedback-opened` event the fold has nothing to build on: an
    /// item's action/resolve/reject events alone give it no folded status, so
    /// the item's mirror status stays the only authority for it.
    #[test]
    fn an_item_with_no_opened_event_has_no_folded_status() {
        let feedback = "p/feedback-1";
        let state = fold_events(
            &[
                (
                    1,
                    StampEvent::FeedbackActioned {
                        sha: "a".into(),
                        feedback: feedback.into(),
                    },
                ),
                (
                    2,
                    StampEvent::FeedbackResolved {
                        sha: "b".into(),
                        feedback: feedback.into(),
                    },
                ),
                (
                    3,
                    StampEvent::FeedbackRejected {
                        sha: "c".into(),
                        feedback: feedback.into(),
                    },
                ),
            ],
            &strings(&[feedback]),
        );
        assert!(
            state.feedback.is_empty(),
            "the fold invented a status for an item with no opened event: {:?}",
            state.feedback
        );
    }

    /// The fold is keyed by the project's item set: an opened item the set no
    /// longer names — a pruned item whose events survive in the append-only
    /// log — has no folded status, while every named item does.
    #[test]
    fn folded_feedback_is_keyed_by_the_projects_item_set() {
        let kept = "p/feedback-1";
        let pruned = "p/feedback-2";
        let state = fold_events(
            &[
                (
                    1,
                    StampEvent::FeedbackOpened {
                        sha: "filed".into(),
                        feedback: kept.into(),
                    },
                ),
                (
                    2,
                    StampEvent::FeedbackOpened {
                        sha: "filed".into(),
                        feedback: pruned.into(),
                    },
                ),
                (
                    3,
                    StampEvent::FeedbackResolved {
                        sha: "resolve-sha".into(),
                        feedback: pruned.into(),
                    },
                ),
            ],
            &strings(&[kept]),
        );
        assert_eq!(
            state
                .feedback
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [kept]
        );
    }

    /// The state's maps are BTree-ordered, so iteration is sorted by key
    /// regardless of the order the events inserted them.
    #[test]
    fn audit_state_orders_its_stamps_and_feedback_deterministically() {
        let state = fold_events(
            &[
                (
                    1,
                    StampEvent::StampIssued {
                        sha: "1".into(),
                        name: "zeta".into(),
                        signer: "s".into(),
                    },
                ),
                (
                    2,
                    StampEvent::StampIssued {
                        sha: "2".into(),
                        name: "alpha".into(),
                        signer: "s".into(),
                    },
                ),
                (
                    3,
                    StampEvent::FeedbackOpened {
                        sha: "1".into(),
                        feedback: "p/feedback-2".into(),
                    },
                ),
                (
                    4,
                    StampEvent::FeedbackOpened {
                        sha: "1".into(),
                        feedback: "p/feedback-1".into(),
                    },
                ),
            ],
            &strings(&["p/feedback-1", "p/feedback-2"]),
        );
        assert_eq!(
            state.stamps.keys().map(String::as_str).collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
        assert_eq!(
            state
                .feedback
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["p/feedback-1", "p/feedback-2"]
        );
    }
}
