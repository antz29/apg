//! `apg backlog` — the main-checkout backlog queue CLI.
//!
//! A thin front-end over the store/ordering/index/mode/lint public API in
//! [`crate::backlog`]. Every mutation rewrites only the affected
//! `apg/backlog/<id>.md` item file (the source of truth) and re-derives the
//! disposable `apg/.trans/backlog.db` index; `list`/`board` serve through
//! [`crate::backlog::open_fresh`], so a pulled or hand-edited item appears
//! without a manual rebuild.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::artifacts::parse_args;
use crate::backlog::{
    BacklogIndex, BacklogItem, BacklogReason, BacklogState, BlockedReason, DoingStatus,
    LintFinding, complete, dependents_of, index_path, legacy_doing_ids, lint_from_disk, load_dir,
    move_item, open_fresh, ordered, parse_depends_on, promote, sparse_rank_between, types,
    unfinished_depends_on, validate_depends_on,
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

/// `apg backlog <sub> …` — the queue CLI dispatch.
pub fn cmd_backlog(args: &[String]) -> Result<()> {
    let Some(sub) = args.first().map(String::as_str) else {
        bail!(
            "usage: apg backlog <add|move|rm|update|list|board|promote|complete|block|unblock|sync|rebuild|lint> …"
        );
    };
    let rest = &args[1..];
    match sub {
        "add" => backlog_add(rest),
        "move" => backlog_move(rest),
        "rm" => backlog_rm(rest),
        "update" => backlog_update(rest),
        "list" => backlog_list(rest),
        "board" => backlog_board(rest),
        "promote" => backlog_promote(rest),
        "complete" => backlog_complete(rest),
        "block" => backlog_block(rest),
        "unblock" => backlog_unblock(rest),
        "sync" => backlog_sync(rest),
        "rebuild" => backlog_rebuild(rest),
        "lint" => backlog_lint(rest),
        other => bail!("unknown apg backlog subcommand: {other}"),
    }
}

/// The resolved queue locations: the layout root, its `apg/backlog/` item
/// directory, and the derived `apg/.trans/backlog.db` index path.
struct Queue {
    apg_root: PathBuf,
    dir: PathBuf,
    index: PathBuf,
}

impl Queue {
    /// Resolves the queue from the checkout the process runs in (walk-up
    /// layout discovery), the same root the other `apg` verbs use.
    fn resolve() -> Result<Queue> {
        let apg_root = crate::plan_cmd::require_apg_root()?;
        let dir = apg_root.join("backlog");
        let index = index_path(apg_root.parent().unwrap_or(apg_root.as_path()));
        Ok(Queue {
            apg_root,
            dir,
            index,
        })
    }

    /// The main checkout root (the `apg/` layout's parent), the root the lint's
    /// live-project registry and the derived index both live under.
    fn checkout_root(&self) -> &Path {
        self.apg_root.parent().unwrap_or(self.apg_root.as_path())
    }
}

/// Decodes a queue-state wire word through the public [`BacklogState::as_str`]
/// rendering, refusing an unknown one.
fn parse_state(word: &str) -> Result<BacklogState> {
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
fn doing_requires_claim(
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

/// Refuses an id that is not a single, traversal-free file stem: the id is the
/// item file name, so it must stay inside `apg/backlog/`.
fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        bail!("invalid backlog item id `{id}`");
    }
    Ok(())
}

/// The item file path for `id` under the backlog directory `dir`.
fn item_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.md"))
}

/// Reads and parses exactly the `apg/backlog/<id>.md` item file, refusing an
/// absent id.
fn load_item(dir: &Path, id: &str) -> Result<BacklogItem> {
    validate_id(id)?;
    let path = item_path(dir, id);
    if !path.is_file() {
        bail!("backlog item `{id}` not found at {}", path.display());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("reading the backlog item `{}`", path.display()))?;
    BacklogItem::parse(&path, &content)
        .with_context(|| format!("parsing the backlog item `{}`", path.display()))
}

/// Writes the canonical markdown of `item` to its own `apg/backlog/<id>.md`.
fn write_item(dir: &Path, item: &BacklogItem) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating the backlog directory `{}`", dir.display()))?;
    let path = item_path(dir, &item.id);
    std::fs::write(&path, item.render())
        .with_context(|| format!("writing the backlog item `{}`", path.display()))
}

/// Re-derives the disposable index from the item files after a mutation: open
/// fresh (discarding a damaged store) and rebuild every row. A rebuild — not
/// only the stale check — is what drops the row of a deleted item, since a
/// deletion does not advance the newest item modification time.
fn refresh_index(queue: &Queue) -> Result<()> {
    let index = open_fresh(&queue.index, &queue.dir)?;
    index.rebuild(&queue.dir)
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
    types::load_type(queue.checkout_root(), &kind)?;
    if item_path(&queue.dir, id).exists() {
        bail!("backlog item `{id}` already exists");
    }
    let state = match p.get("state") {
        Some(word) => parse_state(&word)?,
        None => BacklogState::Later,
    };
    if let Some(err) = doing_requires_claim(id, state, None) {
        return Err(err);
    }
    let body = p
        .get("body")
        .with_context(|| "backlog add requires --body")?;
    let items = load_dir(&queue.dir)?;
    let path = item_path(&queue.dir, id);
    let mut depends_on = Vec::new();
    for value in p.all("depends-on") {
        depends_on.extend(parse_depends_on(&path, &value)?);
    }
    validate_depends_on(id, &depends_on, &items)?;
    let rank = match p.get("rank") {
        Some(raw) => raw
            .parse::<i64>()
            .with_context(|| format!("invalid --rank `{raw}`"))?,
        None => {
            let last = items
                .iter()
                .filter(|item| item.state == state)
                .map(|item| item.rank)
                .max();
            sparse_rank_between(last, None)
        }
    };
    let item = BacklogItem {
        id: id.clone(),
        state,
        rank,
        body,
        reason: None,
        depends_on,
        kind: Some(kind),
        ..Default::default()
    };
    write_item(&queue.dir, &item)?;
    refresh_index(&queue)?;
    // Report the item's resulting queue position, never the internal rank.
    let items = load_dir(&queue.dir)?;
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
    let items = load_dir(&queue.dir)?;
    let item = items
        .iter()
        .find(|item| item.id.as_str() == id.as_str())
        .cloned()
        .ok_or_else(|| anyhow!("backlog item `{id}` not found"))?;
    if item.state == BacklogState::Done {
        bail!(
            "refused: backlog item `{id}` is in `done`, and `done` is terminal — keep it finished, or add a new item with `apg backlog add <new-id> --kind <stem> --body <text>`."
        );
    }
    if let Some(err) = doing_requires_claim(id, state, item.reason) {
        return Err(err);
    }
    // The destination bucket in queue order, excluding the item being moved.
    let dest: Vec<&BacklogItem> = ordered(&items)
        .into_iter()
        .filter(|item| item.state == state && item.id.as_str() != id.as_str())
        .collect();
    let (prev, next) = if let Some(before) = p.get("before") {
        let pos = dest
            .iter()
            .position(|item| item.id == before)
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
    } else if let Some(after) = p.get("after") {
        let pos = dest
            .iter()
            .position(|item| item.id == after)
            .ok_or_else(|| {
                anyhow!(
                    "no `{}` item `{after}` to place the move after",
                    state.as_str()
                )
            })?;
        (
            Some(dest[pos].rank),
            dest.get(pos + 1).map(|item| item.rank),
        )
    } else {
        (dest.last().map(|item| item.rank), None)
    };
    let moved = move_item(&item, state, prev, next);
    write_item(&queue.dir, &moved)?;
    refresh_index(&queue)?;
    // Report the item's resulting position, never the internal rank.
    let items = load_dir(&queue.dir)?;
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
    let path = item_path(&queue.dir, id);
    if !path.is_file() {
        bail!("backlog item `{id}` not found at {}", path.display());
    }
    // A delete would dangle every `depends-on` naming this item, so the whole
    // queue is consulted before the item file or the index is touched.
    let dependents = dependents_of(id, &load_dir(&queue.dir)?);
    if !dependents.is_empty() {
        let named: Vec<String> = dependents.iter().map(|dep| format!("`{dep}`")).collect();
        bail!(
            "the backlog item `{id}` is a dependency of {} — clear those `depends-on` entries first",
            named.join(", ")
        );
    }
    std::fs::remove_file(&path)
        .with_context(|| format!("removing the backlog item `{}`", path.display()))?;
    refresh_index(&queue)?;
    println!("Removed backlog item `{id}`");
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
    let mut item = load_item(&queue.dir, id)?;
    if let Some(kind) = p.get("kind") {
        types::load_type(queue.checkout_root(), &kind)?;
        item.kind = Some(kind);
    }
    if let Some(body) = p.get("body") {
        item.body = body;
    }
    if let Some(word) = p.get("state") {
        let state = parse_state(&word)?;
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
    if let Some(raw) = p.get("rank") {
        item.rank = raw
            .parse::<i64>()
            .with_context(|| format!("invalid --rank `{raw}`"))?;
    }
    // A supplied `--depends-on` replaces the item's list and `--no-depends-on`
    // clears it; without either flag the parsed list stands. Either way the
    // proposal is validated against the whole queue before the item file or
    // the index is touched.
    let values = p.all("depends-on");
    if clear {
        item.depends_on = Vec::new();
    } else if !values.is_empty() {
        let path = item_path(&queue.dir, id);
        let mut depends_on = Vec::new();
        for value in values {
            depends_on.extend(parse_depends_on(&path, &value)?);
        }
        item.depends_on = depends_on;
    }
    validate_depends_on(&item.id, &item.depends_on, &load_dir(&queue.dir)?)?;
    write_item(&queue.dir, &item)?;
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
    reason.map_or("", BacklogReason::as_str)
}

/// The sub-state label for a `doing` item: `active` for `doing.active`;
/// `blocked by <ids>` naming each unfinished dependency in the item's own
/// `depends_on` order; `blocked (resolved, awaiting the slot)` for a
/// dependency-blocked item whose dependencies are all `done`;
/// `blocked (<reason>)` for an explicit reason; and `blocked` for a
/// `doing.blocked` item carrying no blocked record.
pub fn doing_substate_label(item: &BacklogItem, all: &[BacklogItem]) -> String {
    if item.effective_doing_status() != DoingStatus::Blocked {
        return DoingStatus::Active.as_str().to_string();
    }
    match &item.blocked_reason {
        Some(BlockedReason::Explicit(text)) => format!("blocked ({text})"),
        Some(BlockedReason::Dependency) => {
            let unfinished = unfinished_depends_on(item, all);
            if unfinished.is_empty() {
                "blocked (resolved, awaiting the slot)".to_string()
            } else {
                format!("blocked by {}", unfinished.join(", "))
            }
        }
        None => "blocked".to_string(),
    }
}

/// `apg backlog list` — serve the queue through the derived index (rebuilding
/// it first when the item files moved on). One tab-separated row per item, in
/// queue order, under the six-column header `id`, `kind`, `state`, `blocked`,
/// `reason`, `body`: `kind` is the item's type stem (empty on a legacy item
/// with no kind). A `doing` item renders its sub-state label in `blocked` and
/// leaves `reason` empty. An unstarted (`later`/`next`/`now`) item renders no
/// `blocked` marker, even with unfinished dependencies. A `done` item renders
/// compactly by default: its completion reason (`merged`/`dropped`, empty for
/// a reason-less legacy item) in `reason`, an empty body cell, and no
/// `blocked by <ids>` text. `--full` renders the full item instead — the
/// body's newlines escaped and `reason` reading `blocked by <ids>` naming each
/// unfinished dependency in the item's own `depends_on` order.
fn backlog_list(args: &[String]) -> Result<()> {
    let full = parse_read_flags(args)?;
    let queue = Queue::resolve()?;
    let index = open_fresh(&queue.index, &queue.dir)?;
    let items = index.list()?;
    println!("id\tkind\tstate\tblocked\treason\tbody");
    for item in &items {
        let (blocked, reason, body) = match item.state {
            BacklogState::Doing => (
                doing_substate_label(item, &items),
                String::new(),
                escape(&item.body),
            ),
            BacklogState::Done => {
                let unfinished = unfinished_depends_on(item, &items);
                let blocked = if unfinished.is_empty() { "" } else { "blocked" };
                if !full {
                    (
                        blocked.to_string(),
                        done_reason_label(item.reason).to_string(),
                        String::new(),
                    )
                } else {
                    let reason = if unfinished.is_empty() {
                        String::new()
                    } else {
                        format!("blocked by {}", unfinished.join(", "))
                    };
                    (blocked.to_string(), reason, escape(&item.body))
                }
            }
            BacklogState::Later | BacklogState::Next | BacklogState::Now => {
                (String::new(), String::new(), escape(&item.body))
            }
        };
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            item.id,
            item.kind.as_deref().unwrap_or(""),
            item.state.as_str(),
            blocked,
            reason,
            body
        );
    }
    Ok(())
}

/// `apg backlog board` — the five-bucket board view, every state present, each
/// bucket in queue order. Every row is `  <id>\t[<kind>]\t<body>`, the item's
/// kind stem in brackets (empty brackets on a legacy item with no kind). A
/// `done` item renders compactly by default: its completion reason
/// (`merged`/`dropped`, empty for a reason-less legacy item) in place of the
/// body. `--full` renders the full item instead, with the body's newlines
/// escaped. A `doing` row appends one trailing `doing_substate_label` cell
/// (the label appears once, never beside a legacy `blocked by <ids>` suffix).
/// A `done` row keeps its legacy trailing `blocked by <ids>` cell naming each
/// unfinished dependency in the item's own `depends_on` order. An unstarted
/// (`later`/`next`/`now`) row renders no `blocked` marker, even with
/// unfinished dependencies.
fn backlog_board(args: &[String]) -> Result<()> {
    let full = parse_read_flags(args)?;
    let queue = Queue::resolve()?;
    let index = open_fresh(&queue.index, &queue.dir)?;
    let items = index.list()?;
    for (state, bucket) in index.board()? {
        println!("{}", state.as_str());
        for item in bucket {
            let suffix = match item.state {
                BacklogState::Doing => format!("\t{}", doing_substate_label(&item, &items)),
                BacklogState::Done => {
                    let unfinished = unfinished_depends_on(&item, &items);
                    if unfinished.is_empty() {
                        String::new()
                    } else {
                        format!("\tblocked by {}", unfinished.join(", "))
                    }
                }
                BacklogState::Later | BacklogState::Next | BacklogState::Now => String::new(),
            };
            let cell = if item.state == BacklogState::Done && !full {
                done_reason_label(item.reason).to_string()
            } else {
                escape(&item.body)
            };
            println!(
                "  {}\t[{}]\t{}{}",
                item.id,
                item.kind.as_deref().unwrap_or(""),
                cell,
                suffix
            );
        }
    }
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
    let item = load_item(&queue.dir, id)?;
    if item.state == BacklogState::Done {
        bail!(
            "refused: backlog item `{id}` is in `done`, and `done` is terminal — keep it finished, or add a new item with `apg backlog add <new-id> --kind <stem> --body <text>`."
        );
    }
    let promoted = promote(&item);
    if promoted.state != item.state
        && let Some(err) = doing_requires_claim(id, promoted.state, item.reason)
    {
        return Err(err);
    }
    write_item(&queue.dir, &promoted)?;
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
        (true, false) => BacklogReason::Merged,
        (false, true) => BacklogReason::Dropped,
        _ => bail!(
            "usage: apg backlog complete <id> --merged|--dropped (exactly one completion reason is required)"
        ),
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    let item = load_item(&queue.dir, id)?;
    if reason == BacklogReason::Merged
        && let Some(kind) = item.kind.as_deref()
        && types::load_type(queue.checkout_root(), kind).is_ok_and(|definition| !definition.merge)
    {
        bail!(
            "refused: backlog item `{id}` is kind `{kind}`, whose definition (`apg/types/{kind}.md`) is `merge: false` — complete it with `apg backlog complete {id} --dropped` instead of `--merged`."
        );
    }
    let done = complete(&item, Some(reason));
    write_item(&queue.dir, &done)?;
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
    crate::project_cmd::backlog::with_doing_slot(&queue.apg_root, || {
        let item = load_item(&queue.dir, id)?;
        if item.state != BacklogState::Doing {
            bail!(
                "refused: backlog item `{id}` is {}, not `doing` — only a `doing` item can be blocked",
                item.state.as_str()
            );
        }
        let reason = match p.get("reason") {
            Some(text) if !text.is_empty() && !text.contains('\n') => Some(text),
            _ => None,
        };
        if p.has("reason") && reason.is_none() {
            bail!("--reason requires a non-empty single-line text");
        }
        let blocked_reason = match reason {
            Some(text) => BlockedReason::Explicit(text),
            None => {
                let items = load_dir(&queue.dir)?;
                if unfinished_depends_on(&item, &items).is_empty() {
                    bail!(
                        "refused: backlog item `{id}` has no unfinished `depends-on` and no `--reason <text>` — pass --reason <text> to block it explicitly"
                    );
                }
                BlockedReason::Dependency
            }
        };
        let blocked = BacklogItem {
            substate: Some(DoingStatus::Blocked),
            blocked_reason: Some(blocked_reason),
            ..item
        };
        write_item(&queue.dir, &blocked)?;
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
/// [`crate::project_cmd::backlog::refuse_other_active`].
fn backlog_unblock(args: &[String]) -> Result<()> {
    let p = parse_args(args);
    let Some(id) = p.positional.first() else {
        bail!("usage: apg backlog unblock <id>");
    };
    validate_id(id)?;
    let queue = Queue::resolve()?;
    crate::project_cmd::backlog::with_doing_slot(&queue.apg_root, || {
        // Legacy two-doing queue: two or more sub-state-less `doing` items each
        // read as `doing.active`, so this refuses before any target or slot
        // check and names every legacy id and the fix.
        let items = load_dir(&queue.dir)?;
        let legacy = legacy_doing_ids(&items);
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
        let item = load_item(&queue.dir, id)?;
        if item.state != BacklogState::Doing
            || item.effective_doing_status() != DoingStatus::Blocked
        {
            bail!(
                "refused: backlog item `{id}` is {}, not `doing.blocked` — only a `doing.blocked` item can be unblocked",
                if item.state == BacklogState::Doing {
                    "doing.active"
                } else {
                    item.state.as_str()
                }
            );
        }
        crate::project_cmd::backlog::refuse_other_active(&queue.apg_root, id)?;
        let unfinished = unfinished_depends_on(&item, &items);
        if !unfinished.is_empty() {
            bail!(
                "refused: backlog item `{id}` has unfinished dependencies: {}",
                unfinished.join(", ")
            );
        }
        let unblocked = BacklogItem {
            substate: Some(DoingStatus::Active),
            blocked_reason: None,
            ..item
        };
        write_item(&queue.dir, &unblocked)?;
        refresh_index(&queue)?;
        println!("Unblocked backlog item `{id}`");
        Ok(())
    })
}

/// `apg backlog sync` — bring the derived index in line with the item files,
/// rebuilding only when it is stale or damaged.
fn backlog_sync(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("apg backlog sync takes no arguments");
    }
    let queue = Queue::resolve()?;
    let index = open_fresh(&queue.index, &queue.dir)?;
    println!("Synced backlog index ({} item(s))", index.list()?.len());
    Ok(())
}

/// `apg backlog rebuild` — force a full re-derivation of the derived index from
/// the item files.
fn backlog_rebuild(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("apg backlog rebuild takes no arguments");
    }
    let queue = Queue::resolve()?;
    let index = BacklogIndex::open(&queue.index)?;
    index.rebuild(&queue.dir)?;
    println!("Rebuilt backlog index ({} item(s))", index.list()?.len());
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
    let findings = lint_from_disk(&queue.dir, queue.checkout_root())?;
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

/// Escapes a body for one-line row rendering: backslashes, newlines and tabs.
fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}
