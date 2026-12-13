//! The pure fold over the stamp/feedback event log.
//!
//! [`fold_events`] derives the change-set's audit state from the seq-ordered
//! events alone: which stamps are in force and each feedback item's derived
//! status with its trusted content sha. It is pure — no I/O, no lock, no clock —
//! so the same events always fold to the same state. There is no stored "current
//! state": the audit state is always recomputed from the append-only log.

use std::collections::{BTreeMap, BTreeSet};

use super::event::StampEvent;

/// The audit state derived from the event log.
///
/// Both fields are ordered maps, so the fold is deterministic — it never
/// depends on hash iteration order.
#[derive(Debug, PartialEq, Eq)]
pub struct AuditState {
    /// The effective stamp per stamp name: the latest `stamp-issued` event's
    /// `(sha, signer)`. A later stamp under the same name supersedes an
    /// earlier one.
    pub stamps: BTreeMap<String, (String, String)>,
    /// Each feedback item's folded lifecycle, keyed by its
    /// `<project>/feedback-<n>` FQN: the derived status (`open`, `actioned` or
    /// `resolved`) and, once a resolve event set it, that event's sha as the
    /// item's trusted sha.
    ///
    /// Only a `feedback-opened` event gives an item a folded status, and only
    /// for an item the caller's project item set names: the log is append-only
    /// and outlives a pruned item, so the item set decides which items exist.
    /// An actioned item is still outstanding; a rejection reopens the item as
    /// `open` and drops any trusted sha. An item with no opened event has no
    /// entry at all — the fold never invents a status for it.
    pub feedback: BTreeMap<String, (String, Option<String>)>,
}

/// Folds `events`, in ascending `seq` order, into an [`AuditState`], keyed by the
/// project's `items` — the feedback FQNs its transient record set carries.
///
/// A `stamp-issued` event makes its `(sha, signer)` the effective stamp under
/// its `name`, superseding any earlier one. A `feedback-opened` event opens the
/// item as `open`; `feedback-actioned` moves it to `actioned`; `feedback-resolved`
/// moves it to `resolved` and records that event's sha as the item's trusted
/// sha; `feedback-rejected` reopens it as `open` and drops any trusted sha. The
/// last event for an item wins, and an event naming an item outside `items` is
/// ignored — the log outlives the items it opened. The fold applies events in
/// order and never mutates them, so the result is a pure function of the log and
/// the item set.
pub fn fold_events(events: &[(u64, StampEvent)], items: &[String]) -> AuditState {
    let mut stamps = BTreeMap::new();
    let mut feedback: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for (_, event) in events {
        match event {
            StampEvent::StampIssued { sha, name, signer } => {
                stamps.insert(name.clone(), (sha.clone(), signer.clone()));
            }
            StampEvent::FeedbackOpened { feedback: item, .. } => {
                feedback.insert(item.clone(), ("open".into(), None));
            }
            StampEvent::FeedbackActioned { feedback: item, .. } => {
                if let Some(lifecycle) = feedback.get_mut(item) {
                    *lifecycle = ("actioned".into(), None);
                }
            }
            StampEvent::FeedbackResolved {
                sha,
                feedback: item,
            } => {
                if let Some(lifecycle) = feedback.get_mut(item) {
                    *lifecycle = ("resolved".into(), Some(sha.clone()));
                }
            }
            StampEvent::FeedbackRejected { feedback: item, .. } => {
                if let Some(lifecycle) = feedback.get_mut(item) {
                    *lifecycle = ("open".into(), None);
                }
            }
        }
    }
    let items: BTreeSet<&str> = items.iter().map(String::as_str).collect();
    feedback.retain(|item, _| items.contains(item.as_str()));
    AuditState { stamps, feedback }
}
