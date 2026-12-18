//! The change-set stamp/feedback event log.
//!
//! The log is append-only: one redb store in the worktree's `apg/.trans/`
//! ([`store`]) assigns a strictly increasing `seq` at append and never edits or
//! removes a row. [`event`] is the typed event model and its append entry point;
//! [`fold`] is the pure deterministic fold that derives the audit state from
//! the seq-ordered events: each stamp name's latest effective `(sha, signer)`
//! stamp state, and each feedback item's derived status (`open`, `actioned` or
//! `resolved`) with its trusted resolve sha — so there is no stored
//! current-state record: the state is always recomputed from the log;
//! [`gate`] is the verify gate: the required stamp-name set and the read-only sha
//! comparison; [`serialise`] renders the log itself as JSONL for its durable record.
//! [`identity::WorktreeContent`] is the worktree snapshot — the scan's one
//! status collection plus its repository — a stamp's relevant set resolves
//! against.

pub mod event;
pub mod fold;
pub mod gate;
pub mod grant;
pub mod identity;
pub mod issue;
pub mod relevant_set;
pub mod serialise;
pub mod sha;
pub mod store;

#[cfg(test)]
mod tests;
