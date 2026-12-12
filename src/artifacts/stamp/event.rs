//! The stamp/feedback event model.
//!
//! One [`StampEvent`] is one immutable record in the change-set audit log: a
//! `stamp-issued` assertion about a commit, or a feedback lifecycle transition.
//! Sequencing, ordering and durability live in [`super::store`]; [`record_event`]
//! is the typed append entry point, so callers never touch the raw store for a
//! typed event.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::store::StampStore;

/// One immutable record in the change-set audit log.
///
/// Every event names the commit `sha` it concerns. A `stamp-issued` event also
/// carries the stamp's `name` and its `signer`; each feedback event names the
/// feedback item (`<project>/feedback-<n>`) whose lifecycle it records. The
/// event carries no sequence number: the store assigns a strictly increasing one
/// at append, and no record is ever edited or removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StampEvent {
    /// A stamp of `sha` by `signer`, recorded under the stamp's `name`.
    StampIssued {
        sha: String,
        name: String,
        signer: String,
    },
    /// The feedback item was opened against `sha`.
    FeedbackOpened { sha: String, feedback: String },
    /// The feedback item was actioned for `sha`.
    FeedbackActioned { sha: String, feedback: String },
    /// The feedback item was resolved for `sha`.
    FeedbackResolved { sha: String, feedback: String },
    /// The feedback item was rejected for `sha`.
    FeedbackRejected { sha: String, feedback: String },
}

/// Appends `event` to `store` and returns the sequence number assigned to it.
///
/// This is the log's typed append entry point: callers hand over a
/// [`StampEvent`] and never touch the raw store. Appending is the log's only
/// mutation — a resolution or rejection is a new appended event, never an edit.
pub fn record_event(store: &StampStore, event: &StampEvent) -> Result<u64> {
    store.append(event)
}
