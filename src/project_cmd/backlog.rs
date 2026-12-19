//! Backlog item ↔ project integration: the helpers `project start`/`delete`/
//! `merge` use to claim, abandon and complete the item whose id is the project
//! name. Every helper acts on the **main checkout's** `apg/backlog/<id>.md`
//! item files — never a project worktree — and commits the one item file when
//! the queue is tracked (durable mode), leaving a gitignored (local-mode) item
//! as a branch-local edit with no commit.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::backlog::types::BacklogType;
use crate::backlog::{
    BacklogItem, BacklogReason, BacklogState, DoingStatus, complete, legacy_doing_ids, load_dir,
    move_item, unfinished_depends_on,
};
use crate::git;
use crate::specs;

/// The main checkout's backlog item directory: `<main_apg_root>/backlog`.
fn backlog_dir(main_apg_root: &Path) -> PathBuf {
    main_apg_root.join("backlog")
}

/// The absolute path of item `id`: `<main_apg_root>/backlog/<id>.md`. The id is
/// the file name; callers with an untrusted id go through [`load_item`], which
/// validates it.
pub fn item_path(main_apg_root: &Path, id: &str) -> PathBuf {
    backlog_dir(main_apg_root).join(format!("{id}.md"))
}

/// The checkout-relative path of item `id` (`apg/backlog/<id>.md`), the form
/// `git2::Index::add_frombuffer` stages in the merge commit.
pub fn item_rel(id: &str) -> PathBuf {
    PathBuf::from(specs::LAYOUT)
        .join("backlog")
        .join(format!("{id}.md"))
}

/// Refuses an id that is not a single, traversal-free file stem: the id is the
/// item file name, so it must stay inside `apg/backlog/`.
fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        bail!("invalid backlog item id `{id}`");
    }
    Ok(())
}

/// Reads and parses exactly the `apg/backlog/<id>.md` item file.
fn load_item(main_apg_root: &Path, id: &str) -> Result<BacklogItem> {
    validate_id(id)?;
    let path = item_path(main_apg_root, id);
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("reading the backlog item `{}`", path.display()))?;
    BacklogItem::parse(&path, &content)
        .with_context(|| format!("parsing the backlog item `{}`", path.display()))
}

/// Writes `item` to its own item file. When the path is tracked (durable mode)
/// the write makes exactly one local commit; a gitignored path (local mode) is
/// written without a commit.
fn write_item(main_apg_root: &Path, item: &BacklogItem, msg: &str) -> Result<()> {
    let path = item_path(main_apg_root, &item.id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating the backlog directory `{}`", parent.display()))?;
    }
    std::fs::write(&path, item.render())
        .with_context(|| format!("writing the backlog item `{}`", path.display()))?;
    if !git::path_is_ignored(main_apg_root, &path) {
        git::commit_file(main_apg_root, &path, msg)?;
    }
    Ok(())
}

/// Runs `action` inside the main checkout's blocking exclusive spec lock — the
/// shared doing-slot critical section that holds the `doing.active` count read
/// and the queue/registry write of `apg project start`, `apg project delete`,
/// `apg backlog block` and `apg backlog unblock`. The lock is reentrant
/// in-process, so a caller that already holds it re-enters via the shared guard.
pub fn with_doing_slot<T>(main_apg_root: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    let _lock = crate::artifacts::acquire_spec_lock(main_apg_root)?;
    action()
}

/// Refuses while another item is `doing.active`: the single-active slot guard
/// `apg project start`, `apg project delete`, `apg backlog block` and
/// `apg backlog unblock` call inside [`with_doing_slot`]. Loads the main
/// checkout's `apg/backlog/` item files; an item other than `except_id` that is
/// `doing.active` refuses naming its id, its owning session and its worktree
/// from the main checkout's registry row (`none` when the owner is unrecorded,
/// an unregistered note when the registry or row is absent). Zero
/// `doing.active` items (or only `except_id`) returns `Ok`.
pub fn refuse_other_active(main_apg_root: &Path, except_id: &str) -> Result<()> {
    let items = load_dir(&backlog_dir(main_apg_root))?;
    let Some(active) = items.iter().find(|item| {
        item.id.as_str() != except_id
            && item.state == BacklogState::Doing
            && item.effective_doing_status() == DoingStatus::Active
    }) else {
        return Ok(());
    };
    let main_root = main_apg_root.parent().unwrap_or(main_apg_root);
    let registry_path = crate::registry::registry_path(main_root);
    let exists = registry_path
        .try_exists()
        .with_context(|| format!("reading the project registry `{}`", registry_path.display()))?;
    let row = if exists {
        crate::registry::Registry::open_read_only(&registry_path)?.get(&active.id)?
    } else {
        None
    };
    let (owner, worktree) = match &row {
        Some(entry) => (
            entry.owner.clone().unwrap_or_else(|| "none".to_string()),
            entry.worktree.display().to_string(),
        ),
        None => ("none".to_string(), "unregistered".to_string()),
    };
    bail!(
        "refused: backlog item `{}` is `doing.active` — a checkout holds at most one `doing.active` item (owning session: {owner}, worktree: {worktree}). Fix: wait for it to finish, or `apg backlog block {}` to free the slot, then re-run.",
        active.id,
        active.id
    );
}

/// Claims item `id` — whose id is the project name — moving it to `doing` with
/// the `doing.active` sub-state (clearing any blocked record). Runs inside
/// [`with_doing_slot`] and refuses via [`refuse_other_active`] while another
/// item is `doing.active`, before any write. Refuses an item in `done` (`done`
/// is terminal) and an item already `doing` (already claimed), so a live
/// project never claims a second time, and an item whose `depends-on` list
/// names an item not in state `done`, so a blocked item is never claimed
/// before what it waits on finishes.
/// A legacy two-doing queue — two or more `doing` items with no explicit
/// sub-state — refuses first, before the `done`/already-claimed/dependency/
/// other-active checks and before any write, naming every legacy id and the
/// fix.
/// Durable mode commits the item; local mode writes it only.
///
/// `apg project start <id>` calls this with the positional name, so a missing
/// item refuses here — wrapping `load_item`'s generic read error so the refusal
/// names the `apg/backlog/` queue and the `now` bucket the item should come
/// from, without changing `load_item`'s message for abandon/complete.
pub fn claim(main_apg_root: &Path, id: &str) -> Result<()> {
    with_doing_slot(main_apg_root, || {
        let mut item = load_item(main_apg_root, id).with_context(|| {
            format!(
                "`apg project start {id}` claims backlog item `{id}` — the item id is the project name, read from the queue at `apg/backlog/{id}.md`. Fix: add it to the `now` bucket first (`apg backlog add {id} --kind <stem> --state now`), then re-run `apg project start {id}`."
            )
        })?;
        let main_items = load_dir(&backlog_dir(main_apg_root))?;
        let legacy = legacy_doing_ids(&main_items);
        if legacy.len() >= 2 {
            let named: Vec<String> = legacy
                .iter()
                .map(|legacy_id| format!("`{legacy_id}` (`apg/backlog/{legacy_id}.md`)"))
                .collect();
            bail!(
                "refused: the main checkout's backlog queue has two or more `doing` items with no explicit sub-state (each reads as `doing.active`): {} — a checkout holds at most one `doing.active` item. Fix: declare each item's sub-state explicitly in its `apg/backlog/<id>.md` file so at most one is active, or abandon the extra project with `apg project delete <id>` (its item lands `done` with reason `dropped`; a fresh claim needs a fresh item: `apg backlog add <new-id> --kind <stem> --state now`, then `apg project start <new-id>`), then re-run `apg project start {id}`.",
                named.join(", ")
            );
        }
        if item.state == BacklogState::Done {
            bail!(
                "refused: backlog item `{id}` is in `done`, and `done` is terminal — keep it finished, or add a new item with `apg backlog add <new-id> --kind <stem> --body <text>`."
            );
        }
        if item.state == BacklogState::Doing {
            bail!(
                "refused: backlog item `{id}` is already claimed (state doing) at `apg/backlog/{id}.md` by project `{id}`, so `apg project start {id}` would claim it twice. If project `{id}` is live, abandon it (`apg project delete {id}`) — its item lands `done` with reason `dropped`, and `done` is terminal, so a fresh claim needs a fresh item (`apg backlog add <new-id> --kind <stem> --state now`, then `apg project start <new-id>`); if its `apg project start` never cut a worktree, move the item out of `doing` (`apg backlog move {id} now`), then re-run `apg project start {id}`."
            );
        }
        let unfinished = unfinished_depends_on(&item, &main_items);
        if !unfinished.is_empty() {
            let named: Vec<String> = unfinished.iter().map(|dep| format!("`{dep}`")).collect();
            bail!(
                "refused: backlog item `{id}` is blocked — its `depends-on` names {} still unfinished at `apg/backlog/{id}.md`, so `apg project start {id}` would claim it too early. Fix: complete those items (`apg backlog complete <id>`), or drop the edge from its `depends-on` line (`apg backlog update {id} --no-depends-on`), then re-run `apg project start {id}`.",
                named.join(", ")
            );
        }
        refuse_other_active(main_apg_root, id)?;
        item.state = BacklogState::Doing;
        item.substate = Some(DoingStatus::Active);
        item.blocked_reason = None;
        write_item(
            main_apg_root,
            &item,
            &format!("apg: claim backlog item `{id}`"),
        )
    })
}

/// The id of the `doing` item whose id is the project name, or `None` when no
/// such item is claimed. The item id is the project identity, so at most one
/// item can match.
pub fn find_linked(main_apg_root: &Path, project: &str) -> Result<Option<String>> {
    Ok(load_dir(&backlog_dir(main_apg_root))?
        .into_iter()
        .find(|item| item.state == BacklogState::Doing && item.id == project)
        .map(|item| item.id))
}

/// The merge gate: refuses a project whose linked `doing` item may not land by
/// `apg project merge`. The item's sub-state must be `doing.active` (an absent
/// sub-state reads as active) — a `doing.blocked` item is refused with the
/// project, item, sub-state and `apg backlog unblock <id>` fix. The item's
/// `kind` must name a definition in `types` whose `merge` is `true`; an absent
/// kind, a kind with no definition, and a `merge: false` definition (a spike)
/// are each refused with the project, item, kind and fix. Reads nothing from
/// `apg/types/` — the definition set is the caller's, built from the main
/// checkout — so this stays a resolve-and-check.
/// `project_merge_at` refuses a missing or other-state linked item before
/// calling this, so the `None` arm is unreachable in the merge path and returns
/// `Ok` rather than duplicating that refusal.
pub fn merging_kind(
    main_apg_root: &Path,
    project: &str,
    types: &HashMap<String, BacklogType>,
) -> Result<()> {
    let Some(id) = find_linked(main_apg_root, project)? else {
        return Ok(());
    };
    let item = load_item(main_apg_root, &id)?;
    if item.effective_doing_status() == DoingStatus::Blocked {
        bail!(
            "refused: backlog item `{id}` (project `{project}`) is `doing.blocked` — only a `doing.active` item may land through `apg project merge {project}`. Fix: unblock it (`apg backlog unblock {id}`), then re-run `apg project merge {project}`."
        );
    }
    let Some(kind) = item.kind.as_deref() else {
        bail!(
            "refused: backlog item `{id}` (project `{project}`) names no kind — `apg/backlog/{id}.md` has no `kind:` line, and every item must name a type definition before `apg project merge {project}` can land it. Fix: set one (`apg backlog update {id} --kind <stem>`), then re-run `apg project merge {project}`."
        );
    };
    let Some(definition) = types.get(kind) else {
        bail!(
            "refused: backlog item `{id}` (project `{project}`) names kind `{kind}`, which has no definition in the main checkout's `apg/types/` directory (no `{kind}.md`). Fix: add `apg/types/{kind}.md` (front-matter `merge: true` or `merge: false`), or change the item's kind (`apg backlog update {id} --kind <stem>`), then re-run `apg project merge {project}`."
        );
    };
    if !definition.merge {
        bail!(
            "refused: backlog item `{id}` (project `{project}`) is kind `{kind}`, whose definition (`apg/types/{kind}.md`) is `merge: false` — an item of that kind reaches `done` through `apg backlog complete {id}` alone and never `apg project merge {project}`. Fix: complete it (`apg backlog complete {id} --dropped`), or change its kind to a merging one (`apg backlog update {id} --kind <stem>`)."
        );
    }
    Ok(())
}

/// Abandons the linked `doing` item whose id is the project name: lands it
/// terminal (`done`, `reason: dropped`), never back in a queue state. An
/// absent item or an already-terminal one leaves the queue untouched (a no-op,
/// no commit). Durable mode commits the item; local mode writes it only.
pub fn abandon(main_apg_root: &Path, project: &str) -> Result<()> {
    let Some(id) = find_linked(main_apg_root, project)? else {
        return Ok(());
    };
    let item = load_item(main_apg_root, &id)?;
    let done = complete(&item, Some(BacklogReason::Dropped));
    write_item(
        main_apg_root,
        &done,
        &format!("apg: abandon backlog item `{id}` from project `{project}`"),
    )
}

/// Requeues the linked `doing` item whose id is the project name into the named
/// pre-start bucket (`now`, `next` or `later`) — the explicit `--requeue`
/// destination of `apg project delete`. The item keeps its body, kind and
/// `depends-on` list and is placed at the end of the destination bucket; its
/// completion reason, doing sub-state and blocked record are cleared, so
/// `apg project start <id>` can claim it again. Refuses any destination other
/// than the pre-start buckets before touching the item. An absent item, or one
/// not in `doing` (terminal), leaves the queue untouched (a no-op, no commit).
/// Durable mode commits the item; local mode writes it only.
pub fn requeue(main_apg_root: &Path, project: &str, destination: BacklogState) -> Result<()> {
    if !matches!(
        destination,
        BacklogState::Now | BacklogState::Next | BacklogState::Later
    ) {
        bail!(
            "refused: `--requeue` accepts only the pre-start buckets `now`, `next` and `later` (got `{}`). Fix: choose one of `now`, `next` or `later`.",
            destination.as_str()
        );
    }
    let Some(id) = find_linked(main_apg_root, project)? else {
        return Ok(());
    };
    let item = load_item(main_apg_root, &id)?;
    let items = load_dir(&backlog_dir(main_apg_root))?;
    let prev = items
        .iter()
        .filter(|other| other.state == destination && other.id != id)
        .map(|other| other.rank)
        .max();
    let mut requeued = move_item(&item, destination, prev, None);
    requeued.reason = None;
    requeued.substate = None;
    requeued.blocked_reason = None;
    write_item(
        main_apg_root,
        &requeued,
        &format!("apg: requeue backlog item `{id}` from project `{project}`"),
    )
}

/// Renders item `id` as terminal (`done`, `reason: merged`) — the markdown
/// `apg project merge` lands the completed item with. Reads the item; writes
/// nothing.
pub fn terminal_markdown(main_apg_root: &Path, id: &str) -> Result<String> {
    let item = load_item(main_apg_root, id)?;
    let done = complete(&item, Some(BacklogReason::Merged));
    Ok(done.render())
}
