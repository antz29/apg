//! Backlog item ↔ project integration: the helpers `project start`/`delete`/
//! `merge` use to claim, release and complete the item whose id is the project
//! name. Every helper acts on the **main checkout's** `apg/backlog/<id>.md`
//! item files — never a project worktree — and commits the one item file when
//! the queue is tracked (durable mode), leaving a gitignored (local-mode) item
//! as a branch-local edit with no commit.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::backlog::{
    BacklogItem, BacklogReason, BacklogState, complete, load_dir, unfinished_depends_on,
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

/// Claims item `id` — whose id is the project name — recording its pre-claim
/// state as its release bucket and moving it to `doing`. Refuses an item already
/// `doing` (already claimed), so a live project never claims a second time, and
/// an item whose `depends-on` list names an item not in state `done`, so a
/// blocked item is never claimed before what it waits on finishes.
/// Durable mode commits the item; local mode writes it only.
///
/// `apg project start <id>` calls this with the positional name, so a missing
/// item refuses here — wrapping `load_item`'s generic read error so the refusal
/// names the `apg/backlog/` queue and the `now` bucket the item should come
/// from, without changing `load_item`'s message for release/complete.
pub fn claim(main_apg_root: &Path, id: &str) -> Result<()> {
    let mut item = load_item(main_apg_root, id).with_context(|| {
        format!(
            "`apg project start {id}` claims backlog item `{id}` — the item id is the project name, read from the queue at `apg/backlog/{id}.md`. Fix: add it to the `now` bucket first (`apg backlog add {id} --state now`), then re-run `apg project start {id}`."
        )
    })?;
    if item.state == BacklogState::Doing {
        bail!(
            "refused: backlog item `{id}` is already claimed (state doing) at `apg/backlog/{id}.md`, so `apg project start {id}` would claim it twice. If project `{id}` is live, release it (`apg project delete {id}`); if its `apg project start` never cut a worktree, restore the item from its recorded `bucket:` line (`apg backlog move {id} <bucket>`, or to the `now` bucket with `apg backlog move {id} now`), then re-run `apg project start {id}`."
        );
    }
    let unfinished = unfinished_depends_on(&item, &load_dir(&backlog_dir(main_apg_root))?);
    if !unfinished.is_empty() {
        let named: Vec<String> = unfinished.iter().map(|dep| format!("`{dep}`")).collect();
        bail!(
            "refused: backlog item `{id}` is blocked — its `depends-on` names {} still unfinished at `apg/backlog/{id}.md`, so `apg project start {id}` would claim it too early. Fix: complete those items (`apg backlog complete <id>`), or drop the edge from its `depends-on` line (`apg backlog update {id} --no-depends-on`), then re-run `apg project start {id}`.",
            named.join(", ")
        );
    }
    item.bucket = Some(item.state);
    item.state = BacklogState::Doing;
    write_item(
        main_apg_root,
        &item,
        &format!("apg: claim backlog item `{id}`"),
    )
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

/// Releases the item whose id is the project name back to its stored release
/// bucket. A project with no claimed item is a no-op. Refuses when the item
/// records no bucket, rather than guessing a destination state. Durable mode
/// commits the item; local mode writes it only.
pub fn release(main_apg_root: &Path, project: &str) -> Result<()> {
    let Some(id) = find_linked(main_apg_root, project)? else {
        return Ok(());
    };
    let mut item = load_item(main_apg_root, &id)?;
    let Some(bucket) = item.bucket.take() else {
        bail!(
            "refused: backlog item `{id}` (project `{project}`) records no pre-claim bucket, so it cannot be released to a state. Fix: add a `bucket: <later|next|now|doing|done>` line to {}.",
            item_path(main_apg_root, &id).display()
        );
    };
    item.state = bucket;
    write_item(
        main_apg_root,
        &item,
        &format!("apg: release backlog item `{id}` from project `{project}`"),
    )
}

/// Renders item `id` as terminal (`done`, `reason: merged`) with its bucket
/// cleared — the markdown `apg project merge` lands the completed item with.
/// Reads the item; writes nothing.
pub fn terminal_markdown(main_apg_root: &Path, id: &str) -> Result<String> {
    let item = load_item(main_apg_root, id)?;
    let mut done = complete(&item, Some(BacklogReason::Merged));
    done.bucket = None;
    Ok(done.render())
}
