use super::*;
use crate::backlog::{BacklogReason, BlockedReason, DoingStatus};

/// A `doing` item carrying non-default metadata so the preservation checks
/// below observe a real value on every field.
fn item_base() -> BacklogItem {
    BacklogItem {
        id: "demo".to_string(),
        state: BacklogState::Doing,
        rank: 7,
        body: "the body prose".to_string(),
        bucket: Some(BacklogState::Now),
        reason: Some(BacklogReason::Merged),
        depends_on: vec!["other".to_string()],
        kind: Some("feature".to_string()),
        ..Default::default()
    }
}

/// The only unit under test is the pure metadata merge `merge_backlog_fields`
/// (`global.constraint.test-tier-boundaries`).
mod unit {
    use super::*;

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
        assert_eq!(merged.bucket, ours.bucket);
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
}
