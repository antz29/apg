//! Pure in-memory tests for the stamp event model, the audit-state fold and the
//! content sha.
//!
//! Nothing here touches the redb log, the spec lock or the filesystem: the fold
//! is a pure function of the seq-ordered event list, the event model is
//! exercised through serde alone, and `content_sha` is handed its bytes.

use std::collections::BTreeMap;
use std::path::Path;

use crate::layers::NodeFile;
use crate::schema::Record;
use crate::testutil::{in_edge, node, out_edge};

use super::event::StampEvent;
use super::gate::{
    Stage, current_review_stamps_with_log, gate_refusal_with_log,
    implementation_phase_stamps_with_log, predecessor_requirements, require_predecessor_with_log,
    required_stamp_names,
};
use super::identity::{ContentSource, MemoryContentSource};
use super::relevant_set::{StampName, parse_name};
use super::sha::ResolvedEntry;
use super::store::StampLog;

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

/// A `stamp-issued` event recording `sha` under `name`, signed by `alice`.
fn stamp_issued(name: &str, sha: &str) -> StampEvent {
    StampEvent::StampIssued {
        sha: sha.into(),
        name: name.into(),
        signer: "alice".into(),
    }
}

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

/// The six rendered tier names every required set holds, ascending.
const TIER_NAMES: [&str; 6] = [
    "lint:domain",
    "lint:requirements",
    "lint:solution",
    "review:domain",
    "review:requirements",
    "review:solution",
];

/// Asserts one row of the pinned required-stamp-name matrix: `records` under
/// `global_touched` yields exactly `expected`, ascending and deduplicated, and
/// every key round-trips through `parse_name` to its carried `StampName` and
/// own kind.
fn assert_required_names(label: &str, records: &[Record], global_touched: bool, expected: &[&str]) {
    let names = required_stamp_names(records, global_touched);
    let rendered: Vec<&str> = names.keys().map(String::as_str).collect();
    assert_eq!(rendered, expected.to_vec(), "{label}");
    let mut sorted = rendered.clone();
    sorted.sort_unstable();
    assert_eq!(rendered, sorted, "{label}: out of rendered order");
    for (name, stamp) in &names {
        let (parsed, kind) = parse_name(name)
            .unwrap_or_else(|e| panic!("{label}: required name `{name}` did not parse: {e}"));
        assert_eq!(
            parsed, *stamp,
            "{label}: `{name}` carried a different StampName"
        );
        assert_eq!(
            Some(kind),
            name.split_once(':').map(|(kind, _)| kind),
            "{label}: `{name}` parsed under a kind its spelling does not carry"
        );
    }
}

/// Asserts one row of the pinned gate-refusal matrix: `gate_refusal_with_log`
/// over `records`, `global_touched`, `log` and `content` yields exactly
/// `missing` and `stale`, in that order.
fn assert_gate_refusal(
    label: &str,
    records: &[Record],
    global_touched: bool,
    log: &StampLog,
    content: &impl ContentSource,
    missing: &[&str],
    stale: &[&str],
) {
    let refusal = gate_refusal_with_log(
        Path::new("apg-root"),
        "demo",
        records,
        global_touched,
        log,
        content,
        &BTreeMap::new(),
    )
    .unwrap_or_else(|e| panic!("{label}: gate_refusal_with_log failed: {e}"));
    assert_eq!(refusal.missing, strings(missing), "{label}: missing");
    assert_eq!(refusal.stale, strings(stale), "{label}: stale");
}

/// A [`StampLog`] holding one `stamp-issued` event per `(name, sha)` pair, in
/// the order given.
fn stamp_log(entries: &[(&str, &str)]) -> StampLog {
    let mut log = StampLog::new();
    for (name, sha) in entries {
        log.append(stamp_issued(name, sha));
    }
    log
}

/// The content sha of `name` over `content` at the fixed test `apg-root`,
/// project `demo` and empty code paths.
fn stamp_sha_of(name: StampName, content: &impl ContentSource) -> String {
    super::relevant_set::stamp_sha(
        name,
        Path::new("apg-root"),
        "demo",
        content,
        &BTreeMap::new(),
    )
    .unwrap_or_else(|e| panic!("stamp_sha({name:?}) failed: {e}"))
}

/// One resolved path's folded bytes inside a resolver's relevant set.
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
fn raw_entry_bytes(content: &impl ContentSource, path: &str) -> Vec<u8> {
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

/// The plan-store records the plan-name fold matrix edits: two phases and three
/// phase-01 tasks — a `file_modify`, a rename whose `target` names its
/// destination, and a `file_modify` onto a tracked `apg/logs` path — with the
/// phase gate.
fn plan_fixture_records(project: &str) -> Vec<Record> {
    let phase_fqn = |n: u32| format!("{project}/plan.phase-{n:02}");
    let task_fqn = |k: u32| format!("{project}/plan.phase-01.task-{k}");
    vec![
        phase(project, 1, "pending"),
        phase(project, 2, "pending"),
        Record::Gates {
            from: phase_fqn(2),
            to: phase_fqn(1),
        },
        task(project, 1, 1, "pending"),
        Record::FileModify {
            from: task_fqn(1),
            to: "src/touched.rs".into(),
        },
        task(project, 1, 2, "pending"),
        Record::FileRename {
            from: task_fqn(2),
            to: "src/source.rs".into(),
        },
        Record::Target {
            from: task_fqn(2),
            to: "src/landing.rs".into(),
        },
        task(project, 1, 3, "pending"),
        Record::FileModify {
            from: task_fqn(3),
            to: "apg/logs/changeset.log".into(),
        },
    ]
}

/// The three spec-name content shas over `content`, in
/// `[Requirements, Domain, Solution]` order — the spec-name movement matrix's
/// probe.
fn spec_shas(content: &impl ContentSource) -> [String; 3] {
    [
        StampName::Requirements,
        StampName::Domain,
        StampName::Solution,
    ]
    .map(|name| {
        super::sha::content_sha(
            &super::relevant_set::resolve_relevant_set(name, content)
                .expect("the spec resolver must succeed"),
        )
    })
}

/// The four plan names' content shas over `content` and `records`, in
/// `[skeleton, phase-01, phase-02, holistic]` order — the plan-name movement
/// matrix's probe.
fn plan_shas(content: &impl ContentSource, project: &str, records: &[Record]) -> [String; 4] {
    let code_paths = BTreeMap::new();
    [
        StampName::PlanSkeleton,
        StampName::PlanPhase(1),
        StampName::PlanPhase(2),
        StampName::PlanHolistic,
    ]
    .map(|name| {
        super::sha::content_sha(
            &super::relevant_set::resolve_plan_relevant_set(
                name,
                project,
                content,
                records,
                &code_paths,
            )
            .expect("the plan resolver must succeed"),
        )
    })
}

/// The repo-relative paths one plan name resolves to over `content` and
/// `records`.
fn plan_paths(
    content: &impl ContentSource,
    project: &str,
    records: &[Record],
    name: StampName,
) -> Vec<String> {
    super::relevant_set::resolve_plan_relevant_set(
        name,
        project,
        content,
        records,
        &BTreeMap::new(),
    )
    .expect("the plan resolver must succeed")
    .into_iter()
    .map(|entry| entry.path)
    .collect()
}

/// Asserts the movement matrix `[skeleton, phase-01, phase-02, holistic]`: each
/// plan name moved exactly where `moved` says, compared across `before`/`after`.
fn assert_plan_moved(before: &[String; 4], after: &[String; 4], moved: [bool; 4], what: &str) {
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

/// A [`ContentSource`] that panics on every read: handed to rows whose
/// predecessor decision must resolve from the log alone, so any content read
/// fails loudly.
struct UntouchedContent;

impl ContentSource for UntouchedContent {
    fn tracked_paths(&self) -> Vec<String> {
        panic!("the stamp gate read tracked paths when nothing had to be hashed")
    }

    fn head_entry(&self, _path: &str) -> anyhow::Result<Option<(u32, String)>> {
        panic!("the stamp gate read a HEAD entry when nothing had to be hashed")
    }

    fn working_tree_bytes(&self, _path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        panic!("the stamp gate read working-tree bytes when nothing had to be hashed")
    }
}

/// A [`ContentSource`] whose `tracked_paths` and `status_paths` differ, with
/// the in-memory source supplying the bytes and HEAD entries: `relevant_paths`
/// selects the status side while `resolve_implementation_set` folds the
/// tracked side only.
struct SplitContent {
    inner: MemoryContentSource,
    tracked: Vec<String>,
    status: Vec<String>,
}

impl ContentSource for SplitContent {
    fn tracked_paths(&self) -> Vec<String> {
        self.tracked.clone()
    }

    fn status_paths(&self) -> Vec<String> {
        self.status.clone()
    }

    fn head_entry(&self, path: &str) -> anyhow::Result<Option<(u32, String)>> {
        self.inner.head_entry(path)
    }

    fn working_tree_bytes(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.working_tree_bytes(path)
    }
}

/// A [`ContentSource`] that overrides only `tracked_paths`, so `status_paths`
/// falls through to the trait's provided default.
struct DefaultStatusContent(Vec<String>);

impl ContentSource for DefaultStatusContent {
    fn tracked_paths(&self) -> Vec<String> {
        self.0.clone()
    }

    fn head_entry(&self, _path: &str) -> anyhow::Result<Option<(u32, String)>> {
        panic!("the default status_paths test read a HEAD entry")
    }

    fn working_tree_bytes(&self, _path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        panic!("the default status_paths test read working-tree bytes")
    }
}

/// Asserts one row of the pinned completion-evidence matrix:
/// `implementation_phase_stamps_with_log` over `log` and `content` yields
/// exactly `expected` (phase -> sha), in ascending phase order.
fn assert_implementation_stamps(
    label: &str,
    log: &StampLog,
    content: &impl ContentSource,
    expected: &[(u32, &str)],
) {
    let stamps = implementation_phase_stamps_with_log(Path::new("apg-root"), log, content)
        .unwrap_or_else(|e| panic!("{label}: implementation_phase_stamps_with_log failed: {e}"));
    let expected: BTreeMap<u32, String> = expected
        .iter()
        .map(|(phase, sha)| (*phase, (*sha).to_owned()))
        .collect();
    assert_eq!(stamps, expected, "{label}");
}

/// Asserts one row of the pinned current-review-stamp matrix:
/// `current_review_stamps_with_log` over `log` and `content` yields exactly
/// `expected`, in log first-appearance order.
fn assert_current_reviews(
    label: &str,
    log: &StampLog,
    content: &impl ContentSource,
    expected: &[StampName],
) {
    let stamps = current_review_stamps_with_log(
        Path::new("apg-root"),
        "demo",
        log,
        content,
        &BTreeMap::new(),
    )
    .unwrap_or_else(|e| panic!("{label}: current_review_stamps_with_log failed: {e}"));
    assert_eq!(stamps, expected.to_vec(), "{label}");
}

/// Asserts one row of the pinned predecessor-gate matrix: the pure gate over
/// `required`, `log` and `content` accepts when `expected` is `None`, or refuses
/// with an error carrying every `expected` substring.
fn assert_predecessor_gate(
    label: &str,
    required: &[StampName],
    log: &StampLog,
    content: &impl ContentSource,
    expected: Option<&[&str]>,
) {
    let outcome = require_predecessor_with_log(
        Path::new("apg-root"),
        "demo",
        required,
        log,
        content,
        &BTreeMap::new(),
    );
    match expected {
        None => {
            if let Err(e) = outcome {
                panic!("{label}: expected the gate to pass, got: {e}");
            }
        }
        Some(substrings) => {
            let error = outcome
                .expect_err(&format!("{label}: expected the gate to refuse"))
                .to_string();
            for expected in substrings {
                assert!(
                    error.contains(expected),
                    "{label}: refusal `{error}` did not contain `{expected}`"
                );
            }
        }
    }
}

/// The filing sha of `target` over `content`, `code_paths` and the injected
/// graph facts — target classification, located Agent path, repo-relative
/// plan-store file list and plan-store bytes — at the fixed test `apg-root`
/// and project `demo`.
fn feedback_target_sha_over(
    target: &str,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
    target_classification: Option<(&'static str, &'static str)>,
    agent_path: Option<&str>,
    plan_files: &[String],
    plan_store: Option<&[u8]>,
) -> anyhow::Result<String> {
    super::relevant_set::feedback_target_sha(
        target,
        Path::new("apg-root"),
        "demo",
        content,
        code_paths,
        target_classification,
        agent_path,
        plan_files,
        plan_store,
    )
}

/// The raw plan-store JSONL bytes for `records`: one serialised record per
/// line, the shape [`parse_plan_records`](super::relevant_set::parse_plan_records)
/// decodes.
fn plan_store_bytes(records: &[Record]) -> Vec<u8> {
    records
        .iter()
        .map(|record| serde_json::to_string(record).expect("a plan record serialises"))
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

mod unit {
    use std::collections::BTreeMap;

    use crate::layers::Layer;

    use super::super::identity::{merge_tracked_paths, status_content_paths};
    use super::super::relevant_set::{
        StampName, feedback_plan_definition_text, feedback_target_paths, layers,
        node_content_bytes, plan_definition_text, plan_touched_files, relevant_prefixes,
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

    /// The `content_sha` fold decision table: entry order is irrelevant (the
    /// fold sorts by `(path, bytes)`), every entry contributes (a repeated entry
    /// moves the digest), path and content are length-prefixed so shifted
    /// boundaries never collide (`("ab","c")` vs `("a","bc")`), a path or byte
    /// edit moves the digest, and the empty set is a defined 64-hex digest.
    #[test]
    fn content_sha_matrix_pins_order_invariance_and_length_prefix_boundaries() {
        let spec = [
            ("apg/layers/domain/service.md", &b"service"[..]),
            ("apg/layers/requirements/req.md", &b"requirement"[..]),
            ("apg/layers/global/law.md", &b"law"[..]),
        ];
        let forward = entries(&spec);
        let mut reversed_spec = spec;
        reversed_spec.reverse();
        assert_eq!(
            content_sha(&entries(&reversed_spec)),
            content_sha(&forward),
            "reversing the entry order must yield the same sha"
        );

        let mut repeated_spec = spec.to_vec();
        repeated_spec.push(spec[0]);
        assert_ne!(
            content_sha(&entries(&repeated_spec)),
            content_sha(&forward),
            "a repeated entry must move the digest"
        );

        let ab_c = content_sha(&entries(&[("ab", &b"c"[..])]));
        let a_bc = content_sha(&entries(&[("a", &b"bc"[..])]));
        assert_ne!(ab_c, a_bc, "shifted path/content boundaries must not alias");

        let same_path_one = content_sha(&entries(&[("src/a.rs", &b"one"[..])]));
        let same_path_two = content_sha(&entries(&[("src/a.rs", &b"two"[..])]));
        assert_ne!(
            same_path_one, same_path_two,
            "a content edit must move the sha"
        );
        let other_path = content_sha(&entries(&[("src/b.rs", &b"one"[..])]));
        assert_ne!(same_path_one, other_path, "a path edit must move the sha");

        let empty = content_sha(&[]);
        assert_eq!(empty.len(), 64, "the digest is 64 hex characters");
        assert!(
            empty
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "the digest is lowercase hex: {empty}"
        );
    }

    /// The layer/prefix table: each name's cumulative layer set and its
    /// `apg/layers/<dir>` prefixes (plan names share the `Solution` set;
    /// implementation names hold no layers), with the tiers nesting so a
    /// broader name never omits a narrower one's layer and every tier set holds
    /// `global`.
    #[test]
    fn layer_set_matrix_pins_each_names_cumulative_layers_and_prefixes() {
        use StampName::*;

        let requirements = &[Layer::Requirements, Layer::Global][..];
        let domain = &[Layer::Requirements, Layer::Domain, Layer::Global][..];
        let solution = &[
            Layer::Requirements,
            Layer::Domain,
            Layer::Solution,
            Layer::Global,
        ][..];
        let global = &[Layer::Global][..];
        let none: &[Layer] = &[];
        let rows: [(StampName, &[Layer]); 10] = [
            (Requirements, requirements),
            (Domain, domain),
            (Solution, solution),
            (Global, global),
            (PlanSkeleton, solution),
            (PlanPhase(1), solution),
            (PhasePreStart(1), solution),
            (PlanHolistic, solution),
            (Implementation, none),
            (ImplementationPhase(1), none),
        ];
        for (name, expected_layers) in rows {
            assert_eq!(layers(name), expected_layers, "{name:?} layers");
            let expected_prefixes: Vec<String> = expected_layers
                .iter()
                .map(|layer| format!("apg/layers/{}", layer.layer_dir()))
                .collect();
            assert_eq!(
                relevant_prefixes(name),
                expected_prefixes,
                "{name:?} prefixes"
            );
        }
    }

    /// The `parse_name` matrix: every vocabulary scope parses under both kinds
    /// (`lint`/`review` returned as its canonical token), numbered families
    /// accept ASCII digits with leading zeros and canonicalise to their number,
    /// and every malformed name — no colon, empty kind or scope, unknown kind or
    /// scope, zero, non-digit or overflowing number, case mismatch — is a named
    /// error quoting the offending input.
    #[test]
    fn parse_name_matrix_accepts_the_scope_vocabulary_and_refuses_malformed_names() {
        let valid: [(&str, StampName, &str); 12] = [
            ("lint:requirements", StampName::Requirements, "lint"),
            ("review:requirements", StampName::Requirements, "review"),
            ("review:domain", StampName::Domain, "review"),
            ("lint:solution", StampName::Solution, "lint"),
            ("review:global", StampName::Global, "review"),
            ("lint:plan-skeleton", StampName::PlanSkeleton, "lint"),
            ("review:plan-holistic", StampName::PlanHolistic, "review"),
            ("review:plan-phase-1", StampName::PlanPhase(1), "review"),
            ("lint:plan-phase-01", StampName::PlanPhase(1), "lint"),
            (
                "review:phase-pre-start-2",
                StampName::PhasePreStart(2),
                "review",
            ),
            (
                "lint:implementation-phase-1",
                StampName::ImplementationPhase(1),
                "lint",
            ),
            (
                "review:plan-phase-4294967295",
                StampName::PlanPhase(u32::MAX),
                "review",
            ),
        ];
        for (input, expected, kind) in valid {
            let parsed = parse_name(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed, (expected, kind), "{input}");
        }

        for input in [
            "",
            "no-colon",
            "review:",
            ":requirements",
            "stamp:requirements",
            "Lint:requirements",
            "review:Requirements",
            "review:requirements-extra",
            "review:implementation",
            "review:plan-phase-0",
            "review:plan-phase-00",
            "review:plan-phase-01x",
            "review:plan-phase-+1",
            "review:plan-phase--1",
            "review:plan-phase-4294967296",
            "review:plan-phase-1:2",
        ] {
            let error = parse_name(input).expect_err(input).to_string();
            assert!(
                error.contains(input),
                "the refusal must quote `{input}`: {error}"
            );
        }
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

    /// The target-sha refusal table over a pure `MemoryContentSource` and
    /// injected facts: a classified target is refused naming its class and
    /// reason before any content fold, an unclassified target with an empty
    /// path set is refused generically, a malformed plan-family target is
    /// refused, and a plan-family target with absent or non-UTF-8 injected
    /// store bytes is refused naming the store.
    #[test]
    fn feedback_target_sha_refusal_matrix_names_class_empty_set_and_store_errors() {
        let content = MemoryContentSource::default();
        let code_paths = BTreeMap::new();
        let plan_files = strings(&["apg/.trans/plan/phase-01.jsonl"]);

        let classified = [
            (
                "github.com/x/y.Planned",
                "planned code",
                "a `status: planned` code node has no source file until it is realized",
            ),
            (
                "demo/feedback-1",
                "a Feedback node",
                "a Feedback node is a review item, not a file-backed review target",
            ),
            (
                "fmt.Errorf",
                "an UnresolvedTarget",
                "an unresolved symbol reference has no source file",
            ),
        ];
        for (target, class, reason) in classified {
            let error = feedback_target_sha_over(
                target,
                &content,
                &code_paths,
                Some((class, reason)),
                None,
                &[],
                None,
            )
            .expect_err(target)
            .to_string();
            for needle in ["has no reviewable file", class, reason] {
                assert!(
                    error.contains(needle),
                    "{target}: `{error}` did not contain `{needle}`"
                );
            }
        }

        let error = feedback_target_sha_over(
            "rust.apg.absent",
            &content,
            &code_paths,
            None,
            None,
            &[],
            None,
        )
        .expect_err("an empty path set must refuse")
        .to_string();
        assert!(
            error.contains("resolves to no tracked file"),
            "the empty-path refusal must name the class: {error}"
        );

        let error = feedback_target_sha_over(
            "demo/plan.bogus",
            &content,
            &code_paths,
            None,
            None,
            &plan_files,
            None,
        )
        .expect_err("a malformed plan-family target must refuse")
        .to_string();
        assert!(
            error.contains("is not one of the plan-family forms"),
            "the malformed plan target refusal must name the forms: {error}"
        );

        let target = "demo/plan.phase-01";
        let error =
            feedback_target_sha_over(target, &content, &code_paths, None, None, &plan_files, None)
                .expect_err("a plan-family target with no injected store must refuse")
                .to_string();
        assert!(
            error.contains("stamp: no plan store for project `demo` at"),
            "the absent-store refusal must name the project: {error}"
        );
        assert!(
            error.contains("apg-root/.trans/plan"),
            "the absent-store refusal must name the store path: {error}"
        );

        let error = feedback_target_sha_over(
            target,
            &content,
            &code_paths,
            None,
            None,
            &plan_files,
            Some(&[0xff, 0xfe]),
        )
        .expect_err("non-UTF-8 store bytes must refuse")
        .to_string();
        assert!(
            error.contains("is not UTF-8"),
            "the non-UTF-8 refusal must name the encoding: {error}"
        );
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
    fn status_and_feedback_never_move_a_plan_names_definition() {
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

    /// The `merge_tracked_paths` decision table: the union keeps both halves —
    /// an index-only staged addition and a HEAD-only staged deletion — admits a
    /// path carried by both once, returns the set sorted, and drops the excluded
    /// trees' roots and children from either half while a path merely sharing
    /// the prefix's leading characters survives.
    #[test]
    fn merge_tracked_paths_matrix_unions_sorts_dedups_and_drops_excluded_trees() {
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
            ]),
            "the sorted deduplicated union of both halves"
        );
        assert!(merge_tracked_paths(&[], &[]).is_empty());

        let index = strings(&["apg/backlog/item.md", "apg/logs/change.log", "src/main.rs"]);
        let head = strings(&[
            "apg/backlog",
            "apg/logs",
            "apg/logs/old.log",
            "apg/backlogged.md",
        ]);
        assert_eq!(
            merge_tracked_paths(&index, &head),
            strings(&["apg/backlogged.md", "src/main.rs"]),
            "excluded trees dropped from either half, prefix sibling kept"
        );
    }

    /// The status-side path set `status_content_paths` hands the stamp
    /// resolvers: a `StatusCollection`'s index paths unioned with its
    /// status-entry paths through [`merge_tracked_paths`], so an untracked
    /// working-tree durable node file — present only as a status entry, in
    /// neither the index nor the HEAD tree — stays in the status-side set,
    /// while the excluded trees are dropped from the entry half too.
    #[test]
    fn status_entry_paths_join_the_tracked_path_union() {
        use crate::git::state::{IndexEntry, StatusCollection, StatusEntry};

        const UNTRACKED: &str = "apg/layers/domain/service/place-order.json";
        let status = StatusCollection {
            entries: vec![
                StatusEntry {
                    path: UNTRACKED.into(),
                    bits: git2::Status::WT_NEW.bits(),
                    index_oid: None,
                    content: Some(b"{}".to_vec()),
                },
                StatusEntry {
                    path: "apg/backlog/item.md".into(),
                    bits: git2::Status::WT_NEW.bits(),
                    index_oid: None,
                    content: Some(b"{}".to_vec()),
                },
            ],
            index: vec![IndexEntry {
                path: "src/tracked.rs".into(),
                mode: 0o100644,
                oid: "a".repeat(40),
                flags: 0,
            }],
            renames: Vec::new(),
        };
        assert_eq!(
            status_content_paths(&status),
            strings(&[UNTRACKED, "src/tracked.rs"]),
            "the status-side path set is index ∪ entries with the excluded tree dropped"
        );
    }

    /// `ContentSource::status_paths`'s provided default delegates to
    /// `tracked_paths`: a source that overrides only `tracked_paths` reports
    /// the same path set for both.
    #[test]
    fn content_source_status_paths_defaults_to_tracked_paths() {
        let content = DefaultStatusContent(strings(&[
            "apg/layers/domain/service/place-order.json",
            "src/a.rs",
        ]));
        assert_eq!(
            content.status_paths(),
            content.tracked_paths(),
            "the defaulted status_paths is tracked_paths"
        );
        assert_eq!(
            content.status_paths(),
            strings(&["apg/layers/domain/service/place-order.json", "src/a.rs"])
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

    /// The required-stamp-name matrix: the six tier names always, `review:global`
    /// exactly on `global_touched`, and the plan boundary while any phase lacks
    /// the stored completion latch — a derived-complete or stored-`done` phase
    /// without the latch keeps its name, an unresolved `Feedback` never drops an
    /// unlatched phase's name and never keeps a latched one, the whole boundary
    /// drops once every phase is latched, and phase numbers sort as rendered
    /// strings. Each row also pins rendered order and `parse_name` round-trip.
    #[test]
    fn required_stamp_name_matrix_selects_tiers_global_and_open_plan_names() {
        let open_three = [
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
        ];

        assert_required_names("no phases", &[], false, &TIER_NAMES);
        assert_required_names(
            "no phases, global touched",
            &[],
            true,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:global",
                "review:requirements",
                "review:solution",
            ],
        );

        let pending = [
            phase("demo", 1, "pending"),
            phase("demo", 2, "pending"),
            phase("demo", 3, "pending"),
        ];
        assert_required_names("pending phases", &pending, false, &open_three);
        assert_required_names(
            "pending phases, global touched",
            &pending,
            true,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:global",
                "review:plan-holistic",
                "review:plan-phase-1",
                "review:plan-phase-2",
                "review:plan-phase-3",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ],
        );

        let stored_done = [phase("demo", 1, "done"), phase("demo", 2, "done")];
        assert_required_names(
            "stored done without latch",
            &stored_done,
            false,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:plan-holistic",
                "review:plan-phase-1",
                "review:plan-phase-2",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ],
        );

        let mut derived_then_pending = derived_complete_phase("demo", 1, 1);
        derived_then_pending.extend([phase("demo", 2, "pending"), phase("demo", 3, "pending")]);
        assert_required_names(
            "derived complete without latch",
            &derived_then_pending,
            false,
            &open_three,
        );

        let mut feedback_unlatched = derived_complete_phase("demo", 1, 1);
        feedback_unlatched.extend([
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
        assert_required_names(
            "unlatched derived-complete phase under feedback",
            &feedback_unlatched,
            false,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:plan-holistic",
                "review:plan-phase-1",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ],
        );

        let mut feedback_latched = latched_complete_phase("demo", 1, 1);
        feedback_latched.extend([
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
        assert_required_names(
            "latched phase beside an unlatched phase",
            &feedback_latched,
            false,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:plan-holistic",
                "review:plan-phase-2",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ],
        );

        let mut every_latched = latched_complete_phase("demo", 1, 1);
        every_latched.extend(latched_complete_phase("demo", 2, 1));
        assert_required_names("every phase latched", &every_latched, false, &TIER_NAMES);
        assert_required_names(
            "every phase latched, global touched",
            &every_latched,
            true,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:global",
                "review:requirements",
                "review:solution",
            ],
        );

        let phase_numbers = [phase("demo", 10, "pending"), phase("demo", 2, "pending")];
        assert_required_names(
            "phase numbers sort as rendered strings",
            &phase_numbers,
            false,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:plan-holistic",
                "review:plan-phase-10",
                "review:plan-phase-2",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ],
        );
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

    /// The predecessor gate's log-only matrix: an empty required slice accepts
    /// and reads no content; an empty log names every required review in the
    /// required order; a log holding no matching review — feedback events,
    /// another kind, or another scope — names every required review missing
    /// without reading content; and every plan-family name renders through the
    /// reviewer's `review:` vocabulary.
    #[test]
    fn predecessor_gate_names_missing_reviews_from_the_log_alone() {
        assert_predecessor_gate(
            "empty required",
            &[],
            &StampLog::new(),
            &UntouchedContent,
            None,
        );
        assert_predecessor_gate(
            "empty log",
            &[StampName::Domain],
            &StampLog::new(),
            &UntouchedContent,
            Some(&["missing: review:domain"]),
        );
        assert_predecessor_gate(
            "empty log, every plan family",
            &[
                StampName::PlanSkeleton,
                StampName::PlanPhase(2),
                StampName::PhasePreStart(1),
                StampName::PlanHolistic,
                StampName::ImplementationPhase(3),
            ],
            &StampLog::new(),
            &UntouchedContent,
            Some(&[
                "missing: review:plan-skeleton, review:plan-phase-2, review:phase-pre-start-1, review:plan-holistic, review:implementation-phase-3",
                "`apg plan stamp demo <name>`",
            ]),
        );
        let mut feedback_log = StampLog::new();
        feedback_log.append(StampEvent::FeedbackOpened {
            sha: "filed".into(),
            feedback: "demo/feedback-1".into(),
        });
        assert_predecessor_gate(
            "feedback-only log",
            &[StampName::Requirements, StampName::Global],
            &feedback_log,
            &UntouchedContent,
            Some(&["missing: review:requirements, review:global"]),
        );
        assert_predecessor_gate(
            "lint kind does not satisfy a review predecessor",
            &[StampName::Domain],
            &stamp_log(&[("lint:domain", "whatever")]),
            &UntouchedContent,
            Some(&["missing: review:domain"]),
        );
        assert_predecessor_gate(
            "another numbered phase does not satisfy the required phase",
            &[StampName::ImplementationPhase(1)],
            &stamp_log(&[("review:implementation-phase-2", "whatever")]),
            &UntouchedContent,
            Some(&["missing: review:implementation-phase-1"]),
        );
    }

    /// The `node_content_bytes` canonical fold decision table: the body, the
    /// sorted properties map and the out-edges sorted by `(kind, target,
    /// properties)` are encoded behind fixed-width little-endian `u64` length
    /// prefixes and sequence counts; a body, property, out-edge kind/target/
    /// property change moves the bytes, while a reordered out-edge input or an
    /// added/changed in-edge leaves them byte-identical.
    #[test]
    fn node_content_bytes_matrix_pins_the_canonical_field_fold() {
        let reference = node_content_bytes(&node_fixture());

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
        assert_eq!(reference, expected, "the canonical encoding");

        let mut mutated = Vec::new();
        let mut body = node_fixture();
        body.body = "Place orders quickly".into();
        mutated.push(("a body change", body));
        let mut property = node_fixture();
        property
            .properties
            .insert("feature".into(), "billing".into());
        mutated.push(("a property change", property));
        let mut edge_kind = node_fixture();
        edge_kind.out[0].kind = "contains".into();
        mutated.push(("an out-edge kind change", edge_kind));
        let mut edge_target = node_fixture();
        edge_target.out[0].target = "requirements.requirement.other".into();
        mutated.push(("an out-edge target change", edge_target));
        let mut edge_properties = node_fixture();
        edge_properties.out[0]
            .properties
            .insert("kind".into(), "extended".into());
        mutated.push(("an out-edge property change", edge_properties));
        for (label, node) in &mutated {
            assert_ne!(
                node_content_bytes(node),
                reference,
                "{label} must move the bytes"
            );
        }

        let mut reversed = node_fixture();
        reversed.out.reverse();
        let mut added_in_edge = node_fixture();
        added_in_edge
            .in_edges
            .push(in_edge("driven-by", "domain.service.refunds"));
        let mut changed_in_edge = node_fixture();
        changed_in_edge.in_edges[0]
            .properties
            .insert("kind".into(), "core".into());
        for (label, node) in [
            ("a reversed out-edge order", reversed),
            ("an added in-edge", added_in_edge),
            ("a changed in-edge property", changed_in_edge),
        ] {
            assert_eq!(
                node_content_bytes(&node),
                reference,
                "{label} must not move the bytes"
            );
        }
    }

    /// The in-memory log's sequence contract: a new log is empty, each append
    /// assigns the next seq starting at 1 and keeps the appended order, and a
    /// log wrapped from explicit `(seq, event)` pairs keeps those pairs in
    /// order with a later append continuing one past the last seq it holds.
    #[test]
    fn stamp_log_appends_assign_increasing_seqs_and_preserve_the_event_order() {
        let mut log = StampLog::new();
        assert!(log.events().is_empty(), "a new log holds no event");

        let first = log.append(stamp_issued("review:requirements", "sha-1"));
        let second = log.append(stamp_issued("review:domain", "sha-2"));
        let third = log.append(stamp_issued("review:solution", "sha-3"));
        assert_eq!([first, second, third], [1, 2, 3]);
        let appended = [
            (1, stamp_issued("review:requirements", "sha-1")),
            (2, stamp_issued("review:domain", "sha-2")),
            (3, stamp_issued("review:solution", "sha-3")),
        ];
        assert_eq!(log.events(), appended.as_slice());

        let seeded_pairs = [
            (4, stamp_issued("review:plan-skeleton", "sha-4")),
            (9, stamp_issued("review:plan-holistic", "sha-9")),
        ];
        let mut seeded = StampLog::from_events(seeded_pairs.to_vec());
        assert_eq!(
            seeded.events(),
            seeded_pairs.as_slice(),
            "from_events must keep the pairs in the order given"
        );
        assert_eq!(
            seeded.append(stamp_issued("review:global", "sha-10")),
            10,
            "an append must continue past the last seq the log holds"
        );
        assert_eq!(
            seeded.events().last(),
            Some(&(10, stamp_issued("review:global", "sha-10")))
        );
    }

    /// The effective-stamp table over an injected event sequence: the last
    /// `stamp-issued` event whose recorded name parses to the same
    /// `(StampName, kind)` wins — a later non-matching name or kind does not
    /// supersede it, lint and review spellings are distinct requirements, every
    /// accepted spelling matches its canonical name, and non-issued or
    /// unparsable recorded events are ignored.
    #[test]
    fn effective_stamp_matrix_picks_the_last_matching_kind_and_name() {
        use super::super::gate::effective_stamp;

        let feedback = |seq: u64| {
            (
                seq,
                StampEvent::FeedbackResolved {
                    sha: "x".into(),
                    feedback: "p/feedback-1".into(),
                },
            )
        };
        let rows = [
            (
                "empty sequence",
                vec![],
                (StampName::ImplementationPhase(1), "review"),
                None,
            ),
            (
                "matching review stamp",
                vec![(1, stamp_issued("review:implementation-phase-1", "sha-a"))],
                (StampName::ImplementationPhase(1), "review"),
                Some("sha-a"),
            ),
            (
                "padded spelling denotes the same name",
                vec![(1, stamp_issued("review:implementation-phase-01", "sha-a"))],
                (StampName::ImplementationPhase(1), "review"),
                Some("sha-a"),
            ),
            (
                "lint spelling does not satisfy a review requirement",
                vec![(1, stamp_issued("lint:implementation-phase-1", "sha-a"))],
                (StampName::ImplementationPhase(1), "review"),
                None,
            ),
            (
                "lint spelling satisfies a lint requirement",
                vec![(1, stamp_issued("lint:implementation-phase-1", "sha-a"))],
                (StampName::ImplementationPhase(1), "lint"),
                Some("sha-a"),
            ),
            (
                "later matching event supersedes",
                vec![
                    (1, stamp_issued("review:implementation-phase-1", "old")),
                    (2, stamp_issued("review:implementation-phase-1", "new")),
                ],
                (StampName::ImplementationPhase(1), "review"),
                Some("new"),
            ),
            (
                "later non-matching name does not supersede",
                vec![
                    (1, stamp_issued("review:implementation-phase-1", "sha-a")),
                    (2, stamp_issued("review:implementation-phase-2", "sha-b")),
                ],
                (StampName::ImplementationPhase(1), "review"),
                Some("sha-a"),
            ),
            (
                "later other-kind spelling does not supersede",
                vec![
                    (1, stamp_issued("review:implementation-phase-1", "sha-a")),
                    (2, stamp_issued("lint:implementation-phase-1", "sha-b")),
                ],
                (StampName::ImplementationPhase(1), "review"),
                Some("sha-a"),
            ),
            (
                "non-issued events are ignored",
                vec![
                    (1, stamp_issued("review:implementation-phase-1", "sha-a")),
                    feedback(2),
                ],
                (StampName::ImplementationPhase(1), "review"),
                Some("sha-a"),
            ),
            (
                "unparsable recorded names are ignored",
                vec![
                    (1, stamp_issued("not-a-stamp-name", "sha-a")),
                    (2, stamp_issued("review:implementation-phase-1", "sha-a")),
                ],
                (StampName::ImplementationPhase(1), "review"),
                Some("sha-a"),
            ),
            (
                "only another phase recorded",
                vec![(1, stamp_issued("review:implementation-phase-2", "sha-b"))],
                (StampName::ImplementationPhase(1), "review"),
                None,
            ),
        ];
        for (label, events, required, expected) in rows {
            assert_eq!(
                effective_stamp(&events, required),
                expected,
                "{label}: {required:?}"
            );
        }
    }
}

mod int {
    use super::super::fold::fold_events;
    use super::super::gate::require_predecessor_with_log_records;
    use super::super::relevant_set::{
        entry_for_path, node_content_bytes, node_entry_for_path, resolve_implementation_set,
        resolve_plan_relevant_set, resolve_relevant_set, stamp_sha, stamp_sha_with_records,
    };
    use super::super::sha::content_sha;
    use super::*;

    /// `relevant_paths` over the in-memory content source: a path equal to a
    /// layer prefix or below it with a `/` boundary is selected (a mere
    /// character-prefix sibling is not); both the working and the committed
    /// half of the tracked set are selected, sorted and deduplicated; the layer
    /// sets grow cumulatively from `Requirements` to `Solution`; the plan names
    /// share the `Solution` set; and the implementation names select nothing.
    #[test]
    fn relevant_paths_matrix_selects_the_layer_prefix_set_over_content_source() {
        use super::super::relevant_set::relevant_paths;

        let oid = "a".repeat(40);
        const REQUIREMENTS: &str = "apg/layers/requirements/requirement/req.json";
        const DOMAIN: &str = "apg/layers/domain/service/service.json";
        const HEAD_ONLY: &str = "apg/layers/domain/service/head-only.json";
        const SOLUTION: &str = "apg/layers/solution/component/component.json";
        const GLOBAL: &str = "apg/layers/global/constraint/law.json";
        const GLOBAL_EXACT: &str = "apg/layers/global";
        const WORK_ONLY: &str = "apg/layers/global/constraint/work-only.json";
        const GLOBAL_SIBLING: &str = "apg/layers/globalish/law.json";
        let content = MemoryContentSource::new(
            &[
                (REQUIREMENTS, b"r"),
                (DOMAIN, b"d"),
                (SOLUTION, b"s"),
                (GLOBAL, b"g"),
                (GLOBAL_EXACT, b"e"),
                (WORK_ONLY, b"w"),
                (GLOBAL_SIBLING, b"x"),
                ("src/main.rs", b"m"),
            ],
            &[
                (REQUIREMENTS, 0o100644, &oid),
                (DOMAIN, 0o100644, &oid),
                (HEAD_ONLY, 0o100644, &oid),
                (SOLUTION, 0o100644, &oid),
                (GLOBAL, 0o100644, &oid),
                (GLOBAL_SIBLING, 0o100644, &oid),
                ("src/main.rs", 0o100644, &oid),
            ],
        );

        const GLOBAL_SET: [&str; 3] = [GLOBAL_EXACT, GLOBAL, WORK_ONLY];
        const REQUIREMENTS_SET: [&str; 4] = [GLOBAL_EXACT, GLOBAL, WORK_ONLY, REQUIREMENTS];
        const DOMAIN_SET: [&str; 6] = [
            HEAD_ONLY,
            DOMAIN,
            GLOBAL_EXACT,
            GLOBAL,
            WORK_ONLY,
            REQUIREMENTS,
        ];
        const SOLUTION_SET: [&str; 7] = [
            HEAD_ONLY,
            DOMAIN,
            GLOBAL_EXACT,
            GLOBAL,
            WORK_ONLY,
            REQUIREMENTS,
            SOLUTION,
        ];
        let cases: [(StampName, &[&str]); 10] = [
            (StampName::Requirements, &REQUIREMENTS_SET),
            (StampName::Domain, &DOMAIN_SET),
            (StampName::Solution, &SOLUTION_SET),
            (StampName::Global, &GLOBAL_SET),
            (StampName::PlanSkeleton, &SOLUTION_SET),
            (StampName::PlanPhase(1), &SOLUTION_SET),
            (StampName::PhasePreStart(1), &SOLUTION_SET),
            (StampName::PlanHolistic, &SOLUTION_SET),
            (StampName::Implementation, &[]),
            (StampName::ImplementationPhase(1), &[]),
        ];
        for (name, expected) in cases {
            assert_eq!(
                relevant_paths(name, &content),
                strings(expected),
                "{name:?}"
            );
        }

        let empty = MemoryContentSource::default();
        for name in [
            StampName::Requirements,
            StampName::Domain,
            StampName::Solution,
            StampName::Global,
            StampName::Implementation,
            StampName::PlanPhase(1),
        ] {
            assert!(
                relevant_paths(name, &empty).is_empty(),
                "{name:?} over an empty source"
            );
        }
    }

    /// A working-tree-only durable node file — the in-memory `work` half, with
    /// no HEAD entry, mirroring an untracked `apg/layers/...` node file that is
    /// only a git status entry — is selected by `relevant_paths` for every name
    /// whose layer prefixes cover it (and not for the names that do not), and
    /// its bytes and presence move that tier's `stamp_sha`.
    #[test]
    fn working_tree_only_node_file_is_selected_and_moves_the_tier_sha() {
        use super::super::relevant_set::relevant_paths;

        const UNTRACKED: &str = "apg/layers/domain/service/place-order.json";
        let raw_node = |body: &str| {
            let mut fixture = node("domain", "service", "place-order");
            fixture.body = body.into();
            serde_json::to_vec(&fixture).expect("the node serialises")
        };
        let first = raw_node("take orders");
        let second = raw_node("take orders, revised");
        let content = MemoryContentSource::new(&[(UNTRACKED, first.as_slice())], &[]);

        let selected: [(StampName, bool); 5] = [
            (StampName::Requirements, false),
            (StampName::Domain, true),
            (StampName::Solution, true),
            (StampName::Global, false),
            (StampName::PlanSkeleton, true),
        ];
        for (name, present) in selected {
            let paths = relevant_paths(name, &content);
            assert_eq!(
                paths,
                if present {
                    strings(&[UNTRACKED])
                } else {
                    Vec::new()
                },
                "{name:?} over the working-tree-only node file"
            );
        }

        let sha_of = |content: &MemoryContentSource| {
            stamp_sha(
                StampName::Domain,
                Path::new("apg-root"),
                "demo",
                content,
                &BTreeMap::new(),
            )
            .expect("the Domain sha computes")
        };
        let base = sha_of(&content);
        let edited = MemoryContentSource::new(&[(UNTRACKED, second.as_slice())], &[]);
        assert_ne!(
            sha_of(&edited),
            base,
            "editing the working-tree-only node file moves the Domain sha"
        );
        let absent = MemoryContentSource::default();
        assert_ne!(
            sha_of(&absent),
            base,
            "the working-tree-only node file's presence moves the Domain sha"
        );
    }

    /// A split `ContentSource` whose `tracked_paths` and `status_paths` differ:
    /// `relevant_paths` selects the status-side durable node file (the
    /// tracked-only node file is not selected), while
    /// `resolve_implementation_set` folds the tracked-side paths only (the
    /// status-only node file is absent).
    #[test]
    fn split_content_source_separates_status_selection_from_the_tracked_fold() {
        use super::super::relevant_set::relevant_paths;

        let oid = "a".repeat(40);
        const TRACKED_CODE: &str = "src/tracked.rs";
        const TRACKED_NODE: &str = "apg/layers/domain/service/tracked-only.json";
        const STATUS_NODE: &str = "apg/layers/domain/service/place-order.json";
        let tracked_node =
            serde_json::to_vec(&node("domain", "service", "tracked-only")).expect("serialises");
        let status_node =
            serde_json::to_vec(&node("domain", "service", "place-order")).expect("serialises");
        let content = SplitContent {
            inner: MemoryContentSource::new(
                &[
                    (TRACKED_CODE, b"fn main() {}"),
                    (TRACKED_NODE, tracked_node.as_slice()),
                    (STATUS_NODE, status_node.as_slice()),
                ],
                &[(TRACKED_CODE, 0o100644, &oid)],
            ),
            tracked: strings(&[TRACKED_CODE, TRACKED_NODE]),
            status: strings(&[STATUS_NODE]),
        };

        assert_eq!(
            relevant_paths(StampName::Domain, &content),
            strings(&[STATUS_NODE]),
            "relevant_paths selects the status-side path set"
        );
        let paths: Vec<String> = resolve_implementation_set(&content)
            .expect("the implementation set resolves")
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(
            paths,
            strings(&[TRACKED_CODE, TRACKED_NODE]),
            "resolve_implementation_set folds the tracked-side path set only"
        );
    }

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

    /// [`StampLog::fold`] folds the log's own sequence through the audit-state
    /// fold: the last `stamp-issued` per name wins, the appended feedback
    /// history lands on its item, and an empty log folds to an empty state.
    #[test]
    fn stamp_log_fold_derives_the_audit_state_from_its_sequence() {
        let mut log = StampLog::new();
        log.append(stamp_issued("sign-off", "first"));
        log.append(stamp_issued("sign-off", "second"));
        log.append(StampEvent::FeedbackOpened {
            sha: "a".into(),
            feedback: "p/feedback-1".into(),
        });
        log.append(StampEvent::FeedbackResolved {
            sha: "resolved".into(),
            feedback: "p/feedback-1".into(),
        });

        let items = strings(&["p/feedback-1"]);
        let state = log.fold(&items);
        assert_eq!(
            state.stamps["sign-off"],
            ("second".into(), "alice".into()),
            "the last stamp-issued under a name must win"
        );
        assert_eq!(
            state.feedback["p/feedback-1"],
            ("resolved".into(), Some("resolved".into()))
        );

        let empty = StampLog::new().fold(&items);
        assert!(empty.stamps.is_empty());
        assert!(empty.feedback.is_empty());
    }

    /// The gate-refusal matrix over the injected log and content source: an
    /// empty log leaves every required name missing (nothing hashed), a current
    /// tier stamp passes, a content change makes it stale, a later event
    /// supersedes an earlier one, `global_touched` adds `review:global` to the
    /// required set, and required plan names missing from an empty log are named
    /// without hashing.
    #[test]
    fn gate_refusal_matrix_names_missing_and_stale_stamps_over_log_and_content() {
        use super::super::relevant_set::stamp_sha;

        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement/req.json", b"req"),
                ("apg/layers/domain/service/svc.json", b"svc"),
                ("apg/layers/solution/component/cmp.json", b"cmp"),
                ("apg/layers/global/constraint/law.json", b"law"),
            ],
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
                ("apg/layers/domain/service/svc.json", 0o100644, &oid),
                ("apg/layers/solution/component/cmp.json", 0o100644, &oid),
                ("apg/layers/global/constraint/law.json", 0o100644, &oid),
            ],
        );
        let sha_of = |name: StampName, source: &MemoryContentSource| {
            stamp_sha(
                name,
                Path::new("apg-root"),
                "demo",
                source,
                &BTreeMap::new(),
            )
            .unwrap_or_else(|e| panic!("stamp_sha({name:?}) failed: {e}"))
        };
        let req = sha_of(StampName::Requirements, &content);
        let req = req.as_str();
        let dom = sha_of(StampName::Domain, &content);
        let dom = dom.as_str();
        let sol = sha_of(StampName::Solution, &content);
        let sol = sol.as_str();
        let glob = sha_of(StampName::Global, &content);
        let glob = glob.as_str();

        let log_of = |entries: &[(&str, &str)]| {
            let mut log = StampLog::new();
            for (name, sha) in entries {
                log.append(stamp_issued(name, sha));
            }
            log
        };

        let with_global = [
            "lint:domain",
            "lint:requirements",
            "lint:solution",
            "review:domain",
            "review:global",
            "review:requirements",
            "review:solution",
        ];

        assert_gate_refusal(
            "empty log",
            &[],
            false,
            &StampLog::new(),
            &content,
            &TIER_NAMES,
            &[],
        );
        assert_gate_refusal(
            "empty log, global touched",
            &[],
            true,
            &StampLog::new(),
            &content,
            &with_global,
            &[],
        );

        let current = log_of(&[
            ("review:requirements", req),
            ("review:domain", dom),
            ("review:solution", sol),
            ("lint:requirements", req),
            ("lint:domain", dom),
            ("lint:solution", sol),
        ]);
        assert_gate_refusal(
            "every tier stamp current",
            &[],
            false,
            &current,
            &content,
            &[],
            &[],
        );
        assert_gate_refusal(
            "every tier stamp current, global touched",
            &[],
            true,
            &current,
            &content,
            &["review:global"],
            &[],
        );

        let global_current = log_of(&[
            ("review:requirements", req),
            ("review:domain", dom),
            ("review:solution", sol),
            ("lint:requirements", req),
            ("lint:domain", dom),
            ("lint:solution", sol),
            ("review:global", glob),
        ]);
        assert_gate_refusal(
            "global stamp current, global touched",
            &[],
            true,
            &global_current,
            &content,
            &[],
            &[],
        );

        let missing_solution = log_of(&[
            ("review:requirements", req),
            ("review:domain", dom),
            ("lint:requirements", req),
            ("lint:domain", dom),
            ("lint:solution", sol),
        ]);
        assert_gate_refusal(
            "one required tier stamp missing",
            &[],
            false,
            &missing_solution,
            &content,
            &["review:solution"],
            &[],
        );

        let stale_content = MemoryContentSource::new(
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    b"req-edited",
                ),
                ("apg/layers/domain/service/svc.json", b"svc"),
                ("apg/layers/solution/component/cmp.json", b"cmp"),
                ("apg/layers/global/constraint/law.json", b"law"),
            ],
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
                ("apg/layers/domain/service/svc.json", 0o100644, &oid),
                ("apg/layers/solution/component/cmp.json", 0o100644, &oid),
                ("apg/layers/global/constraint/law.json", 0o100644, &oid),
            ],
        );
        let stale_requirements = sha_of(StampName::Requirements, &stale_content);
        let stale_requirements = stale_requirements.as_str();
        let stale_log = log_of(&[
            ("review:requirements", stale_requirements),
            ("review:domain", dom),
            ("review:solution", sol),
            ("lint:requirements", req),
            ("lint:domain", dom),
            ("lint:solution", sol),
        ]);
        assert_gate_refusal(
            "content changed after the stamp",
            &[],
            false,
            &stale_log,
            &content,
            &[],
            &["review:requirements"],
        );

        let superseded = log_of(&[
            ("review:domain", "stale-sha"),
            ("review:requirements", req),
            ("review:domain", dom),
            ("review:solution", sol),
            ("lint:requirements", req),
            ("lint:domain", dom),
            ("lint:solution", sol),
        ]);
        assert_gate_refusal(
            "later current stamp supersedes an earlier stale one",
            &[],
            false,
            &superseded,
            &content,
            &[],
            &[],
        );
        let unsuperseded = log_of(&[
            ("review:domain", dom),
            ("review:requirements", req),
            ("review:domain", "stale-sha"),
            ("review:solution", sol),
            ("lint:requirements", req),
            ("lint:domain", dom),
            ("lint:solution", sol),
        ]);
        assert_gate_refusal(
            "later stale stamp supersedes an earlier current one",
            &[],
            false,
            &unsuperseded,
            &content,
            &[],
            &["review:domain"],
        );

        let open_phase = [phase("demo", 1, "pending")];
        assert_gate_refusal(
            "empty log names the required plan stamps too",
            &open_phase,
            false,
            &StampLog::new(),
            &content,
            &[
                "lint:domain",
                "lint:requirements",
                "lint:solution",
                "review:domain",
                "review:plan-holistic",
                "review:plan-phase-1",
                "review:plan-skeleton",
                "review:requirements",
                "review:solution",
            ],
            &[],
        );
    }

    /// The predecessor-gate matrix over the injected log and content source: a
    /// current review passes, a content change or recorded mismatch makes it
    /// stale, a later event supersedes an earlier one by seq, accepted spellings
    /// satisfy the canonical requirement, missing and stale names are reported
    /// together in the required order, and the implementation-phase review hashes
    /// the tracked tree purely over the content source.
    #[test]
    fn predecessor_gate_matrix_passes_current_reviews_and_names_stale_ones_over_log_and_content() {
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement/req.json", b"req"),
                ("apg/layers/domain/service/svc.json", b"svc"),
                ("apg/layers/solution/component/cmp.json", b"cmp"),
                ("apg/layers/global/constraint/law.json", b"law"),
                ("src/main.rs", b"main"),
            ],
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
                ("apg/layers/domain/service/svc.json", 0o100644, &oid),
                ("apg/layers/solution/component/cmp.json", 0o100644, &oid),
                ("apg/layers/global/constraint/law.json", 0o100644, &oid),
                ("src/main.rs", 0o100644, &oid),
            ],
        );
        let req = stamp_sha_of(StampName::Requirements, &content);
        let dom = stamp_sha_of(StampName::Domain, &content);
        let impl_phase = stamp_sha_of(StampName::ImplementationPhase(1), &content);
        let req = req.as_str();
        let dom = dom.as_str();
        let impl_phase = impl_phase.as_str();

        assert_predecessor_gate(
            "current tier review",
            &[StampName::Domain],
            &stamp_log(&[("review:domain", dom)]),
            &content,
            None,
        );
        assert_predecessor_gate(
            "every required tier review current",
            &[StampName::Requirements, StampName::Domain],
            &stamp_log(&[("review:requirements", req), ("review:domain", dom)]),
            &content,
            None,
        );
        assert_predecessor_gate(
            "stale tier review",
            &[StampName::Domain],
            &stamp_log(&[("review:domain", "stale-sha")]),
            &content,
            Some(&[
                "stale (the content changed since the stamp was issued): review:domain — issue each predecessor with `apg plan stamp demo <name>` (a stale stamp must be re-issued)",
            ]),
        );

        let moved = MemoryContentSource::new(
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    b"req-edited",
                ),
                ("apg/layers/domain/service/svc.json", b"svc"),
                ("apg/layers/solution/component/cmp.json", b"cmp"),
                ("apg/layers/global/constraint/law.json", b"law"),
                ("src/main.rs", b"main"),
            ],
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
                ("apg/layers/domain/service/svc.json", 0o100644, &oid),
                ("apg/layers/solution/component/cmp.json", 0o100644, &oid),
                ("apg/layers/global/constraint/law.json", 0o100644, &oid),
                ("src/main.rs", 0o100644, &oid),
            ],
        );
        assert_predecessor_gate(
            "content moved after the review",
            &[StampName::Requirements],
            &stamp_log(&[("review:requirements", req)]),
            &moved,
            Some(&["stale (the content changed since the stamp was issued): review:requirements"]),
        );

        assert_predecessor_gate(
            "later current review supersedes an earlier stale one",
            &[StampName::Domain],
            &stamp_log(&[("review:domain", "stale-sha"), ("review:domain", dom)]),
            &content,
            None,
        );
        assert_predecessor_gate(
            "later stale review supersedes an earlier current one",
            &[StampName::Domain],
            &stamp_log(&[("review:domain", dom), ("review:domain", "stale-sha")]),
            &content,
            Some(&["stale (the content changed since the stamp was issued): review:domain"]),
        );

        assert_predecessor_gate(
            "missing and stale names reported together",
            &[StampName::Requirements, StampName::Domain],
            &stamp_log(&[("review:domain", "stale-sha")]),
            &content,
            Some(&[
                "missing: review:requirements; stale (the content changed since the stamp was issued): review:domain — issue each predecessor",
            ]),
        );

        assert_predecessor_gate(
            "padded spelling satisfies the canonical implementation-phase requirement",
            &[StampName::ImplementationPhase(1)],
            &stamp_log(&[("review:implementation-phase-01", impl_phase)]),
            &content,
            None,
        );
        assert_predecessor_gate(
            "later canonical review supersedes an earlier padded one",
            &[StampName::ImplementationPhase(1)],
            &stamp_log(&[
                ("review:implementation-phase-01", "stale-sha"),
                ("review:implementation-phase-1", impl_phase),
            ]),
            &content,
            None,
        );
        assert_predecessor_gate(
            "later padded review supersedes an earlier canonical one",
            &[StampName::ImplementationPhase(1)],
            &stamp_log(&[
                ("review:implementation-phase-1", impl_phase),
                ("review:implementation-phase-01", "stale-sha"),
            ]),
            &content,
            Some(&[
                "stale (the content changed since the stamp was issued): review:implementation-phase-1",
            ]),
        );
    }

    /// The completion-evidence matrix over the injected log and content source:
    /// an empty log or one recording no `review:` implementation-phase name
    /// returns the empty map without hashing (the untouched source panics on
    /// any read); a current review stamp yields its phase mapped to the sha;
    /// padded spellings match their canonical phase; `lint:` implementation-phase
    /// names and tier reviews yield nothing; a recorded sha mismatch or moved
    /// content drops the phase; a later event supersedes an earlier one by seq;
    /// feedback events do not disturb the evidence; and mixed current/stale
    /// phases keep only the current ones.
    #[test]
    fn implementation_phase_stamps_matrix_keeps_only_current_review_evidence_over_log_and_content()
    {
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("src/main.rs", b"main"),
                ("apg/layers/requirements/requirement/req.json", b"req"),
            ],
            &[
                ("src/main.rs", 0o100644, &oid),
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
            ],
        );
        let sha = stamp_sha_of(StampName::ImplementationPhase(1), &content);
        let sha = sha.as_str();
        let untouched = UntouchedContent;

        assert_implementation_stamps(
            "empty log hashes nothing",
            &StampLog::new(),
            &untouched,
            &[],
        );
        assert_implementation_stamps(
            "no implementation-phase review name hashes nothing",
            &stamp_log(&[
                ("review:requirements", "whatever"),
                ("review:plan-phase-1", "whatever"),
                ("lint:implementation-phase-1", sha),
            ]),
            &untouched,
            &[],
        );

        assert_implementation_stamps(
            "current review stamp yields its phase and sha",
            &stamp_log(&[("review:implementation-phase-1", sha)]),
            &content,
            &[(1, sha)],
        );
        assert_implementation_stamps(
            "padded spelling matches its canonical phase",
            &stamp_log(&[("review:implementation-phase-01", sha)]),
            &content,
            &[(1, sha)],
        );
        assert_implementation_stamps(
            "lint implementation-phase name yields no evidence",
            &stamp_log(&[("lint:implementation-phase-1", sha)]),
            &content,
            &[],
        );
        assert_implementation_stamps(
            "recorded sha mismatch is stale and dropped",
            &stamp_log(&[("review:implementation-phase-1", "stale-sha")]),
            &content,
            &[],
        );

        let moved = MemoryContentSource::new(
            &[
                ("src/main.rs", b"main-edited"),
                ("apg/layers/requirements/requirement/req.json", b"req"),
            ],
            &[
                ("src/main.rs", 0o100644, &oid),
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
            ],
        );
        assert_ne!(
            stamp_sha_of(StampName::ImplementationPhase(1), &moved),
            sha,
            "the moved content must hash differently"
        );
        assert_implementation_stamps(
            "content moved after the stamp is stale and dropped",
            &stamp_log(&[("review:implementation-phase-1", sha)]),
            &moved,
            &[],
        );

        assert_implementation_stamps(
            "later current stamp supersedes an earlier stale one",
            &stamp_log(&[
                ("review:implementation-phase-1", "stale-sha"),
                ("review:implementation-phase-1", sha),
            ]),
            &content,
            &[(1, sha)],
        );
        assert_implementation_stamps(
            "later padded stale stamp supersedes an earlier canonical current one",
            &stamp_log(&[
                ("review:implementation-phase-1", sha),
                ("review:implementation-phase-01", "stale-sha"),
            ]),
            &content,
            &[],
        );

        let mut with_feedback = stamp_log(&[("review:implementation-phase-1", sha)]);
        with_feedback.append(StampEvent::FeedbackOpened {
            sha: "filed".into(),
            feedback: "demo/feedback-1".into(),
        });
        assert_implementation_stamps(
            "feedback events do not disturb the evidence",
            &with_feedback,
            &content,
            &[(1, sha)],
        );
        let mut feedback_only = StampLog::new();
        feedback_only.append(StampEvent::FeedbackResolved {
            sha: "resolved".into(),
            feedback: "demo/feedback-1".into(),
        });
        assert_implementation_stamps(
            "feedback-only log yields no evidence",
            &feedback_only,
            &content,
            &[],
        );

        assert_implementation_stamps(
            "both phases current fold the same tracked tree",
            &stamp_log(&[
                ("review:implementation-phase-1", sha),
                ("review:implementation-phase-2", sha),
            ]),
            &content,
            &[(1, sha), (2, sha)],
        );
        assert_implementation_stamps(
            "mixed current and stale phases keep only the current one",
            &stamp_log(&[
                ("review:implementation-phase-1", "stale-sha"),
                ("review:implementation-phase-02", sha),
            ]),
            &content,
            &[(2, sha)],
        );
    }

    /// The current-review-stamp matrix over the injected log and content
    /// source: an empty log or one recording no `review:` name hashes nothing
    /// (the untouched source panics on any read); a current review stamp is
    /// reported once in log first-appearance order; `lint:` names, feedback
    /// events and unparsable recorded names are ignored; padded spellings match
    /// their canonical name; a recorded sha mismatch or moved content drops the
    /// name; a later event supersedes an earlier one by seq; and mixed
    /// current/stale reviews keep only the current ones.
    #[test]
    fn current_review_stamps_matrix_keeps_only_current_reviews_over_log_and_content() {
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement/req.json", b"req"),
                ("apg/layers/domain/service/svc.json", b"svc"),
                ("apg/layers/solution/component/cmp.json", b"cmp"),
                ("apg/layers/global/constraint/law.json", b"law"),
                ("src/main.rs", b"main"),
            ],
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
                ("apg/layers/domain/service/svc.json", 0o100644, &oid),
                ("apg/layers/solution/component/cmp.json", 0o100644, &oid),
                ("apg/layers/global/constraint/law.json", 0o100644, &oid),
                ("src/main.rs", 0o100644, &oid),
            ],
        );
        let req = stamp_sha_of(StampName::Requirements, &content);
        let dom = stamp_sha_of(StampName::Domain, &content);
        let impl_phase = stamp_sha_of(StampName::ImplementationPhase(1), &content);
        let req = req.as_str();
        let dom = dom.as_str();
        let impl_phase = impl_phase.as_str();
        let untouched = UntouchedContent;

        assert_current_reviews(
            "empty log hashes nothing",
            &StampLog::new(),
            &untouched,
            &[],
        );

        let mut feedback_only = StampLog::new();
        feedback_only.append(StampEvent::FeedbackOpened {
            sha: "filed".into(),
            feedback: "demo/feedback-1".into(),
        });
        assert_current_reviews(
            "feedback-only log hashes nothing",
            &feedback_only,
            &untouched,
            &[],
        );
        assert_current_reviews(
            "lint and unparsable names have nothing to hash",
            &stamp_log(&[
                ("lint:requirements", req),
                ("lint:implementation-phase-1", impl_phase),
                ("not-a-stamp-name", "whatever"),
            ]),
            &untouched,
            &[],
        );

        assert_current_reviews(
            "current review stamps keep log first-appearance order once each",
            &stamp_log(&[
                ("review:domain", dom),
                ("review:requirements", req),
                ("review:domain", dom),
            ]),
            &content,
            &[StampName::Domain, StampName::Requirements],
        );
        let mut with_feedback = stamp_log(&[("review:requirements", req)]);
        with_feedback.append(StampEvent::FeedbackResolved {
            sha: "resolved".into(),
            feedback: "demo/feedback-1".into(),
        });
        assert_current_reviews(
            "feedback events do not disturb a current review",
            &with_feedback,
            &content,
            &[StampName::Requirements],
        );
        assert_current_reviews(
            "padded implementation-phase spelling matches its canonical name",
            &stamp_log(&[("review:implementation-phase-01", impl_phase)]),
            &content,
            &[StampName::ImplementationPhase(1)],
        );
        assert_current_reviews(
            "recorded sha mismatch is stale and dropped",
            &stamp_log(&[("review:domain", "stale-sha")]),
            &content,
            &[],
        );

        let moved = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement/req.json", b"req"),
                ("apg/layers/domain/service/svc.json", b"svc-edited"),
                ("apg/layers/solution/component/cmp.json", b"cmp"),
                ("apg/layers/global/constraint/law.json", b"law"),
                ("src/main.rs", b"main"),
            ],
            &[
                (
                    "apg/layers/requirements/requirement/req.json",
                    0o100644,
                    &oid,
                ),
                ("apg/layers/domain/service/svc.json", 0o100644, &oid),
                ("apg/layers/solution/component/cmp.json", 0o100644, &oid),
                ("apg/layers/global/constraint/law.json", 0o100644, &oid),
                ("src/main.rs", 0o100644, &oid),
            ],
        );
        assert_ne!(
            stamp_sha_of(StampName::Domain, &moved),
            dom,
            "the moved content must hash differently"
        );
        assert_current_reviews(
            "content moved after the stamp is stale and dropped",
            &stamp_log(&[("review:domain", dom)]),
            &moved,
            &[],
        );

        assert_current_reviews(
            "later current review supersedes an earlier stale one",
            &stamp_log(&[("review:domain", "stale-sha"), ("review:domain", dom)]),
            &content,
            &[StampName::Domain],
        );
        assert_current_reviews(
            "later stale review supersedes an earlier current one",
            &stamp_log(&[("review:domain", dom), ("review:domain", "stale-sha")]),
            &content,
            &[],
        );
        assert_current_reviews(
            "later padded stale review supersedes an earlier canonical current one",
            &stamp_log(&[
                ("review:implementation-phase-1", impl_phase),
                ("review:implementation-phase-01", "stale-sha"),
            ]),
            &content,
            &[],
        );
        assert_current_reviews(
            "mixed current and stale reviews keep only the current ones",
            &stamp_log(&[
                ("review:domain", dom),
                ("review:requirements", "stale-sha"),
                ("review:implementation-phase-2", impl_phase),
                ("review:requirements", req),
            ]),
            &content,
            &[
                StampName::Domain,
                StampName::Requirements,
                StampName::ImplementationPhase(2),
            ],
        );
    }

    /// The `MemoryContentSource` path-set decision table for both
    /// `tracked_paths` and `status_paths`: each is the sorted, deduplicated
    /// union of the working-tree and HEAD keys (work ∪ head), with an
    /// index-only staged addition and a HEAD-only staged deletion both kept
    /// and the excluded trees dropped.
    #[test]
    fn memory_content_source_matrix_pins_tracked_paths_union_and_exclusions() {
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("src/lib.rs", b"lib"),
                ("src/shared.rs", b"shared"),
                ("apg/backlog/item.md", b"item"),
            ],
            &[
                ("src/shared.rs", 0o100644, &oid),
                ("src/gone.rs", 0o100644, &oid),
                ("apg/logs/change.log", 0o100644, &oid),
            ],
        );
        let expected = strings(&["src/gone.rs", "src/lib.rs", "src/shared.rs"]);
        assert_eq!(
            content.tracked_paths(),
            expected,
            "the sorted deduplicated union of both halves, excluded trees dropped"
        );
        assert_eq!(
            content.status_paths(),
            expected,
            "status_paths is the same work ∪ head union as tracked_paths"
        );
        assert!(
            MemoryContentSource::default().tracked_paths().is_empty(),
            "an empty source tracks nothing"
        );
        assert!(
            MemoryContentSource::default().status_paths().is_empty(),
            "an empty source has no status-side paths"
        );
    }

    /// The `MemoryContentSource` entry contract: a present HEAD entry returns
    /// its filemode and oid, an absent one `None`; working-tree bytes
    /// distinguish an empty file (`Some(vec![])`) from an absent path (`None`);
    /// a path that is not repo-relative is a named error on both lookups.
    #[test]
    fn memory_content_source_matrix_pins_entry_present_absent_empty_and_unsupported() {
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[("src/lib.rs", b"lib"), ("src/empty.rs", b"")],
            &[("src/lib.rs", 0o100644, &oid)],
        );

        let head_rows: [(&str, Option<(u32, String)>); 2] = [
            ("src/lib.rs", Some((0o100644, oid.clone()))),
            ("src/absent.rs", None),
        ];
        for (path, expected) in head_rows {
            assert_eq!(
                content.head_entry(path).unwrap(),
                expected,
                "head_entry({path})"
            );
        }

        let work_rows: [(&str, Option<&[u8]>); 3] = [
            ("src/lib.rs", Some(b"lib")),
            ("src/empty.rs", Some(b"")),
            ("src/absent.rs", None),
        ];
        for (path, expected) in work_rows {
            assert_eq!(
                content.working_tree_bytes(path).unwrap().as_deref(),
                expected,
                "working_tree_bytes({path})"
            );
        }

        for path in ["", "/abs/src/lib.rs", "../src/lib.rs", "src/./lib.rs"] {
            let head = content.head_entry(path).unwrap_err().to_string();
            assert!(
                head.contains(path),
                "the refusal must name `{path}`: {head}"
            );
            let work = content.working_tree_bytes(path).unwrap_err().to_string();
            assert!(
                work.contains(path),
                "the refusal must name `{path}`: {work}"
            );
        }
    }

    /// The spec-name fold movement table over the in-memory content source:
    /// editing a requirements-layer file moves all three spec names, a domain
    /// file moves Domain and Solution, a solution file moves Solution alone, a
    /// global file moves all three, and a non-layer file moves none.
    #[test]
    fn spec_name_fold_matrix_moves_only_the_covering_layers() {
        const REQ: &str = "apg/layers/requirements/requirement.capture.md";
        const DOM: &str = "apg/layers/domain/service.capture.md";
        const SOL: &str = "apg/layers/solution/component.capture.md";
        const GLOB: &str = "apg/layers/global/constraint.law.md";
        const OUTSIDE: &str = "src/notes.txt";
        let oid = "a".repeat(40);
        let base: [(&str, &[u8]); 5] = [
            (REQ, b"requirement body\n"),
            (DOM, b"service body\n"),
            (SOL, b"component body\n"),
            (GLOB, b"law body\n"),
            (OUTSIDE, b"outside the layers\n"),
        ];
        let source = |edits: &[(&str, &[u8])]| {
            let mut work: Vec<(&str, &[u8])> = base.to_vec();
            for (edited, new_bytes) in edits {
                for (path, bytes) in &mut work {
                    if *path == *edited {
                        *bytes = *new_bytes;
                    }
                }
            }
            let head: Vec<(&str, u32, &str)> = base
                .iter()
                .map(|(path, _)| (*path, 0o100644, oid.as_str()))
                .collect();
            MemoryContentSource::new(&work, &head)
        };
        let baseline = spec_shas(&source(&[]));
        let rows: [(&str, &str, &[u8], [bool; 3]); 5] = [
            (
                "requirements edit",
                REQ,
                b"requirement body, revised\n",
                [true, true, true],
            ),
            (
                "domain edit",
                DOM,
                b"service body, revised\n",
                [false, true, true],
            ),
            (
                "solution edit",
                SOL,
                b"component body, revised\n",
                [false, false, true],
            ),
            (
                "global edit",
                GLOB,
                b"law body, revised\n",
                [true, true, true],
            ),
            (
                "outside edit",
                OUTSIDE,
                b"outside the layers, revised\n",
                [false, false, false],
            ),
        ];
        for (label, path, bytes, moved) in rows {
            let after = spec_shas(&source(&[(path, bytes)]));
            for i in 0..3 {
                if moved[i] {
                    assert_ne!(after[i], baseline[i], "{label} must move spec name {i}");
                } else {
                    assert_eq!(after[i], baseline[i], "{label} must not move spec name {i}");
                }
            }
        }
    }

    /// The plan-name fold movement table over the in-memory content source and
    /// an in-memory records slice: a task add moves its phase and holistic only;
    /// a phase title edit moves skeleton, that phase and holistic; a task title
    /// or operation-edge edit moves its phase and holistic; a status flip, a
    /// completion-latch flip and an `apg/logs` append move none; a touched-file
    /// or rename-destination edit moves that phase and holistic; a layer edit
    /// moves every plan name. Every definition entry is the zero-padded plan FQN.
    #[test]
    fn plan_name_fold_matrix_moves_definitions_and_touched_files_only() {
        let project = "proj";
        let glob = "apg/layers/global/constraint.fixture.md";
        let sol = "apg/layers/solution/component.fixture.md";
        let log = "apg/logs/changeset.log";
        let oid = "a".repeat(40);
        let base: [(&str, &[u8]); 6] = [
            ("src/touched.rs", b"touched v1\n"),
            ("src/source.rs", b"source v1\n"),
            ("src/landing.rs", b"landing v1\n"),
            (log, b"change-set log v1\n"),
            (glob, b"law v1\n"),
            (sol, b"component v1\n"),
        ];
        let source = |edits: &[(&str, &[u8])]| {
            let mut work: Vec<(&str, &[u8])> = base.to_vec();
            for (edited, new_bytes) in edits {
                for (path, bytes) in &mut work {
                    if *path == *edited {
                        *bytes = *new_bytes;
                    }
                }
            }
            let head: Vec<(&str, u32, &str)> = base
                .iter()
                .map(|(path, _)| (*path, 0o100644, oid.as_str()))
                .collect();
            MemoryContentSource::new(&work, &head)
        };

        let mut records = plan_fixture_records(project);
        let content = source(&[]);
        let mut shas = plan_shas(&content, project, &records);

        for name in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanPhase(2),
            StampName::PlanHolistic,
        ] {
            let paths = plan_paths(&content, project, &records, name);
            assert!(
                paths.iter().any(|path| path == glob),
                "{name:?}: the global layer is in every plan-name set"
            );
            assert!(
                !paths.iter().any(|path| path == log),
                "{name:?}: an excluded apg/logs path is in no plan-name set"
            );
        }
        let phase1 = plan_paths(&content, project, &records, StampName::PlanPhase(1));
        for path in ["src/touched.rs", "src/source.rs", "src/landing.rs"] {
            assert!(
                phase1.iter().any(|candidate| candidate == path),
                "phase-01 touches `{path}`"
            );
        }
        for name in [StampName::PlanPhase(2), StampName::PlanSkeleton] {
            assert!(
                !plan_paths(&content, project, &records, name)
                    .iter()
                    .any(|path| path.starts_with("src/")),
                "{name:?}: a taskless name touches no code path"
            );
        }
        for (name, entry) in [
            (StampName::PlanSkeleton, "proj/plan.skeleton"),
            (StampName::PlanPhase(1), "proj/plan.phase-01"),
            (StampName::PlanPhase(2), "proj/plan.phase-02"),
            (StampName::PlanHolistic, "proj/plan.holistic"),
        ] {
            assert!(
                plan_paths(&content, project, &records, name)
                    .iter()
                    .any(|path| path == entry),
                "{name:?}: the definition entry is `{entry}`"
            );
        }
        assert!(
            !plan_paths(&content, project, &records, StampName::PlanPhase(1))
                .iter()
                .any(|path| path == "proj/plan.phase-1"),
            "the definition entry is zero-padded, never `plan.phase-1`"
        );

        let task1 = format!("{project}/plan.phase-01.task-1");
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
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, true, false, true],
            "authoring a task",
        );
        shas = after;

        for record in &mut records {
            if let Record::PlanPhase {
                number: 1, title, ..
            } = record
            {
                *title = "Phase one, revised".to_string();
            }
        }
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [true, true, false, true],
            "a phase title edit",
        );
        shas = after;

        for record in &mut records {
            if let Record::Task { fqn, title, .. } = record
                && *fqn == task1
            {
                *title = "Touch, revised".to_string();
            }
        }
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a task title edit",
        );
        shas = after;

        for record in &mut records {
            if let Record::FileModify { from, to } = record
                && *from == task1
            {
                *to = "src/source.rs".to_string();
            }
        }
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a task operation-edge edit",
        );
        shas = after;

        for record in &mut records {
            match record {
                Record::PlanPhase { status, .. } => *status = "done".to_string(),
                Record::Task { status, .. } => *status = "done".to_string(),
                _ => {}
            }
        }
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, false, false, false],
            "a phase/task status flip",
        );
        shas = after;

        for record in &mut records {
            if let Record::PlanPhase {
                number: 1,
                completion,
                ..
            } = record
            {
                *completion = Some(true);
            }
        }
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, false, false, false],
            "a completion-latch flip",
        );
        shas = after;

        let content = source(&[("src/source.rs", b"source v2\n")]);
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a touched-file edit",
        );
        shas = after;

        let content = source(&[
            ("src/source.rs", b"source v2\n"),
            ("src/landing.rs", b"landing v2\n"),
        ]);
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, true, false, true],
            "a rename destination edit",
        );
        shas = after;

        let content = source(&[
            ("src/source.rs", b"source v2\n"),
            ("src/landing.rs", b"landing v2\n"),
            (sol, b"component v1, revised\n"),
        ]);
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [true, true, true, true],
            "a solution layer edit",
        );
        shas = after;

        let content = source(&[
            ("src/source.rs", b"source v2\n"),
            ("src/landing.rs", b"landing v2\n"),
            (sol, b"component v1, revised\n"),
            (glob, b"law v1, revised\n"),
        ]);
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [true, true, true, true],
            "a global layer edit",
        );
        shas = after;

        let content = source(&[
            ("src/source.rs", b"source v2\n"),
            ("src/landing.rs", b"landing v2\n"),
            (sol, b"component v1, revised\n"),
            (glob, b"law v1, revised\n"),
            (log, b"change-set log v1\nappended\n"),
        ]);
        let after = plan_shas(&content, project, &records);
        assert_plan_moved(
            &shas,
            &after,
            [false, false, false, false],
            "an apg/logs append",
        );
    }

    /// The `stamp_sha` agreement table over the in-memory content source: the
    /// specification names and Implementation fold exactly `content_sha` over
    /// their resolver's entries — the same fold the entry point delegates to —
    /// while `apg_root` and `project` are inert for those names (no plan store).
    #[test]
    fn stamp_sha_agrees_with_every_resolver_over_content_source() {
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement.one.md", b"req"),
                ("apg/layers/domain/service.one.md", b"svc"),
                ("apg/layers/solution/component.one.md", b"cmp"),
                ("apg/layers/global/constraint.one.md", b"law"),
                ("src/tracked.rs", b"src"),
            ],
            &[
                ("apg/layers/requirements/requirement.one.md", 0o100644, &oid),
                ("apg/layers/domain/service.one.md", 0o100644, &oid),
                ("apg/layers/solution/component.one.md", 0o100644, &oid),
                ("apg/layers/global/constraint.one.md", 0o100644, &oid),
                ("src/head-only.rs", 0o100644, &oid),
            ],
        );
        let code_paths = BTreeMap::new();
        let apg_root = Path::new("apg-root");
        for name in [
            StampName::Requirements,
            StampName::Domain,
            StampName::Solution,
            StampName::Global,
        ] {
            let expected = content_sha(
                &resolve_relevant_set(name, &content).expect("the spec resolver must succeed"),
            );
            let actual = stamp_sha(name, apg_root, "proj", &content, &code_paths)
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
        for name in [StampName::Implementation, StampName::ImplementationPhase(1)] {
            let actual = stamp_sha(name, apg_root, "proj", &content, &code_paths)
                .expect("an implementation name reads no plan store");
            assert_eq!(
                actual, expected,
                "stamp_sha({name:?}) must be resolve_implementation_set's fold"
            );
        }
    }

    /// The target-sha code and durable-node fold table over the in-memory
    /// content source: a located code target folds the raw entry of every path
    /// its FQN maps to (a module's several files sorted), a durable node target
    /// folds its canonical structured node content — so a later-tier in-edge
    /// append leaves the filing sha unchanged while a body edit moves it — and
    /// an injected located Agent path is ignored for a non-Agent target.
    #[test]
    fn feedback_target_sha_code_and_durable_fold_matrix_over_content_source() {
        const CODE: &str = "src/code.rs";
        const OTHER: &str = "src/other.rs";
        const SCAN: &str = "src/scan.rs";
        const RECORDED: &str = ".opencode/agents/recorded.md";
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                (CODE, b"code v1\n"),
                (OTHER, b"other v1\n"),
                (SCAN, b"scan v1\n"),
            ],
            &[
                (CODE, 0o100644, &oid),
                (OTHER, 0o100644, &oid),
                (SCAN, 0o100644, &oid),
            ],
        );
        let code_paths: BTreeMap<String, Vec<String>> = [
            (
                "rust.apg.cmd".to_string(),
                vec![CODE.to_string(), OTHER.to_string()],
            ),
            ("rust.apg.cmd_scan".to_string(), vec![SCAN.to_string()]),
        ]
        .into_iter()
        .collect();

        let module_sha = content_sha(&entries(&[
            (CODE, &raw_entry_bytes(&content, CODE)),
            (OTHER, &raw_entry_bytes(&content, OTHER)),
        ]));
        assert_eq!(
            feedback_target_sha_over("rust.apg.cmd", &content, &code_paths, None, None, &[], None,)
                .expect("a located module target resolves"),
            module_sha,
            "a module target folds every mapped file's raw entry"
        );
        let scan_sha = content_sha(&entries(&[(SCAN, &raw_entry_bytes(&content, SCAN))]));
        assert_eq!(
            feedback_target_sha_over(
                "rust.apg.cmd_scan",
                &content,
                &code_paths,
                None,
                Some(RECORDED),
                &[],
                None,
            )
            .expect("a located code target resolves"),
            scan_sha,
            "a non-Agent target ignores an injected Agent path"
        );

        let req_path = "apg/layers/requirements/requirement/place-order.json";
        let node = node_fixture();
        let raw = serde_json::to_vec(&node).expect("the fixture node serialises");
        let content = MemoryContentSource::new(&[(req_path, raw.as_slice())], &[]);
        let node_sha = content_sha(&[ResolvedEntry {
            path: req_path.to_string(),
            bytes: node_content_bytes(&node),
        }]);
        assert_eq!(
            feedback_target_sha_over(
                "requirements.requirement.place-order",
                &content,
                &BTreeMap::new(),
                None,
                None,
                &[],
                None,
            )
            .expect("a durable node target resolves"),
            node_sha,
            "a durable node target folds its canonical structured node content"
        );

        let mut in_edge_node = node.clone();
        in_edge_node
            .in_edges
            .push(in_edge("details", "implementation.note.place-order"));
        let raw = serde_json::to_vec(&in_edge_node).expect("the fixture node serialises");
        let content = MemoryContentSource::new(&[(req_path, raw.as_slice())], &[]);
        assert_eq!(
            feedback_target_sha_over(
                "requirements.requirement.place-order",
                &content,
                &BTreeMap::new(),
                None,
                None,
                &[],
                None,
            )
            .expect("a durable node target resolves"),
            node_sha,
            "a later-tier in-edge append leaves the durable-node filing sha unchanged"
        );

        let mut body_node = node.clone();
        body_node.body = "Place orders, revised".into();
        let raw = serde_json::to_vec(&body_node).expect("the fixture node serialises");
        let content = MemoryContentSource::new(&[(req_path, raw.as_slice())], &[]);
        let body_sha = content_sha(&[ResolvedEntry {
            path: req_path.to_string(),
            bytes: node_content_bytes(&body_node),
        }]);
        assert_ne!(body_sha, node_sha, "a body edit must move the node entry");
        let actual = feedback_target_sha_over(
            "requirements.requirement.place-order",
            &content,
            &BTreeMap::new(),
            None,
            None,
            &[],
            None,
        )
        .expect("a durable node target resolves");
        assert_eq!(actual, body_sha, "a body edit moves the filing sha");
    }

    /// The target-sha Agent fold table over the in-memory content source: an
    /// `agent.<stem>` target folds the conventional `.opencode/agents/<stem>.md`
    /// definition file when no located Agent path is injected, the injected
    /// located path when the branch graph holds one, and its located code path
    /// when `code_paths` already holds the FQN (the Agent path is then ignored).
    #[test]
    fn feedback_target_sha_agent_fold_matrix_over_content_source() {
        const CONVENTIONAL: &str = ".opencode/agents/implementer.md";
        const RECORDED: &str = ".opencode/agents/implementer-recorded.md";
        const CODE: &str = "src/agent.rs";
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                (CONVENTIONAL, b"conventional\n"),
                (RECORDED, b"recorded\n"),
                (CODE, b"agent code\n"),
            ],
            &[
                (CONVENTIONAL, 0o100644, &oid),
                (RECORDED, 0o100644, &oid),
                (CODE, 0o100644, &oid),
            ],
        );
        let empty_paths = BTreeMap::new();
        let conventional = content_sha(&entries(&[(
            CONVENTIONAL,
            &raw_entry_bytes(&content, CONVENTIONAL),
        )]));
        let recorded = content_sha(&entries(&[(
            RECORDED,
            &raw_entry_bytes(&content, RECORDED),
        )]));
        assert_ne!(conventional, recorded);

        let actual = feedback_target_sha_over(
            "agent.implementer",
            &content,
            &empty_paths,
            None,
            None,
            &[],
            None,
        )
        .expect("a conventional Agent target resolves");
        assert_eq!(
            actual, conventional,
            "without a located Agent path the conventional definition file is folded"
        );

        let actual = feedback_target_sha_over(
            "agent.implementer",
            &content,
            &empty_paths,
            None,
            Some(RECORDED),
            &[],
            None,
        )
        .expect("an Agent target resolves");
        assert_eq!(
            actual, recorded,
            "the injected located Agent path is folded when the graph holds one"
        );

        let code_paths: BTreeMap<String, Vec<String>> =
            [("agent.implementer".to_string(), vec![CODE.to_string()])]
                .into_iter()
                .collect();
        let code_sha = content_sha(&entries(&[(CODE, &raw_entry_bytes(&content, CODE))]));
        let actual = feedback_target_sha_over(
            "agent.implementer",
            &content,
            &code_paths,
            None,
            Some(RECORDED),
            &[],
            None,
        )
        .expect("a code-path Agent target resolves");
        assert_eq!(
            actual, code_sha,
            "a located code path for the FQN wins over the injected Agent path"
        );
    }

    /// The target-sha plan-family fold table over an in-memory content source
    /// and injected plan-store bytes: each plan-family target folds its
    /// definition alone (task, phase or whole plan) at its zero-padded
    /// definition path; a task-title edit moves the task, its phase and the
    /// whole plan; a later phase's title edit moves the whole plan alone; a
    /// status/completion flip and a touched-code edit move nothing.
    #[test]
    fn feedback_target_sha_plan_fold_matrix_over_content_source() {
        let project = "demo";
        let plan_files = strings(&[
            "apg/.trans/plan/phase-01.jsonl",
            "apg/.trans/plan/tasks-01.jsonl",
            "apg/.trans/plan/planned.jsonl",
            "apg/.trans/plan/progress.jsonl",
        ]);
        let records = plan_fixture_records(project);
        let store = plan_store_bytes(&records);
        let content = MemoryContentSource::default();
        let code_paths = BTreeMap::new();
        let sha_of = |target: &str, store: &[u8], content: &MemoryContentSource| {
            feedback_target_sha_over(
                target,
                content,
                &code_paths,
                None,
                None,
                &plan_files,
                Some(store),
            )
            .unwrap_or_else(|e| panic!("{target} must resolve a filing sha: {e}"))
        };
        let targets = [
            ("demo/plan", "demo/plan.holistic"),
            ("demo/plan.phase-01", "demo/plan.phase-01"),
            ("demo/plan.phase-01.task-1", "demo/plan.phase-01.task-1"),
        ];
        let base: Vec<String> = targets
            .iter()
            .map(|(target, definition_path)| {
                let definition = super::super::relevant_set::feedback_plan_definition_text(
                    target, project, &records,
                )
                .expect("the plan definition projection must succeed")
                .expect("a plan-family target must project a definition");
                let expected = content_sha(&[ResolvedEntry {
                    path: (*definition_path).to_string(),
                    bytes: definition.into_bytes(),
                }]);
                let actual = sha_of(target, &store, &content);
                assert_eq!(actual, expected, "{target}");
                actual
            })
            .collect();

        // A task-1 title edit moves the task, its phase and the whole plan.
        let mut edited = records.clone();
        for record in &mut edited {
            if let Record::Task { fqn, title, .. } = record
                && fqn == "demo/plan.phase-01.task-1"
            {
                *title = "Task one, revised".to_string();
            }
        }
        let edited_store = plan_store_bytes(&edited);
        for (i, (target, _)) in targets.iter().enumerate() {
            assert_ne!(
                sha_of(target, &edited_store, &content),
                base[i],
                "a task title edit must move {target}"
            );
        }

        // A phase-2 title edit moves only the whole plan.
        let mut edited = records.clone();
        for record in &mut edited {
            if let Record::PlanPhase {
                number: 2, title, ..
            } = record
            {
                *title = "Phase two, revised".to_string();
            }
        }
        let edited_store = plan_store_bytes(&edited);
        let holistic = sha_of("demo/plan", &edited_store, &content);
        assert_ne!(holistic, base[0], "a later phase edit moves demo/plan");
        assert_eq!(
            sha_of("demo/plan.phase-01", &edited_store, &content),
            base[1],
            "a later phase edit leaves demo/plan.phase-01 unchanged"
        );
        assert_eq!(
            sha_of("demo/plan.phase-01.task-1", &edited_store, &content),
            base[2],
            "a later phase edit leaves the task's sha unchanged"
        );

        // A status and completion-latch flip move nothing.
        let mut flipped = records.clone();
        for record in &mut flipped {
            match record {
                Record::PlanPhase {
                    status, completion, ..
                } => {
                    *status = "done".to_string();
                    *completion = Some(true);
                }
                Record::Task { status, .. } => *status = "done".to_string(),
                _ => {}
            }
        }
        let flipped_store = plan_store_bytes(&flipped);
        for (i, (target, _)) in targets.iter().enumerate() {
            assert_eq!(
                sha_of(target, &flipped_store, &content),
                base[i],
                "a status/latch flip must not move {target}"
            );
        }

        // A touched-code edit moves none of the plan-family shas.
        let moved_content = MemoryContentSource::new(
            &[
                ("src/touched.rs", b"touched v2\n"),
                (
                    "apg/layers/solution/component.fixture.md",
                    b"component v2\n",
                ),
            ],
            &[],
        );
        for (i, (target, _)) in targets.iter().enumerate() {
            assert_eq!(
                sha_of(target, &store, &moved_content),
                base[i],
                "a touched-code edit must not move {target}"
            );
        }
    }

    /// The node-entry decision table over the in-memory content source: a
    /// durable node file whose path shape and declared layer/type match its
    /// parsed `layer`/`type`/`name` identity folds `node_content_bytes` — never
    /// its raw file text — while a raw `.md`, a path outside `apg/layers/`, a
    /// flat `.json`, an undeclared type or the plans layer, a name or type
    /// mismatch, an unparsable body and an absent file all yield no node entry.
    #[test]
    fn node_entry_matrix_pins_identity_matching_and_non_node_shapes() {
        let node = node_fixture();
        let rendered = serde_json::to_vec(&node).expect("the fixture node serialises");
        let matched = "apg/layers/requirements/requirement/place-order.json";
        let content = MemoryContentSource::new(
            &[
                (matched, &rendered),
                (
                    "apg/layers/requirements/requirement.capture.md",
                    b"requirement body\n",
                ),
                ("src/notes.txt", b"notes\n"),
                (
                    "apg/layers/requirements/requirement.capture.json",
                    br#"{"layer":"requirements"}"#,
                ),
                (
                    "apg/layers/requirements/requirement/renamed.json",
                    &rendered,
                ),
                (
                    "apg/layers/requirements/constraint/place-order.json",
                    &rendered,
                ),
                ("apg/layers/plans/task/place-order.json", &rendered),
                ("apg/layers/requirements/bogus/place-order.json", &rendered),
                (
                    "apg/layers/requirements/requirement/broken.json",
                    b"not json",
                ),
            ],
            &[],
        );

        let entry = content
            .node_entry(matched)
            .expect("an identity-matching node file yields a node entry");
        assert_eq!(
            entry.path, matched,
            "the entry keeps the repo-relative path"
        );
        assert_eq!(
            entry.bytes,
            node_content_bytes(&node),
            "the entry folds the canonical structured bytes of the parsed node"
        );
        assert_ne!(
            entry.bytes, rendered,
            "the entry is structured bytes, never the raw file text"
        );
        assert_eq!(
            node_entry_for_path(matched, &content).map(|entry| entry.bytes),
            Some(node_content_bytes(&node)),
            "node_entry_for_path delegates to ContentSource::node_entry"
        );
        for path in [
            "apg/layers/requirements/requirement.capture.md",
            "src/notes.txt",
            "apg/layers/requirements/requirement.capture.json",
            "apg/layers/requirements/requirement/renamed.json",
            "apg/layers/requirements/constraint/place-order.json",
            "apg/layers/plans/task/place-order.json",
            "apg/layers/requirements/bogus/place-order.json",
            "apg/layers/requirements/requirement/broken.json",
            "apg/layers/requirements/requirement/absent.json",
        ] {
            assert!(
                content.node_entry(path).is_none(),
                "`{path}` must yield no node entry"
            );
        }
    }

    /// The durable-node fold decision table over the in-memory content source:
    /// a node file folds its canonical structured bytes through
    /// `ContentSource::node_entry` / `node_entry_for_path`, `entry_for_path`
    /// takes the node entry, and every resolver (spec, plan, implementation)
    /// folds the same structured entry. Appending a later-tier in-edge into the
    /// predecessor node leaves its entry and the Requirements sha unchanged
    /// while moving the later tier's own shas; an out-edge property change, a
    /// body edit and a deletion move the predecessor sha and every resolver
    /// folds the new entry.
    #[test]
    fn durable_node_fold_matrix_folds_node_content_across_the_resolvers() {
        const REQ_PATH: &str = "apg/layers/requirements/requirement/place-order.json";
        const SVC_PATH: &str = "apg/layers/domain/service/order-service.json";
        let oid = "a".repeat(40);
        let mut req = node("requirements", "requirement", "place-order");
        req.body = "place an order".into();
        req.properties.insert("short".into(), "PO".into());
        req.out
            .push(out_edge("contains", "requirements.requirement.refund"));
        let mut svc = node("domain", "service", "order-service");
        svc.body = "take orders".into();

        let source = |req: &NodeFile, svc: &NodeFile| {
            let req_raw = serde_json::to_vec(req).expect("the node serialises");
            let svc_raw = serde_json::to_vec(svc).expect("the node serialises");
            let work: [(&str, &[u8]); 2] = [
                (REQ_PATH, req_raw.as_slice()),
                (SVC_PATH, svc_raw.as_slice()),
            ];
            let head: [(&str, u32, &str); 2] = [
                (REQ_PATH, 0o100644, oid.as_str()),
                (SVC_PATH, 0o100644, oid.as_str()),
            ];
            MemoryContentSource::new(&work, &head)
        };

        let content = source(&req, &svc);
        let base_node_entry = node_content_bytes(&req);
        let base_spec = spec_shas(&content);
        let base_req = base_spec[0].clone();
        let base_dom = base_spec[1].clone();
        let base_sol = base_spec[2].clone();
        let base_plan_entries = resolve_plan_relevant_set(
            StampName::PlanSkeleton,
            "proj",
            &content,
            &[],
            &BTreeMap::new(),
        )
        .expect("the plan resolver must succeed");
        let base_plan = content_sha(&base_plan_entries);
        let base_plan_svc = entry_bytes(&base_plan_entries, SVC_PATH);
        let base_impl_entries =
            resolve_implementation_set(&content).expect("the implementation resolver must succeed");
        let base_impl = content_sha(&base_impl_entries);
        let base_impl_svc = entry_bytes(&base_impl_entries, SVC_PATH);

        let entry = content
            .node_entry(REQ_PATH)
            .expect("an identity-matching node file yields a node entry");
        assert_eq!(
            entry.path, REQ_PATH,
            "the entry keeps the repo-relative path"
        );
        assert_eq!(
            entry.bytes, base_node_entry,
            "the node entry folds the canonical structured bytes"
        );
        assert_eq!(
            node_entry_for_path(REQ_PATH, &content).map(|entry| entry.bytes),
            Some(base_node_entry.clone()),
            "node_entry_for_path delegates to the content source"
        );
        assert_eq!(
            entry_for_path(REQ_PATH, &content)
                .expect("entry_for_path succeeds")
                .bytes,
            base_node_entry,
            "entry_for_path folds the structured node entry"
        );
        let requirements = resolve_relevant_set(StampName::Requirements, &content)
            .expect("the spec resolver must succeed");
        for entries in [&requirements, &base_plan_entries, &base_impl_entries] {
            assert_eq!(
                entry_bytes(entries, REQ_PATH),
                base_node_entry,
                "every resolver folds the same structured node entry"
            );
        }

        // Append a later-tier (domain) out-edge into the predecessor node: the
        // service's out half and the requirement's matching in half.
        let mut svc_edge = svc.clone();
        svc_edge.out.push(out_edge(
            "driven-by",
            "requirements.requirement.place-order",
        ));
        let mut req_edge = req.clone();
        req_edge
            .in_edges
            .push(in_edge("driven-by", "domain.service.order-service"));
        let content = source(&req_edge, &svc_edge);
        let spec = spec_shas(&content);
        assert_eq!(
            spec[0], base_req,
            "a later-tier in-edge append leaves the Requirements sha unchanged"
        );
        assert_ne!(
            spec[1], base_dom,
            "the later tier's own out-edge change moves the Domain sha"
        );
        assert_ne!(
            spec[2], base_sol,
            "the later tier's own out-edge change moves the Solution sha"
        );
        let entry = node_entry_for_path(REQ_PATH, &content)
            .expect("the durable node file still yields a node entry");
        assert_eq!(
            entry.bytes, base_node_entry,
            "the in-half append leaves the structured node entry unchanged"
        );
        assert_eq!(
            entry_for_path(REQ_PATH, &content)
                .expect("entry_for_path succeeds")
                .bytes,
            base_node_entry,
            "entry_for_path still folds the unchanged structured node entry"
        );
        let plan_entries = resolve_plan_relevant_set(
            StampName::PlanSkeleton,
            "proj",
            &content,
            &[],
            &BTreeMap::new(),
        )
        .expect("the plan resolver must succeed");
        let impl_entries =
            resolve_implementation_set(&content).expect("the implementation resolver must succeed");
        assert_eq!(
            entry_bytes(&plan_entries, REQ_PATH),
            base_node_entry,
            "resolve_plan_relevant_set keeps folding the same structured node entry"
        );
        assert_eq!(
            entry_bytes(&impl_entries, REQ_PATH),
            base_node_entry,
            "resolve_implementation_set keeps folding the same structured node entry"
        );
        assert_ne!(
            entry_bytes(&plan_entries, SVC_PATH),
            base_plan_svc,
            "the plan resolver sees the later-tier node's out-edge change"
        );
        assert_ne!(
            entry_bytes(&impl_entries, SVC_PATH),
            base_impl_svc,
            "the implementation resolver sees the later-tier node's out-edge change"
        );
        assert_ne!(
            content_sha(&plan_entries),
            base_plan,
            "the plan sha moves for the later-tier node's own out-edge change"
        );
        assert_ne!(
            content_sha(&impl_entries),
            base_impl,
            "the implementation sha moves for the later-tier node's own out-edge change"
        );

        // An out-edge property change on the predecessor node moves its sha,
        // and every resolver folds the new structured node entry.
        let mut req_prop = req_edge.clone();
        req_prop.out[0]
            .properties
            .insert("flavor".into(), "primary".into());
        let content = source(&req_prop, &svc_edge);
        let spec = spec_shas(&content);
        assert_ne!(
            spec[0], base_req,
            "an out-edge property change moves the Requirements sha"
        );
        let node_entry = node_entry_for_path(REQ_PATH, &content)
            .expect("the durable node file still yields a node entry");
        assert_ne!(
            node_entry.bytes, base_node_entry,
            "an out-edge property change changes the structured node entry"
        );
        assert_eq!(
            entry_for_path(REQ_PATH, &content)
                .expect("entry_for_path succeeds")
                .bytes,
            node_entry.bytes,
            "entry_for_path folds the changed structured node entry"
        );
        for entries in [
            resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed"),
            resolve_implementation_set(&content).expect("the implementation resolver must succeed"),
        ] {
            assert_eq!(
                entry_bytes(&entries, REQ_PATH),
                node_entry.bytes,
                "resolvers fold the changed structured node entry"
            );
        }
        let last_req = spec[0].clone();
        let last_entry = node_entry.bytes;

        // A body edit moves the predecessor sha and every resolver folds the
        // new structured node entry.
        let mut req_body = req_prop.clone();
        req_body.body = "place an order, revised".into();
        let content = source(&req_body, &svc_edge);
        let spec = spec_shas(&content);
        assert_ne!(spec[0], last_req, "a body edit moves the Requirements sha");
        let node_entry = node_entry_for_path(REQ_PATH, &content)
            .expect("the durable node file still yields a node entry");
        assert_ne!(
            node_entry.bytes, last_entry,
            "a body edit changes the structured node entry"
        );
        assert_eq!(
            entry_for_path(REQ_PATH, &content)
                .expect("entry_for_path succeeds")
                .bytes,
            node_entry.bytes,
            "entry_for_path folds the body-edited structured node entry"
        );
        for entries in [
            resolve_plan_relevant_set(
                StampName::PlanSkeleton,
                "proj",
                &content,
                &[],
                &BTreeMap::new(),
            )
            .expect("the plan resolver must succeed"),
            resolve_implementation_set(&content).expect("the implementation resolver must succeed"),
        ] {
            assert_eq!(
                entry_bytes(&entries, REQ_PATH),
                node_entry.bytes,
                "resolvers fold the body-edited structured node entry"
            );
        }
        let last_req = spec[0].clone();
        let last_entry = node_entry.bytes;

        // Deleting the predecessor node file moves its sha: the node entry is
        // gone and the raw deletion encoding stands in every resolver's set.
        let svc_raw = serde_json::to_vec(&svc_edge).expect("the node serialises");
        let head: [(&str, u32, &str); 2] = [
            (REQ_PATH, 0o100644, oid.as_str()),
            (SVC_PATH, 0o100644, oid.as_str()),
        ];
        let content = MemoryContentSource::new(&[(SVC_PATH, svc_raw.as_slice())], &head);
        assert!(
            node_entry_for_path(REQ_PATH, &content).is_none(),
            "a deleted node file yields no node entry"
        );
        let deletion_entry = entry_for_path(REQ_PATH, &content).expect("entry_for_path succeeds");
        assert_ne!(
            deletion_entry.bytes, last_entry,
            "a deletion entry stays distinct from the present node entry"
        );
        assert_eq!(
            deletion_entry.bytes,
            raw_entry_bytes(&content, REQ_PATH),
            "a deleted node keeps the raw deletion encoding"
        );
        let spec = spec_shas(&content);
        assert_ne!(spec[0], last_req, "a deletion moves the Requirements sha");
        let plan_entries = resolve_plan_relevant_set(
            StampName::PlanSkeleton,
            "proj",
            &content,
            &[],
            &BTreeMap::new(),
        )
        .expect("the plan resolver must succeed");
        let impl_entries =
            resolve_implementation_set(&content).expect("the implementation resolver must succeed");
        assert_eq!(
            entry_bytes(&plan_entries, REQ_PATH),
            deletion_entry.bytes,
            "resolve_plan_relevant_set folds the deletion entry"
        );
        assert_eq!(
            entry_bytes(&impl_entries, REQ_PATH),
            deletion_entry.bytes,
            "resolve_implementation_set folds the deletion entry"
        );
    }

    /// The `entry_for_path` raw encoding decision table over the in-memory
    /// content source: a raw path keeps the documented head-then-work encoding
    /// (`0x00` absent / `0x01` head + mode + oid length + oid, then work `0x00`
    /// absent / `0x01` empty / `0x02` length + bytes), so a deletion, an empty
    /// file and a truly absent path stay distinct from each other and from
    /// present bytes, a raw edit moves the entry and the Requirements sha, and
    /// every resolver folds the same raw bytes.
    #[test]
    fn entry_encoding_matrix_pins_raw_head_work_and_distinct_absence() {
        const RAW_LAYER: &str = "apg/layers/requirements/requirement.capture.md";
        const RAW_OUTSIDE: &str = "src/notes.txt";
        let oid = "a".repeat(40);
        let head: [(&str, u32, &str); 2] = [
            (RAW_LAYER, 0o100644, oid.as_str()),
            (RAW_OUTSIDE, 0o100644, oid.as_str()),
        ];
        let content = MemoryContentSource::new(
            &[
                (RAW_LAYER, b"requirement body\n"),
                (RAW_OUTSIDE, b"notes\n"),
            ],
            &head,
        );
        for raw in [RAW_LAYER, RAW_OUTSIDE] {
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
        let raw_bytes = raw_entry_bytes(&content, RAW_LAYER);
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
        let implementation =
            resolve_implementation_set(&content).expect("the implementation resolver must succeed");
        for entries in [&requirements, &plan, &implementation] {
            assert_eq!(
                entry_bytes(entries, RAW_LAYER),
                raw_bytes,
                "every resolver folds the raw layer path with the raw encoding"
            );
        }
        assert_eq!(
            entry_bytes(&implementation, RAW_OUTSIDE),
            raw_entry_bytes(&content, RAW_OUTSIDE),
            "the implementation resolver folds a raw non-layer path with the raw encoding"
        );
        let base_req = content_sha(&requirements);

        let edited = MemoryContentSource::new(
            &[
                (RAW_LAYER, b"requirement body, revised\n"),
                (RAW_OUTSIDE, b"notes\n"),
            ],
            &head,
        );
        let requirements = resolve_relevant_set(StampName::Requirements, &edited)
            .expect("the spec resolver must succeed");
        let edited_sha = content_sha(&requirements);
        assert_ne!(
            edited_sha, base_req,
            "a raw layer edit moves the Requirements sha"
        );
        let edited_raw = raw_entry_bytes(&edited, RAW_LAYER);
        assert_ne!(
            edited_raw, raw_bytes,
            "the raw layer edit changes the raw entry bytes"
        );
        let plan = resolve_plan_relevant_set(
            StampName::PlanSkeleton,
            "proj",
            &edited,
            &[],
            &BTreeMap::new(),
        )
        .expect("the plan resolver must succeed");
        let implementation =
            resolve_implementation_set(&edited).expect("the implementation resolver must succeed");
        for entries in [&requirements, &plan, &implementation] {
            assert_eq!(
                entry_bytes(entries, RAW_LAYER),
                edited_raw,
                "every resolver folds the edited raw path with the raw encoding"
            );
        }

        // The four presence shapes stay distinct: present raw bytes, a
        // deletion (head present, work absent), an empty file (work present
        // empty) and a truly absent path (both absent).
        let deletion = MemoryContentSource::new(&[], &head);
        let deletion_entry =
            entry_for_path(RAW_LAYER, &deletion).expect("entry_for_path succeeds for a deletion");
        assert_eq!(
            deletion_entry.bytes,
            raw_entry_bytes(&deletion, RAW_LAYER),
            "a deletion keeps the head half and the absent work tag"
        );
        let empty = MemoryContentSource::new(&[("src/empty.rs", b"")], &head);
        let empty_entry = entry_for_path("src/empty.rs", &empty)
            .expect("entry_for_path succeeds for an empty file");
        assert_eq!(
            empty_entry.bytes,
            raw_entry_bytes(&empty, "src/empty.rs"),
            "an empty file carries the empty work tag"
        );
        let absent = MemoryContentSource::new(&[], &[]);
        let absent_entry = entry_for_path("src/absent.rs", &absent)
            .expect("entry_for_path succeeds for an absent path");
        assert_eq!(
            absent_entry.bytes,
            raw_entry_bytes(&absent, "src/absent.rs"),
            "a truly absent path carries the absent head and work tags"
        );
        let distinct = [
            ("present", raw_bytes.as_slice()),
            ("deletion", deletion_entry.bytes.as_slice()),
            ("empty file", empty_entry.bytes.as_slice()),
            ("absent", absent_entry.bytes.as_slice()),
        ];
        for (i, (left_label, left)) in distinct.iter().enumerate() {
            for (right_label, right) in &distinct[i + 1..] {
                assert_ne!(
                    left, right,
                    "{left_label} and {right_label} entries must stay distinct"
                );
            }
        }
    }

    /// The `plan_phase_arm_refusal` decision table over in-memory records, an
    /// injected `StampLog` and `MemoryContentSource`: a missing then a stale
    /// `review:plan-skeleton` refuse naming it before the taskless-phase rung;
    /// a current skeleton admits a phase holding a member task; a phase record
    /// declaring no task and an absent phase record refuse identically.
    #[test]
    fn plan_phase_arm_refusal_table() {
        let project = "demo";
        let name = "review:plan-phase-1";
        let content = MemoryContentSource::default();
        let code_paths = BTreeMap::new();
        let with_task = vec![
            phase(project, 1, "pending"),
            contains(project, 1, 1),
            task(project, 1, 1, "pending"),
        ];
        let skeleton_sha = |records: &[Record]| {
            stamp_sha_with_records(
                StampName::PlanSkeleton,
                project,
                &content,
                records,
                &code_paths,
            )
            .expect("the records-injected plan sha must resolve")
        };

        let missing = crate::stamp_cmd::plan_phase_arm_refusal(
            project,
            name,
            1,
            &with_task,
            &stamp_log(&[]),
            &content,
            &code_paths,
        )
        .expect_err("a missing review:plan-skeleton must refuse");
        let missing = missing.to_string();
        assert!(
            missing.contains("missing: review:plan-skeleton"),
            "the skeleton gate runs first: {missing}"
        );
        assert!(
            !missing.contains("declares no task"),
            "the taskless rung is not reached before a current skeleton: {missing}"
        );

        let stale = crate::stamp_cmd::plan_phase_arm_refusal(
            project,
            name,
            1,
            &with_task,
            &stamp_log(&[("review:plan-skeleton", "stale-sha")]),
            &content,
            &code_paths,
        )
        .expect_err("a stale review:plan-skeleton must refuse");
        let stale = stale.to_string();
        assert!(
            stale.contains(
                "stale (the content changed since the stamp was issued): review:plan-skeleton"
            ),
            "{stale}"
        );
        assert!(!stale.contains("declares no task"), "{stale}");

        let current_sha = skeleton_sha(&with_task);
        crate::stamp_cmd::plan_phase_arm_refusal(
            project,
            name,
            1,
            &with_task,
            &stamp_log(&[("review:plan-skeleton", current_sha.as_str())]),
            &content,
            &code_paths,
        )
        .expect("a current skeleton with a member task admits");

        let taskless = vec![phase(project, 1, "pending")];
        let taskless_sha = skeleton_sha(&taskless);
        let error = crate::stamp_cmd::plan_phase_arm_refusal(
            project,
            name,
            1,
            &taskless,
            &stamp_log(&[("review:plan-skeleton", taskless_sha.as_str())]),
            &content,
            &code_paths,
        )
        .expect_err("a phase declaring no task must refuse");
        assert!(
            error
                .to_string()
                .contains("reviews plan phase 1, which declares no task"),
            "{error}"
        );

        let absent = vec![
            phase(project, 2, "pending"),
            contains(project, 2, 1),
            task(project, 2, 1, "pending"),
        ];
        let absent_sha = skeleton_sha(&absent);
        let error = crate::stamp_cmd::plan_phase_arm_refusal(
            project,
            name,
            1,
            &absent,
            &stamp_log(&[("review:plan-skeleton", absent_sha.as_str())]),
            &content,
            &code_paths,
        )
        .expect_err("an absent phase record declares no task and must refuse");
        assert!(
            error
                .to_string()
                .contains("reviews plan phase 1, which declares no task"),
            "{error}"
        );
    }

    /// The `holistic_arm_refusal` decision table over in-memory records and an
    /// injected log: the walk ascends by phase number and names the first
    /// unlatched phase without a current review; a latched phase is passed
    /// over; a derived-terminal-but-unlatched phase is still gated; every
    /// unlatched phase current (and no phases) admits.
    #[test]
    fn holistic_arm_refusal_table() {
        let project = "demo";
        let content = MemoryContentSource::default();
        let code_paths = BTreeMap::new();
        let sha = |stamp: StampName, records: &[Record]| {
            stamp_sha_with_records(stamp, project, &content, records, &code_paths)
                .expect("the records-injected plan sha must resolve")
        };

        let unlatched = vec![phase(project, 1, "pending"), phase(project, 2, "pending")];
        let p1 = sha(StampName::PlanPhase(1), &unlatched);
        let p2 = sha(StampName::PlanPhase(2), &unlatched);

        let error = crate::stamp_cmd::holistic_arm_refusal(
            project,
            &unlatched,
            &stamp_log(&[("review:plan-phase-1", p1.as_str())]),
            &content,
            &code_paths,
        )
        .expect_err("phase 2 lacks a current review");
        let error = error.to_string();
        assert!(error.contains("review:plan-phase-2"), "{error}");
        assert!(
            !error.contains("review:plan-phase-1"),
            "phase 1 is current and is not named: {error}"
        );

        let error = crate::stamp_cmd::holistic_arm_refusal(
            project,
            &unlatched,
            &stamp_log(&[("review:plan-phase-2", p2.as_str())]),
            &content,
            &code_paths,
        )
        .expect_err("phase 1 lacks a current review");
        let error = error.to_string();
        assert!(
            error.contains("missing: review:plan-phase-1"),
            "the walk starts at the lowest phase: {error}"
        );
        assert!(
            !error.contains("review:plan-phase-2"),
            "the walk stops at the first offender: {error}"
        );

        let mut latched_first = latched_complete_phase(project, 1, 1);
        latched_first.push(phase(project, 2, "pending"));
        let latched_p2 = sha(StampName::PlanPhase(2), &latched_first);
        crate::stamp_cmd::holistic_arm_refusal(
            project,
            &latched_first,
            &stamp_log(&[("review:plan-phase-2", latched_p2.as_str())]),
            &content,
            &code_paths,
        )
        .expect("a latched phase is passed over");

        let mut derived_first = derived_complete_phase(project, 1, 1);
        derived_first.extend(latched_complete_phase(project, 2, 1));
        let error = crate::stamp_cmd::holistic_arm_refusal(
            project,
            &derived_first,
            &stamp_log(&[]),
            &content,
            &code_paths,
        )
        .expect_err("a derived-terminal-but-unlatched phase is still gated");
        let error = error.to_string();
        assert!(error.contains("missing: review:plan-phase-1"), "{error}");
        assert!(!error.contains("review:plan-phase-2"), "{error}");
        let derived_p1 = sha(StampName::PlanPhase(1), &derived_first);
        crate::stamp_cmd::holistic_arm_refusal(
            project,
            &derived_first,
            &stamp_log(&[("review:plan-phase-1", derived_p1.as_str())]),
            &content,
            &code_paths,
        )
        .expect(
            "the unlatched phase with a current review admits while the latched phase is skipped",
        );

        crate::stamp_cmd::holistic_arm_refusal(
            project,
            &unlatched,
            &stamp_log(&[
                ("review:plan-phase-1", p1.as_str()),
                ("review:plan-phase-2", p2.as_str()),
            ]),
            &content,
            &code_paths,
        )
        .expect("every unlatched phase current admits");

        crate::stamp_cmd::holistic_arm_refusal(
            project,
            &[],
            &stamp_log(&[]),
            &content,
            &code_paths,
        )
        .expect("no phases admits");
    }

    /// The `implementation_phase_arm_refusal` decision table over in-memory
    /// records: an empty member set (empty records, a taskless phase and an
    /// absent phase) refuses naming the phase; members walk in lexicographic
    /// FQN order so `task-10` precedes `task-2`; each non-terminal status is
    /// named as folded through `task_status_or_planned`; a done/cancelled
    /// member set admits.
    #[test]
    fn implementation_phase_arm_refusal_table() {
        let project = "demo";
        let name = "review:implementation-phase-1";

        let empty = crate::stamp_cmd::implementation_phase_arm_refusal(project, name, 1, &[])
            .expect_err("empty records declare no task");
        assert!(
            empty
                .to_string()
                .contains("reviews implementation phase 1, which declares no task"),
            "{empty}"
        );

        let taskless = [phase(project, 1, "pending")];
        let error = crate::stamp_cmd::implementation_phase_arm_refusal(project, name, 1, &taskless)
            .expect_err("a phase declaring no task must refuse");
        assert!(
            error
                .to_string()
                .contains("reviews implementation phase 1, which declares no task"),
            "{error}"
        );

        let absent = [
            phase(project, 2, "pending"),
            contains(project, 2, 1),
            task(project, 2, 1, "done"),
        ];
        let error = crate::stamp_cmd::implementation_phase_arm_refusal(project, name, 1, &absent)
            .expect_err("an absent phase declares no task");
        assert!(
            error
                .to_string()
                .contains("reviews implementation phase 1, which declares no task"),
            "{error}"
        );

        let lexicographic = [
            phase(project, 1, "pending"),
            contains(project, 1, 1),
            task(project, 1, 1, "done"),
            contains(project, 1, 10),
            task(project, 1, 10, "pending"),
            contains(project, 1, 2),
            task(project, 1, 2, "done"),
        ];
        let error =
            crate::stamp_cmd::implementation_phase_arm_refusal(project, name, 1, &lexicographic)
                .expect_err("the pending task-10 is the first non-terminal member");
        let error = error.to_string();
        assert!(
            error.contains("`demo/plan.phase-01.task-10` is `planned`"),
            "task-10 is folded to planned and named: {error}"
        );
        assert!(
            !error.contains("task-2"),
            "task-2 sorts after task-10 and is never reached: {error}"
        );

        for (stored, folded) in [
            ("started", "started"),
            ("pending", "planned"),
            ("", "planned"),
        ] {
            let records = [
                phase(project, 1, "pending"),
                contains(project, 1, 1),
                task(project, 1, 1, stored),
            ];
            let error =
                crate::stamp_cmd::implementation_phase_arm_refusal(project, name, 1, &records)
                    .expect_err("a non-terminal member must refuse");
            let error = error.to_string();
            assert!(
                error.contains(&format!("`demo/plan.phase-01.task-1` is `{folded}`")),
                "stored `{stored}` folds to `{folded}`: {error}"
            );
        }

        let terminal = [
            phase(project, 1, "pending"),
            contains(project, 1, 1),
            task(project, 1, 1, "done"),
            contains(project, 1, 2),
            task(project, 1, 2, "cancelled"),
        ];
        crate::stamp_cmd::implementation_phase_arm_refusal(project, name, 1, &terminal)
            .expect("a done/cancelled member set admits");
    }

    /// The `phase_pre_start_arm_refusal` decision table over in-memory records
    /// and an injected log: phase 1 has no predecessor phase; an absent or
    /// derived-terminal-but-unlatched phase n-1 refuses identically; a stored
    /// latch on phase n-1 gates on `review:plan-phase-<n>` missing then stale
    /// before `review:plan-holistic`, each rung short-circuiting; both current
    /// admits.
    #[test]
    fn phase_pre_start_arm_refusal_table() {
        let project = "demo";
        let name = "review:phase-pre-start-3";
        let content = MemoryContentSource::default();
        let code_paths = BTreeMap::new();
        let sha = |stamp: StampName, records: &[Record]| {
            stamp_sha_with_records(stamp, project, &content, records, &code_paths)
                .expect("the records-injected plan sha must resolve")
        };

        for number in [0u32, 1] {
            let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
                project,
                &format!("review:phase-pre-start-{number}"),
                number,
                &latched_complete_phase(project, 1, 1),
                &stamp_log(&[]),
                &content,
                &code_paths,
            )
            .expect_err("phase 1 has no predecessor phase");
            assert!(
                error.to_string().contains("has no predecessor phase"),
                "{error}"
            );
        }

        let no_phase_2 = latched_complete_phase(project, 1, 1);
        let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &no_phase_2,
            &stamp_log(&[]),
            &content,
            &code_paths,
        )
        .expect_err("an absent phase 2 has no stored latch");
        assert!(
            error
                .to_string()
                .contains("no completed phase 2 carrying its stored completion latch"),
            "{error}"
        );

        let derived_phase_2 = derived_complete_phase(project, 2, 1);
        let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &derived_phase_2,
            &stamp_log(&[]),
            &content,
            &code_paths,
        )
        .expect_err("a derived-terminal-but-unlatched phase 2 refuses identically");
        assert!(
            error
                .to_string()
                .contains("no completed phase 2 carrying its stored completion latch"),
            "{error}"
        );

        let records = latched_complete_phase(project, 2, 1);
        let phase3 = sha(StampName::PlanPhase(3), &records);
        let holistic = sha(StampName::PlanHolistic, &records);

        let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &records,
            &stamp_log(&[]),
            &content,
            &code_paths,
        )
        .expect_err("the phase 3 review is missing");
        let error = error.to_string();
        assert!(error.contains("missing: review:plan-phase-3"), "{error}");
        assert!(
            !error.contains("review:plan-holistic"),
            "the first rung short-circuits before the holistic rung: {error}"
        );

        let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &records,
            &stamp_log(&[("review:plan-phase-3", "stale-sha")]),
            &content,
            &code_paths,
        )
        .expect_err("a stale phase 3 review refuses");
        let error = error.to_string();
        assert!(
            error.contains(
                "stale (the content changed since the stamp was issued): review:plan-phase-3"
            ),
            "{error}"
        );
        assert!(
            !error.contains("review:plan-holistic"),
            "the first rung short-circuits before the holistic rung: {error}"
        );

        let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &records,
            &stamp_log(&[("review:plan-phase-3", phase3.as_str())]),
            &content,
            &code_paths,
        )
        .expect_err("the holistic review is missing");
        let error = error.to_string();
        assert!(error.contains("missing: review:plan-holistic"), "{error}");
        assert!(
            !error.contains("review:plan-phase-3"),
            "the phase-3 rung passed and is not named: {error}"
        );

        let error = crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &records,
            &stamp_log(&[
                ("review:plan-phase-3", phase3.as_str()),
                ("review:plan-holistic", "stale-sha"),
            ]),
            &content,
            &code_paths,
        )
        .expect_err("a stale holistic review refuses");
        let error = error.to_string();
        assert!(
            error.contains(
                "stale (the content changed since the stamp was issued): review:plan-holistic"
            ),
            "{error}"
        );
        assert!(!error.contains("review:plan-phase-3"), "{error}");

        crate::stamp_cmd::phase_pre_start_arm_refusal(
            project,
            name,
            3,
            &records,
            &stamp_log(&[
                ("review:plan-phase-3", phase3.as_str()),
                ("review:plan-holistic", holistic.as_str()),
            ]),
            &content,
            &code_paths,
        )
        .expect("both current rungs admit");
    }

    /// The `stamp_sha_with_records` agreement table over the in-memory content
    /// source and injected plan records: for the four plan names it equals
    /// `resolve_plan_relevant_set` + `content_sha` and the existing `plan_shas`
    /// helper over the same records, and for the tier and implementation names
    /// it equals the tier/implementation sha with no plan store present.
    #[test]
    fn stamp_sha_with_records_equals_resolvers_and_plan_shas() {
        let project = "proj";
        let glob = "apg/layers/global/constraint.fixture.md";
        let sol = "apg/layers/solution/component.fixture.md";
        let log = "apg/logs/changeset.log";
        let oid = "a".repeat(40);
        let base: [(&str, &[u8]); 6] = [
            ("src/touched.rs", b"touched v1\n"),
            ("src/source.rs", b"source v1\n"),
            ("src/landing.rs", b"landing v1\n"),
            (log, b"change-set log v1\n"),
            (glob, b"law v1\n"),
            (sol, b"component v1\n"),
        ];
        let work: Vec<(&str, &[u8])> = base.to_vec();
        let head: Vec<(&str, u32, &str)> = base
            .iter()
            .map(|(path, _)| (*path, 0o100644, oid.as_str()))
            .collect();
        let content = MemoryContentSource::new(&work, &head);
        let records = plan_fixture_records(project);
        let code_paths = BTreeMap::new();

        let expected = plan_shas(&content, project, &records);
        for (name, expected) in [
            StampName::PlanSkeleton,
            StampName::PlanPhase(1),
            StampName::PlanPhase(2),
            StampName::PlanHolistic,
        ]
        .into_iter()
        .zip(expected)
        {
            let actual = stamp_sha_with_records(name, project, &content, &records, &code_paths)
                .unwrap_or_else(|e| panic!("stamp_sha_with_records({name:?}): {e}"));
            assert_eq!(actual, expected, "stamp_sha_with_records({name:?})");
            let resolved = content_sha(
                &resolve_plan_relevant_set(name, project, &content, &records, &code_paths)
                    .expect("the plan resolver must succeed"),
            );
            assert_eq!(actual, resolved, "resolve_plan_relevant_set({name:?})");
        }

        let layers = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement.one.md", b"req"),
                ("apg/layers/domain/service.one.md", b"svc"),
                ("apg/layers/solution/component.one.md", b"cmp"),
                ("apg/layers/global/constraint.one.md", b"law"),
                ("src/tracked.rs", b"src"),
            ],
            &[
                ("apg/layers/requirements/requirement.one.md", 0o100644, &oid),
                ("apg/layers/domain/service.one.md", 0o100644, &oid),
                ("apg/layers/solution/component.one.md", 0o100644, &oid),
                ("apg/layers/global/constraint.one.md", 0o100644, &oid),
                ("src/head-only.rs", 0o100644, &oid),
            ],
        );
        for name in [
            StampName::Requirements,
            StampName::Domain,
            StampName::Solution,
            StampName::Global,
            StampName::Implementation,
            StampName::ImplementationPhase(1),
        ] {
            let actual = stamp_sha_with_records(name, project, &layers, &records, &code_paths)
                .unwrap_or_else(|e| panic!("stamp_sha_with_records({name:?}): {e}"));
            assert_eq!(
                actual,
                stamp_sha_of(name, &layers),
                "stamp_sha_with_records({name:?}) must agree with stamp_sha"
            );
        }
    }

    /// The `require_predecessor_with_log_records` decision table over injected
    /// records and an injected log: a stale plan-name stamp refuses with the
    /// same wording as the `require_predecessor_with_log` sibling (compared
    /// over the same template with the name substituted), a current one
    /// admits, a missing one is named missing, and an empty required set
    /// accepts without reading.
    #[test]
    fn require_predecessor_with_log_records_matches_sibling_wording() {
        let project = "demo";
        let oid = "a".repeat(40);
        let content = MemoryContentSource::new(
            &[
                ("apg/layers/requirements/requirement.one.md", b"req"),
                ("src/tracked.rs", b"src"),
            ],
            &[
                ("apg/layers/requirements/requirement.one.md", 0o100644, &oid),
                ("src/tracked.rs", 0o100644, &oid),
            ],
        );
        let records = plan_fixture_records(project);
        let code_paths = BTreeMap::new();
        let skeleton = stamp_sha_with_records(
            StampName::PlanSkeleton,
            project,
            &content,
            &records,
            &code_paths,
        )
        .expect("the records-injected plan sha must resolve");

        let stale = require_predecessor_with_log_records(
            project,
            &[StampName::PlanSkeleton],
            &stamp_log(&[("review:plan-skeleton", "stale-sha")]),
            &content,
            &code_paths,
            &records,
        )
        .expect_err("a stale plan-name stamp must refuse");
        let stale = stale.to_string();
        for expected in [
            "refused: the predecessor stamp evidence is incomplete",
            "stale (the content changed since the stamp was issued): review:plan-skeleton",
            "apg plan stamp demo <name>",
        ] {
            assert!(stale.contains(expected), "{stale}");
        }
        let sibling = require_predecessor_with_log(
            Path::new("apg-root"),
            project,
            &[StampName::Requirements],
            &stamp_log(&[("review:requirements", "stale-sha")]),
            &content,
            &code_paths,
        )
        .expect_err("the sibling refuses a stale tier stamp");
        assert_eq!(
            stale,
            sibling
                .to_string()
                .replace("review:requirements", "review:plan-skeleton"),
            "the records-aware gate keeps the sibling's refusal wording"
        );

        require_predecessor_with_log_records(
            project,
            &[StampName::PlanSkeleton],
            &stamp_log(&[("review:plan-skeleton", skeleton.as_str())]),
            &content,
            &code_paths,
            &records,
        )
        .expect("a current plan-name stamp admits");

        let missing = require_predecessor_with_log_records(
            project,
            &[StampName::PlanSkeleton],
            &stamp_log(&[]),
            &content,
            &code_paths,
            &records,
        )
        .expect_err("an empty log names the predecessor missing");
        assert!(
            missing
                .to_string()
                .contains("missing: review:plan-skeleton"),
            "{missing}"
        );

        let missing = require_predecessor_with_log_records(
            project,
            &[StampName::PlanSkeleton],
            &stamp_log(&[("review:requirements", "abc")]),
            &content,
            &code_paths,
            &records,
        )
        .expect_err("a log without the predecessor event names it missing");
        assert!(
            missing
                .to_string()
                .contains("missing: review:plan-skeleton"),
            "{missing}"
        );

        require_predecessor_with_log_records(
            project,
            &[],
            &stamp_log(&[]),
            &content,
            &code_paths,
            &records,
        )
        .expect("an empty required set accepts without reading");
    }

    /// The PhasePreStart/PlanPhase fold equivalence table over the in-memory
    /// content source and injected plan records: for every phase both names
    /// resolve the same paths — the zero-padded definition entry plus the
    /// phase's touched files — and fold the same records-injected sha through
    /// `stamp_sha_with_records` (equivalently `resolve_plan_relevant_set` +
    /// `content_sha`, and the `plan_shas` element for `PlanPhase(n)`). Both move
    /// together on a phase-1 definition edit and a touched-file edit, stay put
    /// on a phase-2-only definition edit and an `apg/logs` append, and the
    /// records-aware predecessor gate refuses a stale `review:plan-phase-2` or
    /// `review:phase-pre-start-2` before admitting the current sha.
    #[test]
    fn phase_pre_start_and_plan_phase_fold_together() {
        let project = "proj";
        let glob = "apg/layers/global/constraint.fixture.md";
        let sol = "apg/layers/solution/component.fixture.md";
        let log = "apg/logs/changeset.log";
        let oid = "a".repeat(40);
        let base: [(&str, &[u8]); 6] = [
            ("src/touched.rs", b"touched v1\n"),
            ("src/source.rs", b"source v1\n"),
            ("src/landing.rs", b"landing v1\n"),
            (log, b"change-set log v1\n"),
            (glob, b"law v1\n"),
            (sol, b"component v1\n"),
        ];
        let source = |edits: &[(&str, &[u8])]| {
            let mut work: Vec<(&str, &[u8])> = base.to_vec();
            for (edited, new_bytes) in edits {
                for (path, bytes) in &mut work {
                    if *path == *edited {
                        *bytes = *new_bytes;
                    }
                }
            }
            let head: Vec<(&str, u32, &str)> = base
                .iter()
                .map(|(path, _)| (*path, 0o100644, oid.as_str()))
                .collect();
            MemoryContentSource::new(&work, &head)
        };

        let records = plan_fixture_records(project);
        let content = source(&[]);
        let code_paths = BTreeMap::new();
        let sha = |name: StampName, content: &MemoryContentSource, records: &[Record]| {
            stamp_sha_with_records(name, project, content, records, &code_paths)
                .unwrap_or_else(|e| panic!("stamp_sha_with_records({name:?}): {e}"))
        };

        let matrix = plan_shas(&content, project, &records);
        for number in [1u32, 2] {
            let pre_start = StampName::PhasePreStart(number);
            let plan_phase = StampName::PlanPhase(number);
            let pre_paths = plan_paths(&content, project, &records, pre_start);
            let phase_paths = plan_paths(&content, project, &records, plan_phase);
            assert_eq!(
                pre_paths, phase_paths,
                "phase {number}: PhasePreStart and PlanPhase select the same paths"
            );
            let entry = format!("{project}/plan.phase-{number:02}");
            for paths in [&pre_paths, &phase_paths] {
                assert!(
                    paths.contains(&entry),
                    "phase {number}: the definition entry is `{entry}`"
                );
            }

            let pre_sha = sha(pre_start, &content, &records);
            let phase_sha = sha(plan_phase, &content, &records);
            assert_eq!(
                pre_sha, phase_sha,
                "phase {number}: PhasePreStart and PlanPhase fold the same sha"
            );
            for name in [pre_start, plan_phase] {
                let resolved = content_sha(
                    &resolve_plan_relevant_set(name, project, &content, &records, &code_paths)
                        .expect("the plan resolver must succeed"),
                );
                assert_eq!(
                    sha(name, &content, &records),
                    resolved,
                    "stamp_sha_with_records({name:?}) equals resolve_plan_relevant_set + content_sha"
                );
            }
            assert_eq!(
                phase_sha, matrix[number as usize],
                "phase {number}: the plan_shas element agrees with PlanPhase({number})"
            );
        }
        for name in [StampName::PhasePreStart(1), StampName::PlanPhase(1)] {
            let paths = plan_paths(&content, project, &records, name);
            for path in ["src/touched.rs", "src/source.rs", "src/landing.rs"] {
                assert!(
                    paths.iter().any(|candidate| candidate == path),
                    "{name:?}: phase 1 touches `{path}`"
                );
            }
        }

        let before_pre = sha(StampName::PhasePreStart(1), &content, &records);
        let before_phase = sha(StampName::PlanPhase(1), &content, &records);
        assert_eq!(
            before_pre, before_phase,
            "phase 1 folds PhasePreStart and PlanPhase together"
        );

        let mut revised = records.clone();
        for record in &mut revised {
            if let Record::PlanPhase {
                number: 1, title, ..
            } = record
            {
                *title = "Phase one, revised".to_string();
            }
        }
        let edited_pre = sha(StampName::PhasePreStart(1), &content, &revised);
        let edited_phase = sha(StampName::PlanPhase(1), &content, &revised);
        assert_ne!(
            edited_pre, before_pre,
            "a phase-1 definition edit moves PhasePreStart(1)"
        );
        assert_ne!(
            edited_phase, before_phase,
            "a phase-1 definition edit moves PlanPhase(1)"
        );
        assert_eq!(
            edited_pre, edited_phase,
            "both stay equal after a phase-1 definition edit"
        );

        let touched = source(&[("src/touched.rs", b"touched v2\n")]);
        let touched_pre = sha(StampName::PhasePreStart(1), &touched, &records);
        let touched_phase = sha(StampName::PlanPhase(1), &touched, &records);
        assert_ne!(
            touched_pre, before_pre,
            "a touched-file edit moves PhasePreStart(1)"
        );
        assert_ne!(
            touched_phase, before_phase,
            "a touched-file edit moves PlanPhase(1)"
        );
        assert_eq!(
            touched_pre, touched_phase,
            "both stay equal after a touched-file edit"
        );

        let mut phase2_revised = records.clone();
        for record in &mut phase2_revised {
            if let Record::PlanPhase {
                number: 2, title, ..
            } = record
            {
                *title = "Phase two, revised".to_string();
            }
        }
        for name in [StampName::PhasePreStart(1), StampName::PlanPhase(1)] {
            assert_eq!(
                sha(name, &content, &phase2_revised),
                sha(name, &content, &records),
                "{name:?}: a phase-2-only definition edit leaves phase 1 unchanged"
            );
        }
        let appended = source(&[(log, b"change-set log v1\nappended\n")]);
        for name in [StampName::PhasePreStart(1), StampName::PlanPhase(1)] {
            assert_eq!(
                sha(name, &appended, &records),
                sha(name, &content, &records),
                "{name:?}: an apg/logs append leaves phase 1 unchanged"
            );
        }

        for (name, log_name) in [
            (StampName::PlanPhase(2), "review:plan-phase-2"),
            (StampName::PhasePreStart(2), "review:phase-pre-start-2"),
        ] {
            let stale = require_predecessor_with_log_records(
                project,
                &[name],
                &stamp_log(&[(log_name, "stale-sha")]),
                &content,
                &code_paths,
                &records,
            )
            .expect_err("a stale plan-fold stamp must refuse");
            let stale = stale.to_string();
            assert!(
                stale.contains("refused: the predecessor stamp evidence is incomplete"),
                "{stale}"
            );
            assert!(
                stale.contains(&format!(
                    "stale (the content changed since the stamp was issued): {log_name}"
                )),
                "{stale}"
            );
            let current = sha(name, &content, &records);
            require_predecessor_with_log_records(
                project,
                &[name],
                &stamp_log(&[(log_name, current.as_str())]),
                &content,
                &code_paths,
                &records,
            )
            .expect("a current plan-fold stamp admits");
        }
    }
}
