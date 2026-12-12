//! Pure in-memory tests for the stamp event model and the audit-state fold.
//!
//! Nothing here touches the redb log, the spec lock or the filesystem: the fold
//! is a pure function of the seq-ordered event list, and the event model is
//! exercised through serde alone.

use super::event::StampEvent;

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

mod unit {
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
}

mod int {
    use super::super::fold::fold_events;
    use super::*;

    /// A later `stamp-issued` under the same name wins by seq: the effective
    /// stamp is the last event's `(sha, signer)`, not a collection of both.
    #[test]
    fn later_stamp_under_the_same_name_supersedes_the_earlier() {
        let state = fold_events(&[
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
        ]);
        assert_eq!(state.stamps.len(), 1);
        assert_eq!(
            state
                .stamps
                .get("sign-off")
                .map(|(sha, signer)| (sha.as_str(), signer.as_str())),
            Some(("second", "bob"))
        );
    }

    /// `opened` adds the item to the open set, and `actioned` leaves it open —
    /// it awaits the reviewer's resolution.
    #[test]
    fn opened_feedback_stays_open_through_actioning() {
        let feedback = "stamp-store/feedback-1";
        let state = fold_events(&[
            (
                1,
                StampEvent::FeedbackOpened {
                    sha: "abc123".into(),
                    feedback: feedback.into(),
                },
            ),
            (
                2,
                StampEvent::FeedbackActioned {
                    sha: "abc123".into(),
                    feedback: feedback.into(),
                },
            ),
        ]);
        assert_eq!(
            state
                .open_feedback
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [feedback]
        );
    }

    /// `resolved` and `rejected` both remove the item from the open set.
    #[test]
    fn resolved_and_rejected_feedback_leave_no_open_items() {
        let state = fold_events(&[
            (
                1,
                StampEvent::FeedbackOpened {
                    sha: "abc123".into(),
                    feedback: "p/feedback-1".into(),
                },
            ),
            (
                2,
                StampEvent::FeedbackOpened {
                    sha: "abc123".into(),
                    feedback: "p/feedback-2".into(),
                },
            ),
            (
                3,
                StampEvent::FeedbackResolved {
                    sha: "abc123".into(),
                    feedback: "p/feedback-1".into(),
                },
            ),
            (
                4,
                StampEvent::FeedbackRejected {
                    sha: "abc123".into(),
                    feedback: "p/feedback-2".into(),
                },
            ),
        ]);
        assert!(state.open_feedback.is_empty());
    }

    /// The state's maps and sets are BTree-ordered, so iteration is sorted by
    /// key regardless of the order the events inserted them.
    #[test]
    fn audit_state_orders_its_stamps_and_open_feedback_deterministically() {
        let state = fold_events(&[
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
        ]);
        assert_eq!(
            state.stamps.keys().map(String::as_str).collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
        assert_eq!(
            state
                .open_feedback
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["p/feedback-1", "p/feedback-2"]
        );
    }
}
