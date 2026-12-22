//! The stamp issuance step: derive a name's content sha and append its signed
//! `stamp-issued` event.
//!
//! [`issue_stamp`] is the one place a stamp enters the log. It resolves the
//! name's relevant set through [`relevant_set::stamp_sha`] — the same single fold
//! the gate checker calls — and appends exactly one
//! [`StampEvent::StampIssued`] through [`StampStore::create`] and
//! [`record_event`]. The sha is never a caller input, so an issuer cannot sign a
//! commit for content it did not hash.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};

use crate::git::{RepoStatusSource, StatusSource};

use super::event::{StampEvent, record_event};
use super::identity::WorktreeContent;
use super::relevant_set::{self, StampName};
use super::store::StampStore;

/// Issues a stamp of `name`'s relevant set as `signer`, returning the content
/// sha it recorded.
///
/// `name` selects the set [`stamp_sha`](relevant_set::stamp_sha) folds;
/// `rendered` is the exact `<kind>:<scope>` string
/// [`parse_name`](relevant_set::parse_name) accepted for it, recorded verbatim
/// as the event's `name`. The event model carries the rendered string as data —
/// it has no kind field and no [`StampName`] — so the log keeps the name it was
/// issued under rather than re-deriving one. `signer` is the `agent.<stem>`
/// identity the caller resolved; this function never reads the environment.
///
/// The sha is derived here, never supplied, over a [`WorktreeContent`] built
/// from the checkout at `apg_root` and its one status capture. The plan names'
/// touched-file map is read over the live session only when the name needs it
/// ([`StampName::PlanSkeleton`], [`StampName::PlanPhase`],
/// [`StampName::PhasePreStart`], [`StampName::PlanHolistic`]); the specification
/// and implementation names resolve from the worktree and the plan store alone.
///
/// The event is appended through [`StampStore::create`] and [`record_event`], so
/// the append takes the existing durable-write lock and the store assigns its
/// monotonic `seq`; no new store, lock or event kind is introduced.
pub fn issue_stamp(
    name: StampName,
    rendered: &str,
    apg_root: &Path,
    project: &str,
    signer: &str,
) -> Result<String> {
    issue_stamp_with_durable(name, rendered, apg_root, project, signer, false)
}

/// [`issue_stamp`] with an explicit durable session barrier.
///
/// When `durable` is true, a read-only `query` request with `durable: true` is
/// sent over the worktree's live session and its responses consumed before the
/// repo is discovered: the session's query arm drains every earlier pending
/// write's durable step first, so the stamp is computed against the durable
/// state. When `durable` is false, no barrier request is sent and the sequence
/// is unchanged.
pub fn issue_stamp_with_durable(
    name: StampName,
    rendered: &str,
    apg_root: &Path,
    project: &str,
    signer: &str,
    durable: bool,
) -> Result<String> {
    if durable {
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        for response in crate::session::request(apg_root, &request)? {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "durable session barrier query failed".to_string())
                );
            }
        }
    }
    let repo = git2::Repository::discover(apg_root).with_context(|| {
        format!(
            "stamp: discovering the repository for `{}`",
            apg_root.display()
        )
    })?;
    let status = RepoStatusSource::scan(&repo)
        .capture()
        .context("stamp: capturing the worktree status")?;
    let content = WorktreeContent {
        repo: &repo,
        status: &status,
    };

    let code_paths = if matches!(
        name,
        StampName::PlanSkeleton
            | StampName::PlanPhase(_)
            | StampName::PhasePreStart(_)
            | StampName::PlanHolistic
    ) {
        relevant_set::branch_code_paths_at(apg_root)?
    } else {
        BTreeMap::new()
    };

    let sha = relevant_set::stamp_sha(name, apg_root, project, &content, &code_paths)?;
    let store = StampStore::create(apg_root)?;
    record_event(
        &store,
        &StampEvent::StampIssued {
            sha: sha.clone(),
            name: rendered.to_owned(),
            signer: signer.to_owned(),
        },
    )?;
    Ok(sha)
}
