//! `apg backlog` — the main-checkout backlog queue CLI.
//!
//! A thin front-end over the store/ordering/index/mode/lint public API in
//! [`crate::backlog`]. Every mutation rewrites only the affected
//! `apg/backlog/<id>.md` item file (the source of truth) and re-derives the
//! disposable `apg/.trans/backlog.db` index; `list`/`board` take the queue
//! lock and read the item files through the store seam
//! ([`crate::backlog::BacklogStore::load_dir`]) without materialising the
//! index, so a pulled or hand-edited item appears on the next read without a
//! manual rebuild. The derived index is materialised by the mutating verbs,
//! `sync` and `rebuild`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::artifacts::parse_args;
use crate::backlog::command::{BacklogVerb, verb_for};
use crate::backlog::store::FsBacklogStore;
use crate::backlog::{
    BacklogItem, BacklogReason, BacklogState, BacklogStore, LintFinding, index_path,
    open_healing_gated, ordered, parse_depends_on, render_board, render_list, types,
};

/// `apg backlog <sub> …` — the queue CLI dispatch.
pub fn cmd_backlog(args: &[String]) -> Result<()> {
    let Some(sub) = args.first().map(String::as_str) else {
        bail!(
            "usage: apg backlog <add|move|rm|update|list|board|promote|complete|block|unblock|archive|prune|sync|rebuild|lint> …"
        );
    };
    let rest = &args[1..];
    match verb_for(sub)? {
        BacklogVerb::Add => backlog_add(rest),
        BacklogVerb::Move => backlog_move(rest),
        BacklogVerb::Rm => backlog_rm(rest),
        BacklogVerb::Update => backlog_update(rest),
        BacklogVerb::List => backlog_list(rest),
        BacklogVerb::Board => backlog_board(rest),
        BacklogVerb::Promote => backlog_promote(rest),
        BacklogVerb::Complete => backlog_complete(rest),
        BacklogVerb::Block => backlog_block(rest),
        BacklogVerb::Unblock => backlog_unblock(rest),
        BacklogVerb::Archive => backlog_archive(rest),
        BacklogVerb::Prune => backlog_prune(rest),
        BacklogVerb::Sync => backlog_sync(rest),
        BacklogVerb::Rebuild => backlog_rebuild(rest),
        BacklogVerb::Lint => backlog_lint(rest),
    }
}

/// The resolved queue locations: the layout root, its `apg/backlog/` item
/// directory, the derived `apg/.trans/backlog.db` index path, and the real
/// backlog store over that item directory.
struct Queue {
    apg_root: PathBuf,
    dir: PathBuf,
    index: PathBuf,
    /// The backlog store seam over the queue's `apg/backlog/` item directory.
    store: FsBacklogStore,
}

impl Queue {
    /// Resolves the queue from the checkout the process runs in (walk-up
    /// layout discovery), the same root the other `apg` verbs use.
    fn resolve() -> Result<Queue> {
        let apg_root = crate::plan_cmd::require_apg_root()?;
        let dir = apg_root.join("backlog");
        let index = index_path(apg_root.parent().unwrap_or(apg_root.as_path()));
        let store = FsBacklogStore::new(dir.clone());
        Ok(Queue {
            apg_root,
            dir,
            index,
            store,
        })
    }

    /// The main checkout root (the `apg/` layout's parent), the root the lint's
    /// live-project registry and the derived index both live under.
    fn checkout_root(&self) -> &Path {
        self.apg_root.parent().unwrap_or(self.apg_root.as_path())
    }
}

/// Decodes a queue-state wire word through the public [`BacklogState::as_str`]
/// rendering, refusing an unknown one. Delegates to the in-memory command
/// core's decision.
fn parse_state(word: &str) -> Result<BacklogState> {
    crate::backlog::command::parse_state(word)
}

/// Refuses an id that is not a single, traversal-free file stem: the id is the
/// item file name, so it must stay inside `apg/backlog/`. Delegates to the
/// in-memory command core's decision.
fn validate_id(id: &str) -> Result<()> {
    crate::backlog::command::validate_id(id)
}

/// The item file path for `id` under the backlog directory `dir`.
///
/// The store seam holds one `<id>.md` file per item under its queue directory;
/// the [`crate::backlog::BacklogStore`] trait exposes no path accessor, so this
/// small path helper keeps that naming in one place for the command layer.
fn item_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.md"))
}

/// Reads and parses exactly the `apg/backlog/<id>.md` item file through the
/// backlog store seam, refusing an absent id.
fn load_item(store: &impl BacklogStore, id: &str) -> Result<BacklogItem> {
    store.load_item(id)
}

/// Writes the canonical markdown of `item` to its own `apg/backlog/<id>.md`
/// through the backlog store seam.
fn write_item(store: &impl BacklogStore, item: &BacklogItem) -> Result<()> {
    store.write_item(item)
}

/// Re-derives the disposable index from the item files after a mutation: take
/// the queue lock from the backlog store seam, open the index under that gate
/// (discarding and recreating a damaged store) and rebuild every row from the
/// store's loaded items. A rebuild — not only the stale check — is what drops
/// the row of a deleted item, since a deletion does not advance the newest item
/// modification time.
fn refresh_index(queue: &Queue) -> Result<()> {
    let gate = Arc::new(queue.store.lock()?);
    let index = open_healing_gated(&queue.index, gate)?;
    let items = queue.store.load_dir()?;
    index.rebuild_items(&queue.dir, &items)
}

/// `apg backlog add <id> --kind <stem> --body <text> [--state <s>] [--rank <n>] [--depends-on <id>]…`
/// — write one new item file; a repeated id refuses (there is no implicit
/// upsert). The kind must name an `apg/types/<stem>.md` definition, refused
/// before anything is written. Without `--rank`, the item is appended past the
/// destination bucket's last rank. `--depends-on` repeats (and takes a
/// comma-separated list); the ids are validated against the whole queue before
/// anything is written.
fn backlog_add(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!(
            "usage: apg backlog add <id> --kind <stem> --body <text> [--state later|next|now|doing|done] [--rank <n>] [--depends-on <id>]"
        );
    };
    let kind = p
        .get("kind")
        .with_context(|| "backlog add requires --kind <stem>")?;
    validate_id(id)?;
    let queue = Queue::resolve()?;
    let types_dir = types::type_dir(queue.checkout_root());
    types::load_type(queue.checkout_root(), &kind)?;
    let defined_kinds = types::load_types(&types_dir)?;
    let state = match p.get("state") {
        Some(word) => parse_state(&word)?,
        None => BacklogState::Later,
    };
    let body = p
        .get("body")
        .with_context(|| "backlog add requires --body")?;
    let path = item_path(&queue.dir, id);
    let mut depends_on = Vec::new();
    for value in p.all("depends-on") {
        depends_on.extend(parse_depends_on(&path, &value)?);
    }
    let rank = match p.get("rank") {
        Some(raw) => Some(
            raw.parse::<i64>()
                .with_context(|| format!("invalid --rank `{raw}`"))?,
        ),
        None => None,
    };
    let items = queue.store.load_dir()?;
    let item = crate::backlog::command::add_decision(
        id,
        &kind,
        &body,
        state,
        rank,
        &depends_on,
        &defined_kinds,
        &types_dir,
        &items,
    )?;
    write_item(&queue.store, &item)?;
    refresh_index(&queue)?;
    // Report the item's resulting queue position, never the internal rank.
    let items = queue.store.load_dir()?;
    let bucket: Vec<&BacklogItem> = ordered(&items)
        .into_iter()
        .filter(|other| other.state == state)
        .collect();
    let position = bucket
        .iter()
        .position(|other| other.id.as_str() == id.as_str())
        .map_or(0, |at| at + 1);
    println!(
        "Added backlog item `{id}` to {} at position {position} of {}",
        state.as_str(),
        bucket.len()
    );
    Ok(())
}

/// `apg backlog move <id> <state> [--before <id>] [--after <id>]` — move an item
/// to a state and position. The sparse rank slots it between the destination
/// bucket's neighbours without renumbering them; without a position it is
/// appended past the bucket's last item. A `done` source is terminal and
/// refuses.
fn backlog_move(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let usage = || "usage: apg backlog move <id> <state> [--before <id>] [--after <id>]";
    let Some(id) = p.positional.first() else {
        bail!("{}", usage());
    };
    let Some(state_word) = p.positional.get(1) else {
        bail!("{}", usage());
    };
    validate_id(id)?;
    let state = parse_state(state_word)?;
    let queue = Queue::resolve()?;
    let items = queue.store.load_dir()?;
    let moved = crate::backlog::command::move_decision(
        id,
        state,
        p.get("before").as_deref(),
        p.get("after").as_deref(),
        &items,
    )?;
    write_item(&queue.store, &moved)?;
    refresh_index(&queue)?;
    // Report the item's resulting position, never the internal rank.
    let items = queue.store.load_dir()?;
    let bucket: Vec<&BacklogItem> = ordered(&items)
        .into_iter()
        .filter(|other| other.state == state)
        .collect();
    let position = bucket
        .iter()
        .position(|other| other.id.as_str() == id.as_str())
        .map_or(0, |at| at + 1);
    println!(
        "Moved backlog item `{id}` to {} at position {position} of {}",
        state.as_str(),
        bucket.len()
    );
    Ok(())
}

/// `apg backlog rm <id>` — delete the item file and drop its index row,
/// refusing while another item's `depends-on` still names it.
fn backlog_rm(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!("usage: apg backlog rm <id>");
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    queue.store.load_item(id)?;
    // A delete would dangle every `depends-on` naming this item, so the whole
    // queue is consulted before the item file or the index is touched.
    let items = queue.store.load_dir()?;
    crate::backlog::command::rm_decision(id, &items)?;
    queue.store.delete_item(id)?;
    refresh_index(&queue)?;
    println!("Removed backlog item `{id}`");
    Ok(())
}

/// The checkout's committed backlog mode, read the way `scaffold_backlog_layout`
/// reads it: `apg/config.json`'s text through `parse_durable` (an absent file
/// is local mode), so a malformed config or non-boolean `durable` is refused
/// instead of silently treated as local.
fn backlog_durable(checkout_root: &Path) -> Result<bool> {
    let path = checkout_root.join("apg/config.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::from("{}"),
        Err(e) => return Err(e).with_context(|| format!("reading `{}`", path.display())),
    };
    crate::classify::parse_durable(&text)
        .with_context(|| format!("reading the backlog mode from `{}`", path.display()))
}

/// `apg backlog archive <id>…` — move each named `done` item out of the queue
/// to `apg/backlog/archive/<id>.md`, keeping the file's content unchanged.
/// Retention follows the committed `apg/config.json` `durable` flag: durable
/// mode stages each move as one rename in the git index (the item stays
/// tracked and history follows it), while local mode refuses, naming the local
/// mode, and creates no archive file. An id naming no `done` item refuses in
/// either mode before any file is touched. The derived index is refreshed once
/// at the end; nothing is committed.
fn backlog_archive(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: apg backlog archive <id>…");
    }
    let queue = Queue::resolve()?;
    let durable = backlog_durable(queue.checkout_root())?;
    if !durable {
        bail!(
            "refused: `apg backlog archive` is durable-mode only, and this checkout is in local backlog mode (`apg/config.json` has no `durable: true`) — local mode deletes done items instead of archiving them."
        );
    }
    let ids = {
        let _gate = queue.store.lock()?;
        let items = queue.store.load_dir()?;
        let archive_dir = queue.dir.join("archive");
        let ids = crate::backlog::select_archive(&items, &queue.dir, args, |path| path.exists())?;
        std::fs::create_dir_all(&archive_dir).with_context(|| {
            format!("creating the archive directory `{}`", archive_dir.display())
        })?;
        for id in &ids {
            let from = item_path(&queue.dir, id);
            let to = archive_dir.join(format!("{id}.md"));
            std::fs::rename(&from, &to)
                .with_context(|| format!("archiving the backlog item `{}`", from.display()))?;
            queue.store.index_remove(&from)?;
            queue.store.index_add(&to)?;
        }
        ids
    };
    refresh_index(&queue)?;
    for id in &ids {
        println!("Archived backlog item `{id}` to apg/backlog/archive/{id}.md");
    }
    Ok(())
}

/// `apg backlog prune [<id>…] [--keep-done <n>] [--reason merged|dropped] [--yes]`
/// — retire `done` items from the queue, selected by explicit ids, by keeping
/// the first `n` `done` items in queue order (rank then id) and pruning the
/// rest, or by completion reason. An explicit id naming a missing or non-`done`
/// item refuses. Without `--yes` it is a dry run that reports each
/// `would archive`/`would delete` item, the item count, and every dependent
/// `depends-on` rewrite it would make, touching no file and no index. `--yes`
/// applies the selection — durable mode stages each move to
/// `apg/backlog/archive/<id>.md` as one index rename, local mode deletes the
/// item file — strips each pruned id from every remaining dependent's
/// `depends-on` as an unstaged rewrite, names each rewritten dependent,
/// refreshes the derived index once at the end, and commits nothing.
fn backlog_prune(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: apg backlog prune <id>… | --keep-done <n> | --reason merged|dropped [--yes]");
    }
    let p = parse_args(args);
    if p.has("yes") && !p.all("yes").is_empty() {
        bail!("--yes takes no value");
    }
    let explicit = !p.positional.is_empty();
    let selectors =
        usize::from(explicit) + usize::from(p.has("keep-done")) + usize::from(p.has("reason"));
    if selectors == 0 {
        bail!(
            "refused: `apg backlog prune` needs a selector — explicit ids, `--keep-done <n>`, or `--reason merged|dropped`"
        );
    }
    if selectors > 1 {
        bail!(
            "refused: choose one prune selector — explicit ids, `--keep-done <n>`, or `--reason merged|dropped`"
        );
    }
    let queue = Queue::resolve()?;
    let durable = backlog_durable(queue.checkout_root())?;
    let (selected, rewrites) = {
        let _gate = queue.store.lock()?;
        let items = queue.store.load_dir()?;
        let keep_done = if p.has("keep-done") {
            let raw = p
                .get("keep-done")
                .with_context(|| "--keep-done requires a count")?;
            Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --keep-done `{raw}`"))?,
            )
        } else {
            None
        };
        let reason = if p.has("reason") {
            let word = p
                .get("reason")
                .with_context(|| "--reason requires merged|dropped")?;
            Some(match word.as_str() {
                "merged" => BacklogReason::Merged,
                "dropped" => BacklogReason::Dropped,
                other => bail!("unknown --reason `{other}` (expected merged|dropped)"),
            })
        } else {
            None
        };
        let (selected, rewrites) =
            crate::backlog::select_prune(&items, &queue.dir, &p.positional, keep_done, reason)?;
        let verb = if durable { "archive" } else { "delete" };
        if !p.has("yes") {
            for id in &selected {
                println!("would {verb} backlog item `{id}`");
            }
            for (item, removed) in &rewrites {
                println!(
                    "would rewrite dependent backlog item `{}` (removing `{}` from `depends-on`)",
                    item.id,
                    removed.join("`, `")
                );
            }
            println!("would {verb} {} items", selected.len());
            return Ok(());
        }
        if !selected.is_empty() {
            if durable {
                let archive_dir = queue.dir.join("archive");
                for id in &selected {
                    let archive_path = archive_dir.join(format!("{id}.md"));
                    if archive_path.exists() {
                        bail!(
                            "refused: the archive file `{}` already exists",
                            archive_path.display()
                        );
                    }
                }
                std::fs::create_dir_all(&archive_dir).with_context(|| {
                    format!("creating the archive directory `{}`", archive_dir.display())
                })?;
                for id in &selected {
                    let from = item_path(&queue.dir, id);
                    let to = archive_dir.join(format!("{id}.md"));
                    std::fs::rename(&from, &to).with_context(|| {
                        format!("archiving the backlog item `{}`", from.display())
                    })?;
                    queue.store.index_remove(&from)?;
                    queue.store.index_add(&to)?;
                }
            } else {
                for id in &selected {
                    queue.store.delete_item(id)?;
                }
            }
            for (item, _) in &rewrites {
                let mut revised = item.clone();
                revised.depends_on.retain(|dep| !selected.contains(dep));
                write_item(&queue.store, &revised)?;
            }
        }
        (selected, rewrites)
    };
    refresh_index(&queue)?;
    for id in &selected {
        if durable {
            println!("Archived backlog item `{id}` to apg/backlog/archive/{id}.md");
        } else {
            println!("Deleted backlog item `{id}`");
        }
    }
    for (item, removed) in &rewrites {
        println!(
            "Rewrote dependent backlog item `{}` (removing `{}` from `depends-on`)",
            item.id,
            removed.join("`, `")
        );
    }
    println!(
        "{verb_cap} {} items",
        selected.len(),
        verb_cap = if durable { "Archived" } else { "Deleted" }
    );
    Ok(())
}

/// `apg backlog update <id> [--kind <stem>] [--body <text>] [--state <s>] [--rank <n>] [--depends-on <id>]… [--no-depends-on]`
/// — edit an existing item's body and metadata in place. A supplied `--kind`
/// must name an `apg/types/<stem>.md` definition, refused before anything is
/// written. `--depends-on` repeats (and takes a comma-separated list) and
/// *replaces* the item's current list, like `--body`/`--state`;
/// `--no-depends-on` (valueless, mutually exclusive with `--depends-on`) clears
/// the list outright; neither flag leaves the parsed list standing. The
/// resulting ids are validated against the whole queue before anything is
/// written.
fn backlog_update(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!(
            "usage: apg backlog update <id> [--kind <stem>] [--body <text>] [--state <s>] [--rank <n>] [--depends-on <id>] [--no-depends-on]"
        );
    };
    validate_id(id)?;
    // `--no-depends-on` takes no value; `parse_args` files a supplied value
    // (`--no-depends-on=x`, or the word after it) under the same flag, so a
    // non-empty value list means one was supplied.
    let clear = p.has("no-depends-on");
    if clear && !p.all("no-depends-on").is_empty() {
        bail!("--no-depends-on takes no value");
    }
    if clear && p.has("depends-on") {
        bail!("--no-depends-on cannot be combined with --depends-on");
    }
    let queue = Queue::resolve()?;
    load_item(&queue.store, id)?;
    let kind = p.get("kind");
    let types_dir = types::type_dir(queue.checkout_root());
    let defined_kinds = if let Some(kind) = kind.as_deref() {
        types::load_type(queue.checkout_root(), kind)?;
        types::load_types(&types_dir)?
    } else {
        std::collections::HashSet::new()
    };
    // A supplied `--depends-on` replaces the item's list and `--no-depends-on`
    // clears it; without either flag the parsed list stands.
    let values = p.all("depends-on");
    let depends_on = if clear {
        Some(Vec::new())
    } else if !values.is_empty() {
        let path = item_path(&queue.dir, id);
        let mut depends_on = Vec::new();
        for value in values {
            depends_on.extend(parse_depends_on(&path, &value)?);
        }
        Some(depends_on)
    } else {
        None
    };
    let items = queue.store.load_dir()?;
    let item = crate::backlog::command::update_decision(
        id,
        kind.as_deref(),
        p.get("body").as_deref(),
        p.get("state").as_deref(),
        p.get("rank").as_deref(),
        depends_on.as_deref(),
        &defined_kinds,
        &types_dir,
        &items,
    )?;
    write_item(&queue.store, &item)?;
    refresh_index(&queue)?;
    println!("Updated backlog item `{id}`");
    Ok(())
}

/// Parses the read verbs' shared flags: the valueless `--full` flag, which
/// renders the full item form instead of the compact `done` row. Any other
/// argument — `--full=<value>` included — is refused.
pub fn parse_read_flags(args: &[String]) -> Result<bool> {
    let mut full = false;
    for arg in args {
        if arg == "--full" {
            full = true;
        } else if arg.starts_with("--full=") {
            bail!("--full takes no value");
        } else {
            bail!("unexpected argument `{arg}`");
        }
    }
    Ok(full)
}

/// The completion-reason cell for a `done` item: `merged` or `dropped`, empty
/// for a legacy reason-less `done` item.
pub fn done_reason_label(reason: Option<BacklogReason>) -> &'static str {
    crate::backlog::done_reason_label(reason)
}

/// The sub-state label for a `doing` item: `active` for `doing.active`;
/// `blocked by <ids>` naming each unfinished dependency in the item's own
/// `depends_on` order; `blocked (resolved, awaiting the slot)` for a
/// dependency-blocked item whose dependencies are all `done`;
/// `blocked (<reason>)` for an explicit reason; and `blocked` for a
/// `doing.blocked` item carrying no blocked record.
pub fn doing_substate_label(item: &BacklogItem, all: &[BacklogItem]) -> String {
    crate::backlog::doing_substate_label(item, all)
}

/// `apg backlog list` — serve the queue from the item files through the backlog
/// store seam: take the queue lock and load every item with `load_dir`, then
/// render the loaded items in queue order with the pure [`render_list`] and
/// print the result.
fn backlog_list(args: &[String]) -> Result<()> {
    let full = parse_read_flags(args)?;
    let queue = Queue::resolve()?;
    let items: Vec<BacklogItem> = {
        let _gate = queue.store.lock()?;
        queue.store.load_dir()?
    };
    print!("{}", render_list(&items, full));
    Ok(())
}

/// `apg backlog board` — serve the five-bucket board from the item files
/// through the backlog store seam: take the queue lock and load every item
/// with `load_dir`, then render the loaded items with the pure [`render_board`]
/// and print the result.
fn backlog_board(args: &[String]) -> Result<()> {
    let full = parse_read_flags(args)?;
    let queue = Queue::resolve()?;
    let items: Vec<BacklogItem> = {
        let _gate = queue.store.lock()?;
        queue.store.load_dir()?
    };
    print!("{}", render_board(&items, full));
    Ok(())
}

/// `apg backlog promote <id>` — advance the item one state along the queue.
/// A `done` source is terminal and refuses.
fn backlog_promote(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!("usage: apg backlog promote <id>");
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    let items = queue.store.load_dir()?;
    let promoted = crate::backlog::command::promote_decision(id, &items)?;
    write_item(&queue.store, &promoted)?;
    refresh_index(&queue)?;
    println!(
        "Promoted backlog item `{id}` to {}",
        promoted.state.as_str()
    );
    Ok(())
}

/// `apg backlog complete <id> --merged|--dropped` — land the item in `done`,
/// recording exactly one reason: `--merged` records `reason: merged`,
/// `--dropped` records `reason: dropped`. A bare, both-flag, or unknown
/// completion refuses before any file is written, so a reason-less terminal
/// item is reachable only by a hand-edited queue (which the lint flags).
/// `--merged` refuses an item whose loaded `apg/types/<kind>.md` definition is
/// `merge: false`, naming the kind and the `--dropped` path; an absent kind or
/// one with no loaded definition keeps its `--merged` result.
fn backlog_complete(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!("usage: apg backlog complete <id> --merged|--dropped");
    };
    let reason = match (p.has("merged"), p.has("dropped")) {
        (true, false) => Some(BacklogReason::Merged),
        (false, true) => Some(BacklogReason::Dropped),
        _ => None,
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    let item = load_item(&queue.store, id)?;
    let non_merging_kind = matches!(reason, Some(BacklogReason::Merged))
        && item.kind.as_deref().is_some_and(|kind| {
            types::load_type(queue.checkout_root(), kind).is_ok_and(|definition| !definition.merge)
        });
    let done = crate::backlog::command::complete_decision(&item, reason, non_merging_kind)?;
    write_item(&queue.store, &done)?;
    refresh_index(&queue)?;
    println!("Completed backlog item `{id}`");
    Ok(())
}

/// `apg backlog block <id> [--reason <text>]` — mark a `doing` item
/// `doing.blocked`, keeping its `doing` state, claim and worktree untouched.
/// An explicit `--reason <text>` records that text;
/// without one the item must have an unfinished `depends-on` and records the
/// dependency-blocked marker. Refuses an item not in `doing` and a `doing`
/// item with neither a `--reason` nor an unfinished dependency. The read,
/// check and write run inside [`crate::project_cmd::backlog::with_doing_slot`]
/// — the shared doing-slot critical section.
fn backlog_block(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!("usage: apg backlog block <id> [--reason <text>]");
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    let reason = if p.has("reason") {
        Some(p.get("reason").unwrap_or_default())
    } else {
        None
    };
    crate::project_cmd::backlog::with_doing_slot(&queue.apg_root, || {
        let items = queue.store.load_dir()?;
        let blocked = crate::backlog::command::block_decision(id, reason.as_deref(), &items)?;
        write_item(&queue.store, &blocked)?;
        refresh_index(&queue)?;
        println!("Blocked backlog item `{id}`");
        Ok(())
    })
}

/// `apg backlog unblock <id>` — refuse first when the queue has two or more
/// legacy sub-state-less `doing` items (naming each id and the fix), then
/// return a `doing.blocked` item to `doing.active` only when no other item is
/// `doing.active` and every `depends-on` item is `done`, refusing otherwise
/// and naming the active blocker (with its owning session and worktree) or
/// the unfinished dependency ids. It changes only the
/// sub-state inside `doing`: the item's state, claim and worktree stay
/// untouched, and on success it records `substate: active` and clears the
/// blocked record. The read, check and write run inside
/// [`crate::project_cmd::backlog::with_doing_slot`] — the shared doing-slot
/// critical section — and the active-slot guard is
/// [`crate::project_cmd::backlog::refuse_other_active`], injected between the
/// pure decision's checks.
fn backlog_unblock(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!("usage: apg backlog unblock <id>");
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    crate::project_cmd::backlog::with_doing_slot(&queue.apg_root, || {
        let items = queue.store.load_dir()?;
        let unblocked = crate::backlog::command::unblock_decision(id, &items, || {
            crate::project_cmd::backlog::refuse_other_active(&queue.apg_root, id)
        })?;
        write_item(&queue.store, &unblocked)?;
        refresh_index(&queue)?;
        println!("Unblocked backlog item `{id}`");
        Ok(())
    })
}

/// `apg backlog sync` — bring the derived index in line with the item files via
/// the backlog store seam: take the queue lock, load the items with `load_dir`,
/// open the index under that gate (discarding and recreating a damaged store)
/// and rebuild it only when it is stale.
fn backlog_sync(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("apg backlog sync takes no arguments");
    }
    let queue = Queue::resolve()?;
    let gate = Arc::new(queue.store.lock()?);
    let index = open_healing_gated(&queue.index, gate)?;
    let items = queue.store.load_dir()?;
    if index.is_stale(&queue.dir)? {
        index.rebuild_items(&queue.dir, &items)?;
    }
    println!("Synced backlog index ({} item(s))", items.len());
    Ok(())
}

/// `apg backlog rebuild` — force a full re-derivation of the derived index from
/// the item files via the backlog store seam: take the queue lock, open the
/// index under that gate (discarding and recreating a damaged store), and
/// rebuild every row from the store's loaded items.
fn backlog_rebuild(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("apg backlog rebuild takes no arguments");
    }
    let queue = Queue::resolve()?;
    let gate = Arc::new(queue.store.lock()?);
    let index = open_healing_gated(&queue.index, gate)?;
    let items = queue.store.load_dir()?;
    index.rebuild_items(&queue.dir, &items)?;
    println!("Rebuilt backlog index ({} item(s))", items.len());
    Ok(())
}

/// `apg backlog lint` — report the queue's inconsistencies (duplicate rank
/// within a state, `doing` without a live project, `done` without a recorded
/// reason, and an absent or undefined kind). Findings are errors: they are
/// printed to stderr and the command exits non-zero; a consistent queue prints
/// a one-line summary.
fn backlog_lint(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("apg backlog lint takes no arguments");
    }
    let queue = Queue::resolve()?;
    let items = queue.store.load_dir()?;
    let main_root = queue.checkout_root();
    let registry_path = crate::registry::registry_path(main_root);
    let live_projects = if registry_path
        .try_exists()
        .with_context(|| format!("reading the project registry `{}`", registry_path.display()))?
    {
        crate::registry::Registry::open_read_only(&registry_path)?
            .entries()?
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    } else {
        std::collections::HashSet::new()
    };
    let defined_kinds = types::load_types(&types::type_dir(main_root))?;
    let findings = crate::backlog::lint(&items, &live_projects, &defined_kinds);
    if findings.is_empty() {
        println!("backlog lint: no inconsistencies");
        return Ok(());
    }
    for finding in &findings {
        eprintln!("apg: backlog lint: {}", describe(finding));
    }
    bail!("backlog lint found {} inconsistency(ies)", findings.len())
}

/// One human-readable line for a [`LintFinding`].
fn describe(finding: &LintFinding) -> String {
    match finding {
        LintFinding::DuplicateRank {
            item_id,
            state,
            rank,
        } => format!(
            "duplicate rank {rank} in `{}` (item `{item_id}`)",
            state.as_str()
        ),
        LintFinding::DoingWithoutLiveProject { item_id } => {
            format!("`{item_id}` is doing without a live project")
        }
        LintFinding::DoneWithoutReason { item_id } => {
            format!("`{item_id}` is done without a recorded completion reason")
        }
        LintFinding::UnknownKind { item_id, kind } => match kind {
            Some(kind) => format!("`{item_id}` names the undefined backlog kind `{kind}`"),
            None => format!("`{item_id}` has no backlog kind"),
        },
        LintFinding::DependsOnSelfEdge { item_id } => {
            format!("`{item_id}` depends on itself")
        }
        LintFinding::DependsOnCycle { item_id, path } => {
            format!("`{item_id}` has a dependency cycle: {}", path.join(" -> "))
        }
        LintFinding::DependsOnDangling { item_id, missing } => {
            format!("`{item_id}` depends on `{missing}`, which is not in the queue")
        }
        LintFinding::NotDoneWithReason { item_id } => {
            format!("`{item_id}` is not done but records a completion reason")
        }
        LintFinding::MultipleActiveDoing { item_id } => {
            format!("`{item_id}` is doing.active while another item is doing.active")
        }
        LintFinding::BlockedWithoutReason { item_id } => {
            format!(
                "`{item_id}` is doing.blocked with neither a recorded reason nor a dependency-blocked marker"
            )
        }
        LintFinding::LegacyDoingWithoutSubstate { item_id } => {
            format!("`{item_id}` is doing with no recorded sub-state in a legacy two-doing queue")
        }
    }
}

#[cfg(test)]
mod tests;
