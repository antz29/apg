//! The in-memory backlog command core.
//!
//! Backlog verb decisions run as pure functions over in-memory
//! [`super::BacklogItem`] lists and the [`super::BacklogStore`] seam, with no
//! filesystem, git or database I/O.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};

use super::{
    BacklogItem, BacklogReason, BacklogState, BlockedReason, DoingStatus, complete,
    legacy_doing_ids, move_item, ordered, promote, sparse_rank_between, unfinished_depends_on,
};

/// The five queue states in board order: the local decoding set for the wire
/// words [`BacklogState::as_str`] renders.
const STATES: [BacklogState; 5] = [
    BacklogState::Later,
    BacklogState::Next,
    BacklogState::Now,
    BacklogState::Doing,
    BacklogState::Done,
];

/// The decoded `apg backlog <sub>` verb word: the fifteen queue subcommands
/// [`cmd_backlog`](crate::backlog_cmd::cmd_backlog) dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BacklogVerb {
    Add,
    Move,
    Rm,
    Update,
    List,
    Board,
    Promote,
    Complete,
    Block,
    Unblock,
    Archive,
    Prune,
    Sync,
    Rebuild,
    Lint,
}

/// Decodes a backlog subcommand word into its [`BacklogVerb`], refusing an
/// unknown one with the CLI's refusal text. Purely in-memory.
pub fn verb_for(word: &str) -> Result<BacklogVerb> {
    Ok(match word {
        "add" => BacklogVerb::Add,
        "move" => BacklogVerb::Move,
        "rm" => BacklogVerb::Rm,
        "update" => BacklogVerb::Update,
        "list" => BacklogVerb::List,
        "board" => BacklogVerb::Board,
        "promote" => BacklogVerb::Promote,
        "complete" => BacklogVerb::Complete,
        "block" => BacklogVerb::Block,
        "unblock" => BacklogVerb::Unblock,
        "archive" => BacklogVerb::Archive,
        "prune" => BacklogVerb::Prune,
        "sync" => BacklogVerb::Sync,
        "rebuild" => BacklogVerb::Rebuild,
        "lint" => BacklogVerb::Lint,
        other => bail!("unknown apg backlog subcommand: {other}"),
    })
}

/// Refuses an id that is not a single, traversal-free file stem: the id is the
/// item file name, so it must stay inside `apg/backlog/`.
pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        bail!("invalid backlog item id `{id}`");
    }
    Ok(())
}

/// Decodes a queue-state wire word through the public [`BacklogState::as_str`]
/// rendering, refusing an unknown one.
pub fn parse_state(word: &str) -> Result<BacklogState> {
    STATES
        .into_iter()
        .find(|state| state.as_str() == word)
        .with_context(|| {
            format!("unknown backlog state `{word}` (expected later|next|now|doing|done)")
        })
}

/// The refusal for a destination a queue verb may not write directly: only `apg
/// project start <id>` moves an item into `doing`, and only a recorded reason
/// (through `apg backlog complete <id> --merged|--dropped`) lands one in `done`.
/// Returns `None` when the destination is allowed, so each verb keeps its own
/// control flow.
pub fn doing_requires_claim(
    id: &str,
    state: BacklogState,
    reason: Option<BacklogReason>,
) -> Option<anyhow::Error> {
    match state {
        BacklogState::Doing => Some(anyhow!(
            "refused: `doing` is a claim-only destination — run `apg project start {id}` to claim item `{id}` (an item's id is its project name) and move it into `doing`."
        )),
        BacklogState::Done if reason.is_none() => Some(anyhow!(
            "refused: `done` requires a recorded reason — run `apg backlog complete {id} --merged|--dropped` to land item `{id}` in `done`."
        )),
        _ => None,
    }
}

/// The pure `apg backlog rm` decision over the queue `all`: refuses while
/// another item's `depends_on` still names `id`, naming each dependent, so a
/// delete never leaves a dangling dependency. Purely in-memory.
pub fn rm_decision(id: &str, all: &[BacklogItem]) -> Result<()> {
    let dependents = dependents_of(id, all);
    if !dependents.is_empty() {
        let named: Vec<String> = dependents.iter().map(|dep| format!("`{dep}`")).collect();
        bail!(
            "the backlog item `{id}` is a dependency of {} — clear those `depends-on` entries first",
            named.join(", ")
        );
    }
    Ok(())
}

/// The cycle that giving item `id` the dependency list `depends_on` would
/// create over the rest of the queue `all`, or `None` when the proposal keeps
/// the queue acyclic.
///
/// `depends_on` *replaces* any list `all` holds for `id`; every other item
/// contributes its own `depends_on` edges. The breadth-first walk starts at
/// `id`'s proposed ids and follows each item's list in file order, so the same
/// queue always yields the same path. The returned path names the cycle's ids
/// in order with `id` first and last: a self-edge reads `[id, id]`, and
/// `a → b → a` reads `[a, b, a]`.
///
/// An id naming no item is ignored: a dangling dependency is [`super::lint`]'s
/// business, never a cycle. Purely in-memory.
pub fn dependency_cycle(
    id: &str,
    depends_on: &[String],
    all: &[BacklogItem],
) -> Option<Vec<String>> {
    if depends_on.iter().any(|dep| dep == id) {
        return Some(vec![id.to_string(), id.to_string()]);
    }

    // Walk from the proposed ids back to `id`, remembering each node's first
    // discoverer so the closing path can be rebuilt.
    let mut parent: HashMap<&str, &str> = HashMap::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    for dep in depends_on {
        parent.insert(dep, id);
        queue.push_back(dep);
    }
    while let Some(cur) = queue.pop_front() {
        let next_ids = all
            .iter()
            .find(|item| item.id == cur)
            .map(|item| item.depends_on.as_slice())
            .unwrap_or(&[]);
        for next in next_ids {
            if next == id {
                // Rebuild `id → … → cur` through the discoverers, then close.
                let mut chain = vec![cur];
                let mut node = cur;
                while let Some(&prev) = parent.get(node)
                    && prev != id
                {
                    chain.push(prev);
                    node = prev;
                }
                chain.reverse();
                let mut path = vec![id.to_string()];
                path.extend(chain.into_iter().map(str::to_string));
                path.push(id.to_string());
                return Some(path);
            }
            if !parent.contains_key(next.as_str()) {
                parent.insert(next, cur);
                queue.push_back(next);
            }
        }
    }
    None
}

/// The ids of the items in `all` whose `depends_on` names `id`, in queue order
/// (the order of `all`) and repeats included.
///
/// An id naming no item, or no item naming it, yields an empty list. Purely
/// in-memory: this is the reverse of [`BacklogItem::depends_on`], what `rm`
/// consults to refuse deleting an item another item waits on.
pub fn dependents_of(id: &str, all: &[BacklogItem]) -> Vec<String> {
    all.iter()
        .filter(|item| item.depends_on.iter().any(|dep| dep == id))
        .map(|item| item.id.clone())
        .collect()
}

/// Refuses giving item `id` the dependency list `depends_on` when it names
/// `id` itself or when the list would close a cycle over the rest of the queue
/// `all`, naming the offending ids.
///
/// `depends_on` *replaces* any list `all` holds for `id`. An id naming no item
/// is not refused here: a dangling dependency is [`super::lint`]'s business,
/// never a write refusal. Purely in-memory.
pub fn validate_depends_on(id: &str, depends_on: &[String], all: &[BacklogItem]) -> Result<()> {
    let Some(path) = dependency_cycle(id, depends_on, all) else {
        return Ok(());
    };
    if path.len() == 2 {
        bail!("the backlog item `{id}` cannot depend on itself");
    }
    bail!(
        "the backlog item `{id}` would form a dependency cycle: {}",
        path.join(" -> ")
    );
}

/// Parses a `depends-on` front-matter value into the ids it names: a
/// comma-separated list whose entries are trimmed and kept in file order,
/// repeats included. An empty entry (a blank value or a doubled, leading or
/// trailing comma) is refused, naming the item label `item` and the value.
pub fn parse_depends_on(item: &str, value: &str) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for token in value.split(',') {
        let id = token.trim();
        if id.is_empty() {
            bail!("the backlog item `{item}` has an empty `depends-on` id in `{value}`");
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

/// The pure `apg backlog add` decision over the queue `all`: refuses an
/// undefined kind, a duplicate id, a claim-only or reason-less `done`
/// destination, and a self/cyclic `depends_on` list, then returns the new item
/// with its explicit `rank` or the sparse slot past its destination bucket's
/// last rank.
///
/// `defined_kinds` is the set of stems under `types_dir`; `types_dir` is used
/// only to name the directory in the undefined-kind refusal. Purely in-memory.
#[allow(clippy::too_many_arguments)]
pub fn add_decision(
    id: &str,
    kind: &str,
    body: &str,
    state: BacklogState,
    rank: Option<i64>,
    depends_on: &[String],
    defined_kinds: &HashSet<String>,
    types_dir: &Path,
    all: &[BacklogItem],
) -> Result<BacklogItem> {
    if !defined_kinds.contains(kind) {
        bail!(
            "no `{kind}` type definition in the backlog types directory `{}`",
            types_dir.display()
        );
    }
    if all.iter().any(|item| item.id == id) {
        bail!("backlog item `{id}` already exists");
    }
    if let Some(err) = doing_requires_claim(id, state, None) {
        return Err(err);
    }
    validate_depends_on(id, depends_on, all)?;
    let rank = match rank {
        Some(rank) => rank,
        None => {
            let last = all
                .iter()
                .filter(|item| item.state == state)
                .map(|item| item.rank)
                .max();
            sparse_rank_between(last, None)
        }
    };
    Ok(BacklogItem {
        id: id.to_string(),
        state,
        rank,
        body: body.to_string(),
        reason: None,
        depends_on: depends_on.to_vec(),
        kind: Some(kind.to_string()),
        ..Default::default()
    })
}

/// The pure `apg backlog move` decision over the queue `all`: refuses an
/// unknown id, a terminal `done` source, a claim-only or reason-less `done`
/// destination, and a `before`/`after` neighbour absent from the destination
/// bucket, then returns the moved item with its sparse rank between that
/// bucket's neighbours.
///
/// `before` names the destination-bucket neighbour to place the move before
/// and `after` the one to place it after; `before` wins when both are given,
/// and neither appends past the bucket's last item. Purely in-memory.
pub fn move_decision(
    id: &str,
    state: BacklogState,
    before: Option<&str>,
    after: Option<&str>,
    all: &[BacklogItem],
) -> Result<BacklogItem> {
    let item = all
        .iter()
        .find(|item| item.id.as_str() == id)
        .cloned()
        .with_context(|| format!("backlog item `{id}` not found"))?;
    if item.state == BacklogState::Done {
        bail!(
            "refused: backlog item `{id}` is in `done`, and `done` is terminal — keep it finished, or add a new item with `apg backlog add <new-id> --kind <stem> --body <text>`."
        );
    }
    if let Some(err) = doing_requires_claim(id, state, item.reason) {
        return Err(err);
    }
    // The destination bucket in queue order, excluding the item being moved.
    let dest: Vec<&BacklogItem> = ordered(all)
        .into_iter()
        .filter(|other| other.state == state && other.id.as_str() != id)
        .collect();
    let (prev, next) = if let Some(before) = before {
        let pos = dest
            .iter()
            .position(|other| other.id == before)
            .ok_or_else(|| {
                anyhow!(
                    "no `{}` item `{before}` to place the move before",
                    state.as_str()
                )
            })?;
        (
            pos.checked_sub(1).map(|i| dest[i].rank),
            Some(dest[pos].rank),
        )
    } else if let Some(after) = after {
        let pos = dest
            .iter()
            .position(|other| other.id == after)
            .ok_or_else(|| {
                anyhow!(
                    "no `{}` item `{after}` to place the move after",
                    state.as_str()
                )
            })?;
        (
            Some(dest[pos].rank),
            dest.get(pos + 1).map(|other| other.rank),
        )
    } else {
        (dest.last().map(|other| other.rank), None)
    };
    Ok(move_item(&item, state, prev, next))
}

/// The pure `apg backlog update` decision over the queue `all`: finds item
/// `id`, refuses an undefined `kind`, a `state` leaving a terminal `done` item,
/// and a claim-only `doing` or reason-less `done` destination, replaces the
/// item's kind, body, state, rank and `depends_on` list only where supplied,
/// and refuses a `depends_on` list that would close a cycle.
///
/// `depends_on` replaces the existing list when `Some` (an empty list clears
/// it) and leaves it in place when `None`. `defined_kinds` is the set of stems
/// under `types_dir`; `types_dir` is used only to name the directory in the
/// undefined-kind refusal. Purely in-memory.
#[allow(clippy::too_many_arguments)]
pub fn update_decision(
    id: &str,
    kind: Option<&str>,
    body: Option<&str>,
    state: Option<&str>,
    rank: Option<&str>,
    depends_on: Option<&[String]>,
    defined_kinds: &HashSet<String>,
    types_dir: &Path,
    all: &[BacklogItem],
) -> Result<BacklogItem> {
    let mut item = all
        .iter()
        .find(|item| item.id.as_str() == id)
        .cloned()
        .with_context(|| format!("backlog item `{id}` not found"))?;
    if let Some(kind) = kind {
        if !defined_kinds.contains(kind) {
            bail!(
                "no `{kind}` type definition in the backlog types directory `{}`",
                types_dir.display()
            );
        }
        item.kind = Some(kind.to_string());
    }
    if let Some(body) = body {
        item.body = body.to_string();
    }
    if let Some(word) = state {
        let state = parse_state(word)?;
        if item.state == BacklogState::Done && state != BacklogState::Done {
            bail!(
                "refused: backlog item `{id}` is in `done`, and `done` is terminal — keep it finished, or add a new item with `apg backlog add <new-id> --kind <stem> --body <text>`."
            );
        }
        if let Some(err) = doing_requires_claim(id, state, item.reason) {
            return Err(err);
        }
        item.state = state;
    }
    if let Some(raw) = rank {
        item.rank = raw
            .parse::<i64>()
            .with_context(|| format!("invalid --rank `{raw}`"))?;
    }
    if let Some(depends_on) = depends_on {
        item.depends_on = depends_on.to_vec();
    }
    validate_depends_on(&item.id, &item.depends_on, all)?;
    Ok(item)
}

/// The pure `apg backlog promote` decision over the queue `all`: finds item
/// `id`, refuses a terminal `done` source, advances the item one state along
/// the queue, and refuses a claim-only `doing` or reason-less `done`
/// destination. Purely in-memory.
pub fn promote_decision(id: &str, all: &[BacklogItem]) -> Result<BacklogItem> {
    let item = all
        .iter()
        .find(|item| item.id.as_str() == id)
        .cloned()
        .with_context(|| format!("backlog item `{id}` not found"))?;
    if item.state == BacklogState::Done {
        bail!(
            "refused: backlog item `{id}` is in `done`, and `done` is terminal — keep it finished, or add a new item with `apg backlog add <new-id> --kind <stem> --body <text>`."
        );
    }
    let promoted = promote(&item);
    if let Some(err) = doing_requires_claim(id, promoted.state, item.reason) {
        return Err(err);
    }
    Ok(promoted)
}

/// The pure `apg backlog complete` decision over `item`: refuses an absent
/// completion reason and a `--merged` completion of a kind whose definition is
/// `merge: false` (the verb passes that read-in fact as `non_merging_kind`),
/// naming the `--dropped` path, then lands the item in `done` with the reason
/// recorded. Purely in-memory.
pub fn complete_decision(
    item: &BacklogItem,
    reason: Option<BacklogReason>,
    non_merging_kind: bool,
) -> Result<BacklogItem> {
    let Some(reason) = reason else {
        bail!(
            "usage: apg backlog complete <id> --merged|--dropped (exactly one completion reason is required)"
        );
    };
    if reason == BacklogReason::Merged
        && non_merging_kind
        && let Some(kind) = item.kind.as_deref()
    {
        let id = &item.id;
        bail!(
            "refused: backlog item `{id}` is kind `{kind}`, whose definition (`apg/types/{kind}.md`) is `merge: false` — complete it with `apg backlog complete {id} --dropped` instead of `--merged`."
        );
    }
    Ok(complete(item, Some(reason)))
}

/// The pure `apg backlog block` decision over the queue `all`: finds item
/// `id`, refuses an item that is not `doing`, and records the blocked
/// sub-state with either the explicit `--reason` text or the dependency-blocked
/// marker when an unfinished `depends-on` exists. A supplied `--reason` that is
/// empty or spans more than one line is refused, and a `doing` item with
/// neither an explicit reason nor an unfinished dependency is refused.
///
/// `reason` is the `--reason` flag's raw value when supplied (`Some("")` for a
/// valueless flag) and `None` when the flag is absent. Purely in-memory.
pub fn block_decision(id: &str, reason: Option<&str>, all: &[BacklogItem]) -> Result<BacklogItem> {
    let item = all
        .iter()
        .find(|item| item.id.as_str() == id)
        .cloned()
        .with_context(|| format!("backlog item `{id}` not found"))?;
    if item.state != BacklogState::Doing {
        bail!(
            "refused: backlog item `{id}` is {}, not `doing` — only a `doing` item can be blocked",
            item.state.as_str()
        );
    }
    let reason = match reason {
        Some(text) if !text.is_empty() && !text.contains('\n') => Some(text),
        None => None,
        Some(_) => bail!("--reason requires a non-empty single-line text"),
    };
    let blocked_reason = match reason {
        Some(text) => BlockedReason::Explicit(text.to_string()),
        None => {
            if unfinished_depends_on(&item, all).is_empty() {
                bail!(
                    "refused: backlog item `{id}` has no unfinished `depends-on` and no `--reason <text>` — pass --reason <text> to block it explicitly"
                );
            }
            BlockedReason::Dependency
        }
    };
    Ok(BacklogItem {
        substate: Some(DoingStatus::Blocked),
        blocked_reason: Some(blocked_reason),
        ..item
    })
}

/// The pure `apg backlog unblock` decision over the queue `all`: refuses first
/// when two or more legacy sub-state-less `doing` items are present (naming
/// each id with its item file and the fix), finds item `id`, refuses an item
/// that is not `doing.blocked` (naming a legacy `doing` item as
/// `doing.active`), consults the injected `check_active_slot` guard — the
/// verb-level single-active-slot guard between the pure checks — and refuses
/// while an unfinished `depends-on` exists, naming each id. It changes only the
/// sub-state inside `doing`: the state, claim and worktree stay untouched, and
/// on success the item records `substate: active` with the blocked record
/// cleared. Purely in-memory.
pub fn unblock_decision(
    id: &str,
    all: &[BacklogItem],
    check_active_slot: impl FnOnce() -> Result<()>,
) -> Result<BacklogItem> {
    let legacy = legacy_doing_ids(all);
    if legacy.len() >= 2 {
        let named: Vec<String> = legacy
            .iter()
            .map(|id| format!("`{id}` (`apg/backlog/{id}.md`)"))
            .collect();
        bail!(
            "refused: the main checkout's backlog queue has two or more `doing` items with no explicit sub-state (each reads as `doing.active`): {} — a checkout holds at most one `doing.active` item. Fix: declare each item's sub-state explicitly in its `apg/backlog/<id>.md` file so at most one is active, or abandon the extra project with `apg project delete <id>` (its item lands `done` with reason `dropped`; a fresh claim needs a fresh item: `apg backlog add <new-id> --kind <stem> --state now`, then `apg project start <new-id>`), then re-run `apg backlog unblock {id}`.",
            named.join(", ")
        );
    }
    let item = all
        .iter()
        .find(|item| item.id.as_str() == id)
        .cloned()
        .with_context(|| format!("backlog item `{id}` not found"))?;
    if item.state != BacklogState::Doing || item.effective_doing_status() != DoingStatus::Blocked {
        bail!(
            "refused: backlog item `{id}` is {}, not `doing.blocked` — only a `doing.blocked` item can be unblocked",
            if item.state == BacklogState::Doing {
                "doing.active"
            } else {
                item.state.as_str()
            }
        );
    }
    check_active_slot()?;
    let unfinished = unfinished_depends_on(&item, all);
    if !unfinished.is_empty() {
        bail!(
            "refused: backlog item `{id}` has unfinished dependencies: {}",
            unfinished.join(", ")
        );
    }
    Ok(BacklogItem {
        substate: Some(DoingStatus::Active),
        blocked_reason: None,
        ..item
    })
}
