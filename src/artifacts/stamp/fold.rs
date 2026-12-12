//! The pure fold over the stamp/feedback event log.
//!
//! [`fold_events`] derives the change-set's audit state from the seq-ordered
//! events alone: which stamps are in force and which feedback items are still
//! open. It is pure — no I/O, no lock, no clock — so the same events always fold
//! to the same state. There is no stored "current state": the audit state is
//! always recomputed from the append-only log.

use std::collections::{BTreeMap, BTreeSet};

use super::event::StampEvent;

/// The audit state derived from the event log.
///
/// Both fields are ordered maps/sets, so the fold is deterministic — it never
/// depends on hash iteration order.
#[derive(Debug, PartialEq, Eq)]
pub struct AuditState {
    /// The effective stamp per stamp name: the latest `stamp-issued` event's
    /// `(sha, signer)`. A later stamp under the same name supersedes an
    /// earlier one.
    pub stamps: BTreeMap<String, (String, String)>,
    /// The feedback items still open: opened and not yet resolved or rejected.
    /// An actioned item is still open — it awaits the reviewer's resolution.
    pub open_feedback: BTreeSet<String>,
}

/// Folds `events`, in ascending `seq` order, into an [`AuditState`].
///
/// A `stamp-issued` event makes its `(sha, signer)` the effective stamp under
/// its `name`, superseding any earlier one. A `feedback-opened` event opens the
/// item; `feedback-resolved` and `feedback-rejected` close it; `feedback-actioned`
/// leaves it open. The fold applies events in order and never mutates them, so
/// the result is a pure function of the log.
pub fn fold_events(events: &[(u64, StampEvent)]) -> AuditState {
    let mut stamps = BTreeMap::new();
    let mut open_feedback = BTreeSet::new();
    for (_, event) in events {
        match event {
            StampEvent::StampIssued { sha, name, signer } => {
                stamps.insert(name.clone(), (sha.clone(), signer.clone()));
            }
            StampEvent::FeedbackOpened { feedback, .. } => {
                open_feedback.insert(feedback.clone());
            }
            StampEvent::FeedbackActioned { .. } => {}
            StampEvent::FeedbackResolved { feedback, .. }
            | StampEvent::FeedbackRejected { feedback, .. } => {
                open_feedback.remove(feedback);
            }
        }
    }
    AuditState {
        stamps,
        open_feedback,
    }
}
