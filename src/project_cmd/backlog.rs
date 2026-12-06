//! Backlog item ↔ project integration: the helpers `project start`/`delete`/
//! `merge` use to claim, release and complete the single item linked to a live
//! project. Every helper acts on the **main checkout's** `apg/backlog/<id>.md`
//! item files — never a project worktree — and commits the one item file when
//! the queue is tracked (durable mode), leaving a gitignored (local-mode) item
//! as a branch-local edit with no commit.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::backlog::{BacklogItem, BacklogReason, BacklogState, complete, load_dir};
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

/// Claims item `id` for `project`: records the item's pre-claim state as its
/// release bucket, moves it to `doing` and links it to the project. Refuses an
/// item already `doing` (already claimed), so a live project never claims a
/// second time. Durable mode commits the item; local mode writes it only.
pub fn claim(main_apg_root: &Path, project: &str, id: &str) -> Result<()> {
    let mut item = load_item(main_apg_root, id)?;
    if item.state == BacklogState::Doing {
        bail!(
            "refused: backlog item `{id}` is already claimed (state doing) — release its project first."
        );
    }
    item.bucket = Some(item.state);
    item.state = BacklogState::Doing;
    item.project = Some(project.to_string());
    write_item(
        main_apg_root,
        &item,
        &format!("apg: claim backlog item `{id}` for project `{project}`"),
    )
}

/// The id of the single `doing` item linked to `project`, or `None` when no
/// item names it. More than one match is refused deterministically, listing
/// every matching id: releasing or completing the wrong item is destructive, so
/// a hand-edited double link is never guessed.
pub fn find_linked(main_apg_root: &Path, project: &str) -> Result<Option<String>> {
    let linked: Vec<String> = load_dir(&backlog_dir(main_apg_root))?
        .into_iter()
        .filter(|item| {
            item.state == BacklogState::Doing && item.project.as_deref() == Some(project)
        })
        .map(|item| item.id)
        .collect();
    match linked.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(id.clone())),
        ids => bail!(
            "refused: project `{project}` is linked to more than one `doing` backlog item ({}): refusing to guess which one to release or complete. Fix: edit the item files so exactly one `doing` item names `{project}`.",
            ids.join(", ")
        ),
    }
}

/// Releases the item linked to `project` back to its stored release bucket and
/// clears the project link. A project with no linked item is a no-op. Refuses
/// when the item records no bucket, rather than guessing a destination state.
/// Durable mode commits the item; local mode writes it only.
pub fn release(main_apg_root: &Path, project: &str) -> Result<()> {
    let Some(id) = find_linked(main_apg_root, project)? else {
        return Ok(());
    };
    let mut item = load_item(main_apg_root, &id)?;
    let Some(bucket) = item.bucket.take() else {
        bail!(
            "refused: backlog item `{id}` linked to project `{project}` records no pre-claim bucket, so it cannot be released to a state. Fix: add a `bucket: <later|next|now|doing|done>` line to {}.",
            item_path(main_apg_root, &id).display()
        );
    };
    item.state = bucket;
    item.project = None;
    write_item(
        main_apg_root,
        &item,
        &format!("apg: release backlog item `{id}` from project `{project}`"),
    )
}

/// Renders item `id` as terminal (`done`, `reason: merged`) with its bucket and
/// project link cleared — the markdown `apg project merge` lands the completed
/// item with. Reads the item; writes nothing.
pub fn terminal_markdown(main_apg_root: &Path, id: &str) -> Result<String> {
    let item = load_item(main_apg_root, id)?;
    let mut done = complete(&item, Some(BacklogReason::Merged));
    done.bucket = None;
    done.project = None;
    Ok(done.render())
}
