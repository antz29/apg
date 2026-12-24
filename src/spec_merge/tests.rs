use super::*;
use crate::backlog::{BacklogReason, BlockedReason, DoingStatus};
use crate::layers::{InEdge, Layer, NodeFile, NodeProperties, OutEdge};
use crate::spec_conflict::{UnmergedLayerFile, apply_resolution};

/// A `doing` item carrying non-default metadata so the preservation checks
/// below observe a real value on every field.
fn item_base() -> BacklogItem {
    BacklogItem {
        id: "demo".to_string(),
        state: BacklogState::Doing,
        rank: 7,
        body: "the body prose".to_string(),
        reason: Some(BacklogReason::Merged),
        depends_on: vec!["other".to_string()],
        kind: Some("feature".to_string()),
        ..Default::default()
    }
}

/// A plain item with a multi-line body for the whole-item content merge tests.
fn item_with_body(body: &str) -> BacklogItem {
    BacklogItem {
        id: "demo".to_string(),
        state: BacklogState::Next,
        rank: 1,
        body: body.to_string(),
        ..Default::default()
    }
}

/// The synthesized empty merge base the driver hands `merge_backlog_item` for
/// an add/add conflict (`read_backlog_base`'s empty-`%O` arm).
fn add_add_base() -> BacklogItem {
    BacklogItem {
        id: "demo".to_string(),
        state: BacklogState::Later,
        rank: 0,
        body: String::new(),
        reason: None,
        depends_on: Vec::new(),
        kind: None,
        ..Default::default()
    }
}

/// A `requirements.requirement.demo` node file with the given body, for the
/// resolve decision-table tests.
fn resolve_stage(body: &str) -> NodeFile {
    NodeFile {
        layer: "requirements".to_string(),
        node_type: "requirement".to_string(),
        name: "demo".to_string(),
        body: body.to_string(),
        properties: NodeProperties::new(),
        out: Vec::new(),
        in_edges: Vec::new(),
    }
}

/// An unmerged conflict carrying the three stages at the fixed demo path.
fn resolve_conflict(
    base: Option<NodeFile>,
    ours: Option<NodeFile>,
    theirs: Option<NodeFile>,
) -> UnmergedLayerFile {
    UnmergedLayerFile {
        path: "apg/layers/requirements/requirement/demo.json".to_string(),
        base,
        ours,
        theirs,
    }
}

/// Apply a resolution against the fixed `requirements.requirement.demo`
/// identity.
fn resolve_demo(
    conflict: &UnmergedLayerFile,
    side: Option<&str>,
    fields: &[(&str, &str)],
    edges: &[(&str, &str, &str, &str)],
) -> anyhow::Result<NodeFile> {
    apply_resolution(
        conflict,
        side,
        fields,
        edges,
        Layer::Requirements,
        "requirement",
        "demo",
    )
}

/// The pure merges under test — `merge_backlog_fields` and the whole-item
/// `merge_backlog_content` (`global.constraint.test-tier-boundaries`).
mod unit {
    use super::*;

    #[test]
    fn merge_backlog_content_merges_fields_and_sorts_conflicts() {
        let base = item_base();

        // One-sided field changes win on either side.
        let mut ours = base.clone();
        ours.rank = 9;
        let mut theirs = base.clone();
        theirs.state = BacklogState::Done;
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.state, BacklogState::Done);
        assert_eq!(merged.rank, 9);

        // Identical change on both sides agrees.
        let mut ours = base.clone();
        ours.kind = Some("chore".to_string());
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.kind, Some("chore".to_string()));

        // Two different changes conflict, keep `ours`, and the conflict names
        // come back sorted.
        let mut ours = base.clone();
        ours.state = BacklogState::Done;
        ours.rank = 9;
        let mut theirs = base.clone();
        theirs.state = BacklogState::Next;
        theirs.rank = 11;
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["rank".to_string(), "state".to_string()]);
        assert_eq!(merged.state, BacklogState::Done);
        assert_eq!(merged.rank, 9);
    }

    #[test]
    fn merge_backlog_content_merges_bodies_and_detects_body_conflicts() {
        let base = item_with_body("a\nb\nc");

        // One-sided body change wins on either side.
        let mut ours = base.clone();
        ours.body = "A\nb\nc".to_string();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &base);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.body, "A\nb\nc");

        let mut theirs = base.clone();
        theirs.body = "a\nb\nC".to_string();
        let (merged, conflicts) = merge_backlog_content(&base, &base, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.body, "a\nb\nC");

        // Identical change on both sides agrees.
        let mut ours = base.clone();
        ours.body = "a\nB\nc".to_string();
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.body, "a\nB\nc");

        // Disjoint line-level changes combine.
        let mut ours = base.clone();
        ours.body = "A\nb\nc".to_string();
        let mut theirs = base.clone();
        theirs.body = "a\nb\nC".to_string();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.body, "A\nb\nC");

        // Overlapping line-level changes conflict on `body` and keep `ours`.
        let mut theirs = base.clone();
        theirs.body = "Y\nb\nc".to_string();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["body".to_string()]);
        assert_eq!(merged.body, "A\nb\nc");
    }

    #[test]
    fn merge_backlog_content_reports_field_and_body_conflicts_sorted() {
        let mut base = item_base();
        base.body = "a\nb\nc".to_string();
        let mut ours = base.clone();
        ours.state = BacklogState::Done;
        ours.body = "A\nb\nc".to_string();
        let mut theirs = base.clone();
        theirs.state = BacklogState::Next;
        theirs.body = "Y\nb\nc".to_string();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["body".to_string(), "state".to_string()]);
        assert_eq!(merged.state, BacklogState::Done);
        assert_eq!(merged.body, "A\nb\nc");
    }

    #[test]
    fn merge_backlog_content_merges_depends_on_and_sorts_conflicts() {
        let base = item_base();

        // One-sided `depends_on` changes win on either side.
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string(), "b".to_string()];
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &base);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.depends_on, ours.depends_on);

        let mut theirs = base.clone();
        theirs.depends_on = vec!["a".to_string()];
        let (merged, conflicts) = merge_backlog_content(&base, &base, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.depends_on, theirs.depends_on);

        // Identical change on both sides agrees.
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string(), "b".to_string()];
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.depends_on, ours.depends_on);

        // Two different changes conflict on `depends-on` and keep `ours`.
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string()];
        let mut theirs = base.clone();
        theirs.depends_on = vec!["b".to_string()];
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["depends-on".to_string()]);
        assert_eq!(merged.depends_on, ours.depends_on);

        // The whole-item conflict list is sorted alongside another field.
        let mut ours = base.clone();
        ours.state = BacklogState::Done;
        ours.depends_on = vec!["a".to_string()];
        let mut theirs = base.clone();
        theirs.state = BacklogState::Next;
        theirs.depends_on = vec!["b".to_string()];
        let (merged, conflicts) = merge_backlog_content(&base, &ours, &theirs);
        assert_eq!(
            conflicts,
            vec!["depends-on".to_string(), "state".to_string()]
        );
        assert_eq!(merged.depends_on, ours.depends_on);
        assert_eq!(merged.state, BacklogState::Done);
    }

    #[test]
    fn merge_backlog_fields_merges_substate_and_blocked_record() {
        let base = item_base();
        let ours = base.clone();

        // One-sided `substate` change (theirs) wins with no conflict; the
        // unchanged metadata and body are preserved from `ours`.
        let mut theirs = base.clone();
        theirs.substate = Some(DoingStatus::Blocked);
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.substate, Some(DoingStatus::Blocked));
        assert_eq!(merged.id, ours.id);
        assert_eq!(merged.state, ours.state);
        assert_eq!(merged.rank, ours.rank);
        assert_eq!(merged.body, ours.body);
        assert_eq!(merged.reason, ours.reason);
        assert_eq!(merged.depends_on, ours.depends_on);
        assert_eq!(merged.kind, ours.kind);

        // One-sided `blocked_reason` change wins with no conflict, both wire
        // shapes.
        let mut theirs = base.clone();
        theirs.blocked_reason = Some(BlockedReason::Dependency);
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.blocked_reason, Some(BlockedReason::Dependency));

        let mut theirs = base.clone();
        theirs.blocked_reason = Some(BlockedReason::Explicit("reprioritised".into()));
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(
            merged.blocked_reason,
            Some(BlockedReason::Explicit("reprioritised".into()))
        );

        // Both sides changing `substate` differently conflict on `substate`
        // and keep `ours`.
        let mut ours = base.clone();
        ours.substate = Some(DoingStatus::Active);
        let mut theirs = base.clone();
        theirs.substate = Some(DoingStatus::Blocked);
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["substate".to_string()]);
        assert_eq!(merged.substate, Some(DoingStatus::Active));

        // Both sides changing the blocked record differently conflict on
        // `blocked` and keep `ours`.
        let mut ours = base.clone();
        ours.blocked_reason = Some(BlockedReason::Dependency);
        let mut theirs = base.clone();
        theirs.blocked_reason = Some(BlockedReason::Explicit("reprioritised".into()));
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["blocked".to_string()]);
        assert_eq!(merged.blocked_reason, Some(BlockedReason::Dependency));

        // Identical change on both sides agrees for both new fields.
        let mut ours = base.clone();
        ours.substate = Some(DoingStatus::Blocked);
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.substate, Some(DoingStatus::Blocked));

        let mut ours = base.clone();
        ours.blocked_reason = Some(BlockedReason::Explicit("waiting".into()));
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(
            merged.blocked_reason,
            Some(BlockedReason::Explicit("waiting".into()))
        );
    }

    #[test]
    fn merge_backlog_fields_merges_depends_on() {
        let base = item_base();

        // One-sided `depends_on` changes win on either side with no conflict.
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string(), "b".to_string()];
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &base);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.depends_on, ours.depends_on);

        let mut theirs = base.clone();
        theirs.depends_on = vec!["a".to_string()];
        let (merged, conflicts) = merge_backlog_fields(&base, &base, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.depends_on, theirs.depends_on);

        // Identical change on both sides agrees.
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string(), "b".to_string()];
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.depends_on, ours.depends_on);

        // Two different changes conflict on `depends-on` and keep `ours`.
        let mut ours = base.clone();
        ours.depends_on = vec!["a".to_string()];
        let mut theirs = base.clone();
        theirs.depends_on = vec!["b".to_string()];
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["depends-on".to_string()]);
        assert_eq!(merged.depends_on, ours.depends_on);
    }

    #[test]
    fn merge_backlog_fields_merges_reason() {
        let base = item_base();

        // One-sided `reason` changes win on either side with no conflict.
        let mut ours = base.clone();
        ours.reason = None;
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &base);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.reason, None);

        let mut theirs = base.clone();
        theirs.reason = Some(BacklogReason::Dropped);
        let (merged, conflicts) = merge_backlog_fields(&base, &base, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.reason, Some(BacklogReason::Dropped));

        // Identical change on both sides agrees.
        let mut ours = base.clone();
        ours.reason = Some(BacklogReason::Dropped);
        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.reason, Some(BacklogReason::Dropped));

        // Two different changes conflict on `reason` and keep `ours`.
        let mut ours = base.clone();
        ours.reason = Some(BacklogReason::Dropped);
        let mut theirs = base.clone();
        theirs.reason = None;
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["reason".to_string()]);
        assert_eq!(merged.reason, Some(BacklogReason::Dropped));
    }

    #[test]
    fn merge_backlog_fields_merges_state_rank_and_kind() {
        let base = item_base();

        // `state`: one-sided ours change and identical change.
        let mut ours = base.clone();
        ours.state = BacklogState::Done;
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &base);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.state, BacklogState::Done);

        let theirs = ours.clone();
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.state, BacklogState::Done);

        // `rank`: one-sided theirs change and identical change.
        let mut theirs = base.clone();
        theirs.rank = 11;
        let (merged, conflicts) = merge_backlog_fields(&base, &base, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.rank, 11);

        let ours = theirs.clone();
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.rank, 11);

        // `kind`: one-sided changes on either side win; two different changes
        // conflict and keep `ours`.
        let mut ours = base.clone();
        ours.kind = Some("chore".to_string());
        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &base);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.kind, Some("chore".to_string()));

        let mut theirs = base.clone();
        theirs.kind = Some("defect".to_string());
        let (merged, conflicts) = merge_backlog_fields(&base, &base, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.kind, Some("defect".to_string()));

        let (merged, conflicts) = merge_backlog_fields(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["kind".to_string()]);
        assert_eq!(merged.kind, Some("chore".to_string()));
    }

    #[test]
    fn merge_backlog_item_add_add_base_conflicts_differing_fields_and_takes_one_sided_changes() {
        let base = add_add_base();

        // A field only one side changed wins with no conflict.
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        ours.rank = 5;
        ours.body = "ours prose".to_string();
        let mut theirs = base.clone();
        theirs.kind = Some("chore".to_string());
        theirs.reason = Some(BacklogReason::Dropped);
        let (merged, conflicts) = merge_backlog_item(&base, &ours, &theirs);
        assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
        assert_eq!(merged.state, BacklogState::Now);
        assert_eq!(merged.rank, 5);
        assert_eq!(merged.body, "ours prose");
        assert_eq!(merged.kind, Some("chore".to_string()));
        assert_eq!(merged.reason, Some(BacklogReason::Dropped));
        assert!(merged.depends_on.is_empty());

        // Two different changes to a field conflict on the field name and keep
        // `ours`.
        let mut ours = base.clone();
        ours.state = BacklogState::Now;
        let mut theirs = base.clone();
        theirs.state = BacklogState::Next;
        let (merged, conflicts) = merge_backlog_item(&base, &ours, &theirs);
        assert_eq!(conflicts, vec!["state".to_string()]);
        assert_eq!(merged.state, BacklogState::Now);
    }

    #[test]
    fn merge_body_lines_combines_disjoint_and_deduplicates_identical_edits() {
        let base = "a\nb\nc";

        // Disjoint line edits combine.
        assert_eq!(
            merge_body_lines(base, "A\nb\nc", "a\nb\nC"),
            Ok("A\nb\nC".to_string())
        );

        // An identical edit on both sides is applied once.
        assert_eq!(
            merge_body_lines(base, "A\nb\nc", "A\nb\nc"),
            Ok("A\nb\nc".to_string())
        );

        // Overlapping edits to the same base line conflict.
        assert_eq!(merge_body_lines(base, "A\nb\nc", "B\nb\nc"), Err(()));
    }

    #[test]
    fn merge_body_lines_honours_insertion_boundaries() {
        // Insertions at opposite ends combine with each other.
        assert_eq!(
            merge_body_lines("a\nb\nc", "X\na\nb\nc", "a\nb\nc\nY"),
            Ok("X\na\nb\nc\nY".to_string())
        );

        // An insertion at the start or end boundary of a replaced line
        // combines with the replacement.
        assert_eq!(
            merge_body_lines("a\nb\nc", "a\nB\nc", "a\nX\nb\nc"),
            Ok("a\nX\nB\nc".to_string())
        );
        assert_eq!(
            merge_body_lines("a\nb\nc", "a\nB\nc", "a\nb\nX\nc"),
            Ok("a\nB\nX\nc".to_string())
        );

        // Identical insertions at the same point de-duplicate; different ones
        // conflict, as does an insertion strictly inside a replaced span.
        assert_eq!(
            merge_body_lines("a\nb", "X\na\nb", "X\na\nb"),
            Ok("X\na\nb".to_string())
        );
        assert_eq!(merge_body_lines("a\nb", "X\na\nb", "Y\na\nb"), Err(()));
        assert_eq!(
            merge_body_lines("a\nb\nc\nd", "a\nB\nC\nd", "a\nb\nX\nc\nd"),
            Err(())
        );
    }

    #[test]
    fn apg_root_from_backlog_file_paths() {
        // An active or archived backlog item path yields its `apg/` layout root.
        assert_eq!(
            apg_root_from_backlog_file(Path::new("apg/backlog/demo.md")),
            Some(PathBuf::from("apg"))
        );
        assert_eq!(
            apg_root_from_backlog_file(Path::new("apg/backlog/archive/demo.md")),
            Some(PathBuf::from("apg"))
        );

        // Non-backlog, nested-under-archive and non-layout paths are refused.
        assert_eq!(
            apg_root_from_backlog_file(Path::new("apg/layers/requirements/requirement/demo.json")),
            None
        );
        assert_eq!(
            apg_root_from_backlog_file(Path::new("apg/backlog/archive/sub/demo.md")),
            None
        );
        assert_eq!(
            apg_root_from_backlog_file(Path::new("other/backlog/demo.md")),
            None
        );
    }
}

/// The pure resolve decision tables — [`apply_resolution`] over in-memory
/// base/ours/theirs node stages (`global.constraint.test-tier-boundaries`).
mod int {
    use super::*;

    #[test]
    fn apply_resolution_defaults_to_ours_and_honours_explicit_sides() {
        let conflict = resolve_conflict(
            Some(resolve_stage("base body")),
            Some(resolve_stage("ours body")),
            Some(resolve_stage("theirs body")),
        );

        // No side selects `ours`.
        let resolved = resolve_demo(&conflict, None, &[], &[]).unwrap();
        assert_eq!(resolved.body, "ours body");

        // Explicit base, ours and theirs select that stage.
        let resolved = resolve_demo(&conflict, Some("base"), &[], &[]).unwrap();
        assert_eq!(resolved.body, "base body");
        let resolved = resolve_demo(&conflict, Some("ours"), &[], &[]).unwrap();
        assert_eq!(resolved.body, "ours body");
        let resolved = resolve_demo(&conflict, Some("theirs"), &[], &[]).unwrap();
        assert_eq!(resolved.body, "theirs body");

        // An absent chosen stage (add/add's missing base) names the conflict path.
        let add_add = resolve_conflict(
            None,
            Some(resolve_stage("ours body")),
            Some(resolve_stage("theirs body")),
        );
        let err = resolve_demo(&add_add, Some("base"), &[], &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no `base` stage"), "{err}");
        assert!(err.contains(&add_add.path), "{err}");
    }

    #[test]
    fn apply_resolution_pins_the_requested_identity() {
        let mut stage = resolve_stage("body");
        stage.layer = "solution".to_string();
        stage.node_type = "component".to_string();
        stage.name = "mangled".to_string();
        let conflict = resolve_conflict(None, Some(stage), None);

        let resolved = resolve_demo(&conflict, None, &[], &[]).unwrap();
        assert_eq!(resolved.layer, "requirements");
        assert_eq!(resolved.node_type, "requirement");
        assert_eq!(resolved.name, "demo");
    }

    #[test]
    fn apply_resolution_fields_replace_and_remove_body_and_properties() {
        let mut base = resolve_stage("base body");
        base.properties
            .insert("kind".to_string(), "base-kind".to_string());
        let mut ours = resolve_stage("ours body");
        ours.properties
            .insert("kind".to_string(), "ours-kind".to_string());
        ours.properties
            .insert("stale".to_string(), "ours-only".to_string());
        let mut theirs = resolve_stage("theirs body");
        theirs
            .properties
            .insert("kind".to_string(), "theirs-kind".to_string());
        let conflict = resolve_conflict(Some(base), Some(ours), Some(theirs));

        // Body replacement comes from the named stage.
        let resolved = resolve_demo(&conflict, None, &[("body", "theirs")], &[]).unwrap();
        assert_eq!(resolved.body, "theirs body");

        // A `properties.<key>` the named stage holds is replaced ...
        let resolved =
            resolve_demo(&conflict, None, &[("properties.kind", "theirs")], &[]).unwrap();
        assert_eq!(
            resolved.properties.get("kind").map(String::as_str),
            Some("theirs-kind")
        );

        // ... and a key the named stage lacks is removed from the result.
        let resolved =
            resolve_demo(&conflict, None, &[("properties.stale", "theirs")], &[]).unwrap();
        assert!(!resolved.properties.contains_key("stale"));
        assert_eq!(
            resolved.properties.get("kind").map(String::as_str),
            Some("ours-kind")
        );

        // A base-stage property selection reads the base stage.
        let resolved = resolve_demo(
            &conflict,
            Some("theirs"),
            &[("properties.kind", "base")],
            &[],
        )
        .unwrap();
        assert_eq!(resolved.body, "theirs body");
        assert_eq!(
            resolved.properties.get("kind").map(String::as_str),
            Some("base-kind")
        );

        // A field selection naming an absent stage is refused.
        let add_add = resolve_conflict(
            None,
            Some(resolve_stage("ours body")),
            Some(resolve_stage("theirs body")),
        );
        let err = resolve_demo(&add_add, None, &[("body", "base")], &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no `base` stage"), "{err}");
    }

    #[test]
    fn apply_resolution_refuses_an_empty_properties_key_and_an_unknown_field() {
        let conflict = resolve_conflict(
            None,
            Some(resolve_stage("ours body")),
            Some(resolve_stage("theirs body")),
        );

        let err = resolve_demo(&conflict, None, &[("properties.", "theirs")], &[])
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "--field `properties.`: a properties field needs a key (`properties.<key>`)"
        );

        let err = resolve_demo(&conflict, None, &[("bogus", "theirs")], &[])
            .unwrap_err()
            .to_string();
        assert_eq!(err, "--field `bogus` must be `body` or `properties.<key>`");
    }

    #[test]
    fn apply_resolution_edges_replace_and_remove_out_and_in_edges() {
        let target = "requirements.requirement.r1";
        let mut ours = resolve_stage("ours body");
        ours.out.push(OutEdge {
            kind: "driven-by".to_string(),
            target: target.to_string(),
            properties: NodeProperties::new(),
        });
        ours.in_edges.push(InEdge {
            kind: "contains".to_string(),
            source: "requirements.stakeholder.s1".to_string(),
            properties: NodeProperties::new(),
        });
        let mut theirs = resolve_stage("theirs body");
        theirs.out.push(OutEdge {
            kind: "driven-by".to_string(),
            target: target.to_string(),
            properties: [("note".to_string(), "theirs".to_string())]
                .into_iter()
                .collect(),
        });
        theirs.in_edges.push(InEdge {
            kind: "contains".to_string(),
            source: "requirements.stakeholder.s1".to_string(),
            properties: [("note".to_string(), "theirs".to_string())]
                .into_iter()
                .collect(),
        });
        theirs.in_edges.push(InEdge {
            kind: "contains".to_string(),
            source: "requirements.stakeholder.s2".to_string(),
            properties: NodeProperties::new(),
        });
        let conflict = resolve_conflict(Some(resolve_stage("base body")), Some(ours), Some(theirs));

        // An out edge the named stage holds is replaced (properties come from that stage).
        let resolved = resolve_demo(
            &conflict,
            None,
            &[],
            &[("out", "driven-by", target, "theirs")],
        )
        .unwrap();
        assert_eq!(resolved.out.len(), 1);
        assert_eq!(
            resolved.out[0].properties.get("note").map(String::as_str),
            Some("theirs")
        );

        // An out edge the named stage lacks is removed.
        let resolved = resolve_demo(
            &conflict,
            None,
            &[],
            &[("out", "driven-by", target, "base")],
        )
        .unwrap();
        assert!(resolved.out.is_empty());

        // An in edge the named stage holds is replaced; the original is dropped.
        let resolved = resolve_demo(
            &conflict,
            None,
            &[],
            &[("in", "contains", "requirements.stakeholder.s1", "theirs")],
        )
        .unwrap();
        assert_eq!(resolved.in_edges.len(), 1);
        assert_eq!(resolved.in_edges[0].source, "requirements.stakeholder.s1");
        assert_eq!(
            resolved.in_edges[0]
                .properties
                .get("note")
                .map(String::as_str),
            Some("theirs")
        );

        // An in edge the named stage lacks is removed.
        let resolved = resolve_demo(
            &conflict,
            None,
            &[],
            &[("in", "contains", "requirements.stakeholder.s1", "base")],
        )
        .unwrap();
        assert!(resolved.in_edges.is_empty());
    }

    #[test]
    fn apply_resolution_combines_side_field_and_edge_selections() {
        let target = "requirements.requirement.r1";
        let mut ours = resolve_stage("ours body");
        ours.properties
            .insert("kind".to_string(), "ours-kind".to_string());
        ours.properties
            .insert("stale".to_string(), "ours-only".to_string());
        ours.out.push(OutEdge {
            kind: "driven-by".to_string(),
            target: target.to_string(),
            properties: NodeProperties::new(),
        });
        let mut base = resolve_stage("base body");
        base.properties
            .insert("kind".to_string(), "base-kind".to_string());
        let mut theirs = resolve_stage("theirs body");
        theirs
            .properties
            .insert("kind".to_string(), "theirs-kind".to_string());
        theirs.out.push(OutEdge {
            kind: "driven-by".to_string(),
            target: target.to_string(),
            properties: [("note".to_string(), "theirs".to_string())]
                .into_iter()
                .collect(),
        });
        let conflict = resolve_conflict(Some(base), Some(ours), Some(theirs));

        // Default side (ours) plus body/kind from the named stages, `stale`
        // removed (theirs lacks it), and the r1 out edge taken from theirs.
        let resolved = resolve_demo(
            &conflict,
            None,
            &[
                ("body", "theirs"),
                ("properties.kind", "base"),
                ("properties.stale", "theirs"),
            ],
            &[("out", "driven-by", target, "theirs")],
        )
        .unwrap();
        assert_eq!(resolved.body, "theirs body");
        assert_eq!(
            resolved.properties.get("kind").map(String::as_str),
            Some("base-kind")
        );
        assert!(!resolved.properties.contains_key("stale"));
        assert_eq!(resolved.out.len(), 1);
        assert_eq!(
            resolved.out[0].properties.get("note").map(String::as_str),
            Some("theirs")
        );
    }
}
