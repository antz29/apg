//! The backlog item store: one `apg/backlog/<id>.md` file per queue item.
//!
//! The file name is the item identity — [`BacklogItem::parse`] derives `id`
//! from the last path segment and never reads it from the body. An item file is
//! a small fenced block of metadata followed by the body prose:
//!
//! ```text
//! ---
//! state: next
//! rank: 10
//! reason: merged      (only when set)
//! ---
//! body prose verbatim
//! ```
//!
//! [`BacklogItem::render`] is the inverse writer, and [`load_dir`] reads a whole
//! `apg/backlog/` directory into items.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use redb::{Database, DatabaseError, ReadableDatabase, ReadableTable, TableDefinition, TableError};

use crate::registry;

/// The five queue states, in board order from coldest to terminal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BacklogState {
    /// Parked, not yet scheduled.
    #[default]
    Later,
    /// Scheduled next.
    Next,
    /// Being worked next.
    Now,
    /// Claimed by a project.
    Doing,
    /// Finished.
    Done,
}

impl BacklogState {
    /// The stable wire word written to and read from the item markdown.
    pub fn as_str(self) -> &'static str {
        match self {
            BacklogState::Later => "later",
            BacklogState::Next => "next",
            BacklogState::Now => "now",
            BacklogState::Doing => "doing",
            BacklogState::Done => "done",
        }
    }

    /// Parses a wire word back into a state, refusing an unknown one.
    fn parse(word: &str) -> Result<BacklogState> {
        Ok(match word {
            "later" => BacklogState::Later,
            "next" => BacklogState::Next,
            "now" => BacklogState::Now,
            "doing" => BacklogState::Doing,
            "done" => BacklogState::Done,
            other => bail!("unknown backlog state `{other}`"),
        })
    }

    /// The stable ordinal position in board order: `later` 0, `next` 1,
    /// `now` 2, `doing` 3, `done` 4. A lower ordinal is the earlier state, so
    /// ordering by it walks the queue from coldest to terminal.
    pub fn ordinal(self) -> u8 {
        match self {
            BacklogState::Later => 0,
            BacklogState::Next => 1,
            BacklogState::Now => 2,
            BacklogState::Doing => 3,
            BacklogState::Done => 4,
        }
    }
}

/// Why a item left the queue for `done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BacklogReason {
    /// Landed by a project merge.
    Merged,
    /// Abandoned.
    Dropped,
}

impl BacklogReason {
    /// The stable wire word written to and read from the item markdown.
    pub fn as_str(self) -> &'static str {
        match self {
            BacklogReason::Merged => "merged",
            BacklogReason::Dropped => "dropped",
        }
    }

    /// Parses a wire word back into a reason, refusing an unknown one.
    fn parse(word: &str) -> Result<BacklogReason> {
        Ok(match word {
            "merged" => BacklogReason::Merged,
            "dropped" => BacklogReason::Dropped,
            other => bail!("unknown backlog reason `{other}`"),
        })
    }
}

/// The sub-state of a `doing` item: actively being worked, or blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoingStatus {
    /// Actively being worked: the one doing slot is held.
    Active,
    /// In `doing`, but blocked rather than actively worked.
    Blocked,
}

impl DoingStatus {
    /// The stable wire word written to and read from the item markdown.
    pub fn as_str(self) -> &'static str {
        match self {
            DoingStatus::Active => "active",
            DoingStatus::Blocked => "blocked",
        }
    }

    /// Parses a wire word back into a doing sub-state, refusing an unknown one.
    pub fn parse(word: &str) -> Result<DoingStatus> {
        Ok(match word {
            "active" => DoingStatus::Active,
            "blocked" => DoingStatus::Blocked,
            other => bail!("unknown backlog sub-state `{other}`"),
        })
    }
}

/// Why a `doing` item is blocked: a dependency-blocked marker or an explicit reason text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockedReason {
    /// Blocked on an unfinished `depends-on` item.
    Dependency,
    /// Blocked with an explicit reason text.
    Explicit(String),
}

impl BlockedReason {
    /// The wire encoding written to and read from the item markdown:
    /// `dependency` or `reason <text>`.
    pub fn render(&self) -> String {
        match self {
            BlockedReason::Dependency => "dependency".to_string(),
            BlockedReason::Explicit(text) => format!("reason {text}"),
        }
    }

    /// Parses a wire encoding back into a blocked reason, refusing any other value.
    pub fn parse(value: &str) -> Result<BlockedReason> {
        if value == "dependency" {
            return Ok(BlockedReason::Dependency);
        }
        match value.strip_prefix("reason ") {
            Some(text) if !text.is_empty() => Ok(BlockedReason::Explicit(text.to_string())),
            _ => bail!("unknown backlog blocked reason `{value}`"),
        }
    }
}

/// One queue item, read from or written to `apg/backlog/<id>.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BacklogItem {
    /// The item identity: the file stem of the item file.
    pub id: String,
    /// The queue state.
    pub state: BacklogState,
    /// The rank within its state; position is priority.
    pub rank: i64,
    /// The body prose, verbatim.
    pub body: String,
    /// Why the item is `done`, when recorded.
    pub reason: Option<BacklogReason>,
    /// The ids of the items this one waits on, in file order.
    pub depends_on: Vec<String>,
    /// The type definition stem (`apg/types/<kind>.md`) naming the item's kind.
    /// `None` for a legacy item with no `kind:` line.
    pub kind: Option<String>,
    /// The `doing` sub-state when recorded; `None` reads as active.
    pub substate: Option<DoingStatus>,
    /// Why a `doing` item is blocked, when recorded.
    pub blocked_reason: Option<BlockedReason>,
}

impl BacklogItem {
    /// Parses one item file at `path` from its `content`, deriving the id from
    /// the file name. Refuses a missing or unknown `state`, a missing or
    /// non-numeric `rank`, or a missing body fence — never panicking. A legacy
    /// `bucket:` line parses and is ignored.
    pub fn parse(path: &Path, content: &str) -> Result<BacklogItem> {
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .with_context(|| {
                format!(
                    "the backlog item path `{}` has no file name to use as its id",
                    path.display()
                )
            })?
            .to_string();

        let mut lines = content.split('\n');
        if lines.next() != Some("---") {
            bail!(
                "the backlog item `{}` does not start with a `---` fence",
                path.display()
            );
        }

        let mut state = None;
        let mut rank = None;
        let mut reason = None;
        let mut kind = None;
        let mut substate = None;
        let mut blocked_reason = None;
        let mut depends_on = Vec::new();
        let mut body_started = false;
        let mut body_lines = Vec::new();

        for line in lines {
            if body_started {
                body_lines.push(line);
                continue;
            }
            if line == "---" {
                body_started = true;
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            let (key, value) = line.split_once(':').with_context(|| {
                format!(
                    "the backlog item `{}` has a malformed metadata line `{line}`",
                    path.display()
                )
            })?;
            let value = value.trim();
            match key.trim() {
                "state" => state = Some(BacklogState::parse(value)?),
                "rank" => {
                    rank = Some(value.parse::<i64>().with_context(|| {
                        format!(
                            "the backlog item `{}` has a non-numeric rank `{value}`",
                            path.display()
                        )
                    })?)
                }
                "reason" => reason = Some(BacklogReason::parse(value)?),
                "kind" => kind = Some(value.to_string()),
                "substate" => substate = Some(DoingStatus::parse(value)?),
                "blocked" => blocked_reason = Some(BlockedReason::parse(value)?),
                "depends-on" => depends_on = parse_depends_on(path, value)?,
                // A legacy `project:` line is tolerated and ignored: the item id
                // is the project identity. A legacy `bucket:` line is likewise
                // tolerated and ignored: an item carries no bucket.
                _ => {}
            }
        }

        if !body_started {
            bail!(
                "the backlog item `{}` is missing its closing `---` body fence",
                path.display()
            );
        }
        let state = state
            .with_context(|| format!("the backlog item `{}` has no `state`", path.display()))?;
        let rank =
            rank.with_context(|| format!("the backlog item `{}` has no `rank`", path.display()))?;

        // The renderer appends exactly one `\n` after the body; strip it so the
        // body round-trips without a phantom blank line.
        let mut body = body_lines.join("\n");
        if body.ends_with('\n') {
            body.pop();
        }

        Ok(BacklogItem {
            id,
            state,
            rank,
            body,
            reason,
            depends_on,
            kind,
            substate,
            blocked_reason,
        })
    }

    /// The item's effective `doing` sub-state: an absent `substate` reads as
    /// active.
    pub fn effective_doing_status(&self) -> DoingStatus {
        self.substate.unwrap_or(DoingStatus::Active)
    }

    /// Renders the item to its canonical markdown: the metadata block (state,
    /// rank, then `kind` when set, then `substate` and `blocked` only when
    /// set, then `reason` only when set, then `depends-on` only when the list
    /// is non-empty) fenced by two `---` lines, the body verbatim, and one
    /// trailing newline. It emits no `bucket:` line.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("---\n");
        out.push_str("state: ");
        out.push_str(self.state.as_str());
        out.push('\n');
        out.push_str(&format!("rank: {}\n", self.rank));
        if let Some(kind) = &self.kind {
            out.push_str("kind: ");
            out.push_str(kind);
            out.push('\n');
        }
        if let Some(substate) = self.substate {
            out.push_str("substate: ");
            out.push_str(substate.as_str());
            out.push('\n');
        }
        if let Some(blocked) = &self.blocked_reason {
            out.push_str("blocked: ");
            out.push_str(&blocked.render());
            out.push('\n');
        }
        if let Some(reason) = self.reason {
            out.push_str("reason: ");
            out.push_str(reason.as_str());
            out.push('\n');
        }
        if !self.depends_on.is_empty() {
            out.push_str("depends-on: ");
            out.push_str(&self.depends_on.join(", "));
            out.push('\n');
        }
        out.push_str("---\n");
        out.push_str(&self.body);
        out.push('\n');
        out
    }
}

/// Parses a `depends-on` front-matter value into the ids it names: a
/// comma-separated list whose entries are trimmed and kept in file order,
/// repeats included. An empty entry (a blank value or a doubled, leading or
/// trailing comma) is refused, naming the item path and the value. Delegates
/// to the in-memory command core's decision over the item identity.
pub fn parse_depends_on(path: &Path, value: &str) -> Result<Vec<String>> {
    command::parse_depends_on(&path.display().to_string(), value)
}

/// Returns the ids from `item.depends_on` whose named item is not in state
/// [`BacklogState::Done`], in the `depends_on` order and repeats included.
///
/// The `done` check is reason-agnostic: a dependency is satisfied whatever its
/// completion reason (`merged` or `dropped` alike).
///
/// An id naming no item in `all` counts as unfinished — a dangling dependency
/// blocks the item — so only a dependency whose item is present and `done`
/// clears. The caller renders the blocked reason; [`lint`] reports the
/// dangling id itself.
pub fn unfinished_depends_on(item: &BacklogItem, all: &[BacklogItem]) -> Vec<String> {
    item.depends_on
        .iter()
        .filter(|id| {
            !all.iter()
                .any(|other| &other.id == *id && other.state == BacklogState::Done)
        })
        .cloned()
        .collect()
}

/// The ids of the items in `all` whose `depends_on` names `id`, in queue order
/// (the order of `all`) and repeats included.
///
/// An id naming no item, or no item naming it, yields an empty list. Purely
/// in-memory: this is the reverse of [`BacklogItem::depends_on`], what `rm`
/// consults to refuse deleting an item another item waits on.
pub fn dependents_of(id: &str, all: &[BacklogItem]) -> Vec<String> {
    command::dependents_of(id, all)
}

/// The ids of the `doing` items whose item file carries no explicit `substate:`
/// line, in queue order (the order of `all`).
///
/// Reads the raw `substate` presence (`None` on the item model), not the
/// absent-reads-active default, so lint, `apg project start` and
/// `apg backlog unblock` share one legacy two-doing test. Purely in-memory.
pub fn legacy_doing_ids(items: &[BacklogItem]) -> Vec<String> {
    items
        .iter()
        .filter(|item| item.state == BacklogState::Doing && item.substate.is_none())
        .map(|item| item.id.clone())
        .collect()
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
/// An id naming no item is ignored: a dangling dependency is [`lint`]'s
/// business, never a cycle. Purely in-memory.
pub fn dependency_cycle(
    id: &str,
    depends_on: &[String],
    all: &[BacklogItem],
) -> Option<Vec<String>> {
    command::dependency_cycle(id, depends_on, all)
}

/// Refuses giving item `id` the dependency list `depends_on` when it names
/// `id` itself or when the list would close a cycle over the rest of the queue
/// `all`, naming the offending ids.
///
/// `depends_on` *replaces* any list `all` holds for `id`. An id naming no item
/// is not refused here: a dangling dependency is [`lint`]'s business, never a
/// write refusal. Purely in-memory.
pub fn validate_depends_on(id: &str, depends_on: &[String], all: &[BacklogItem]) -> Result<()> {
    command::validate_depends_on(id, depends_on, all)
}

/// The regular `*.md` files directly inside the backlog directory `dir`. A
/// missing directory is an empty set.
fn item_files(dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("reading the backlog directory `{}`", dir.display()));
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry =
            entry.with_context(|| format!("walking the backlog directory `{}`", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading the backlog entry `{}`", path.display()))?;
        if !file_type.is_file() {
            continue;
        }
        files.push(entry);
    }
    Ok(files)
}

/// Loads every `*.md` item file directly inside the backlog directory `root`,
/// sorted by id. A missing directory is an empty queue; an unreadable file or a
/// malformed item is refused, never silently dropped.
pub fn load_dir(root: &Path) -> Result<Vec<BacklogItem>> {
    let mut items = Vec::new();
    for entry in item_files(root)? {
        let path = entry.path();
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("reading the backlog item `{}`", path.display()))?;
        let item = BacklogItem::parse(&path, &content)
            .with_context(|| format!("parsing the backlog item `{}`", path.display()))?;
        items.push(item);
    }
    items.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(items)
}

/// Orders `items` by queue position: state ordinal first (`later` < `next` <
/// `now` < `doing` < `done`), then rank ascending within the state, then the
/// id as a deterministic tiebreak when two ranks are equal.
///
/// Position is priority: an item's `rank` within its state is its priority —
/// there is no separate priority field. The `now` bucket holds any number of
/// items; it is a queue state, not a single focus slot.
pub fn ordered(items: &[BacklogItem]) -> Vec<&BacklogItem> {
    let mut ordered: Vec<&BacklogItem> = items.iter().collect();
    ordered.sort_by(|a, b| {
        a.state
            .ordinal()
            .cmp(&b.state.ordinal())
            .then_with(|| a.rank.cmp(&b.rank))
            .then_with(|| a.id.cmp(&b.id))
    });
    ordered
}

/// Escapes a body for one-line row rendering: backslashes, newlines and tabs.
pub fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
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

/// The whole-directory `.gitignore` entry for the backlog queue in **local**
/// mode (items are gitignored); durable mode removes it so items are tracked.
const BACKLOG_GITIGNORE_ENTRY: &str = "apg/backlog/";

/// The pure layout plan for `scaffold_backlog_layout`, over in-memory inputs
/// (no filesystem, git index or JSON read): the committed `durable` mode,
/// whether the config already carries an explicit `durable` key, the current
/// `.gitignore` text, the repo-relative backlog directory `backlog_rel` (for
/// example `apg/backlog`), whether that directory exists, the tracked backlog
/// paths currently in the index (`tracked_before`), and whether a tracked path
/// exists on disk (`file_exists`).
///
/// Returns `(durable, config_changed, gitignore, stage_backlog,
/// untrack_backlog, stranded_archive, changed)`:
///
/// - `durable` — the committed mode passed in (`false` = local).
/// - `config_changed` — the config lacks the explicit `durable` key, so the
///   caller inserts it.
/// - `gitignore` — the new `.gitignore` text when the backlog entry must change
///   (local adds the entry if missing; durable removes only the matching lines),
///   `None` when `.gitignore` already matches the mode.
/// - `stage_backlog` — durable mode with an existing backlog directory: stage
///   the whole directory.
/// - `untrack_backlog` — local mode: drop every tracked backlog path from the
///   index (files stay on disk).
/// - `stranded_archive` — a durable-to-local switch's tracked
///   `<backlog_rel>/archive/**` paths that still exist on disk, sorted and
///   deduped, each warned about once.
/// - `changed` — the plan changes the config, `.gitignore`, or (in local mode)
///   drops a non-empty tracked set; the caller additionally compares the index
///   before and after durable staging, whose path set only the index write
///   reveals.
pub fn mode_switch_plan(
    durable: bool,
    config_has_durable: bool,
    gitignore: &str,
    backlog_rel: &str,
    backlog_dir_exists: bool,
    tracked_before: &[String],
    file_exists: impl Fn(&str) -> bool,
) -> (bool, bool, Option<String>, bool, bool, Vec<String>, bool) {
    let config_changed = !config_has_durable;

    let is_backlog_line = |line: &str| {
        line.trim().trim_end_matches('/') == BACKLOG_GITIGNORE_ENTRY.trim_end_matches('/')
    };
    let has_entry = gitignore.lines().any(is_backlog_line);
    let gitignore_new = if durable {
        if has_entry {
            let kept: Vec<&str> = gitignore
                .lines()
                .filter(|line| !is_backlog_line(line))
                .collect();
            let mut out = kept.join("\n");
            if gitignore.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            Some(out)
        } else {
            None
        }
    } else if !has_entry {
        let mut out = gitignore.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(BACKLOG_GITIGNORE_ENTRY);
        out.push('\n');
        Some(out)
    } else {
        None
    };

    let stage_backlog = durable && backlog_dir_exists;
    let untrack_backlog = !durable;

    let archive_prefix = format!("{backlog_rel}/archive/");
    let stranded_archive = if durable {
        Vec::new()
    } else {
        let mut stranded: Vec<String> = tracked_before
            .iter()
            .filter(|p| p.starts_with(&archive_prefix) && file_exists(p))
            .cloned()
            .collect();
        stranded.sort();
        stranded.dedup();
        stranded
    };

    let changed =
        config_changed || gitignore_new.is_some() || (!durable && !tracked_before.is_empty());

    (
        durable,
        config_changed,
        gitignore_new,
        stage_backlog,
        untrack_backlog,
        stranded_archive,
        changed,
    )
}

/// The pure prune selection over in-memory `items` (no filesystem, git, index
/// or registry access): resolved `done` ids to retire and the dependent
/// `depends-on` rewrites that follow. `explicit` names the selected ids in the
/// caller's order (deduped, each an existing `done` item, else refused with the
/// item path under `dir`); `keep_done` keeps the first `n` `done` items in
/// queue order and selects the rest; `reason` selects `done` items carrying
/// that completion reason. Each remaining item naming a selected id yields one
/// rewrite `(item, removed)` in queue order, `removed` in the item's own
/// `depends-on` order, deduped; a selected item is removed outright, so its
/// own dependency line is never rewritten.
#[allow(clippy::type_complexity)]
pub fn select_prune(
    items: &[BacklogItem],
    dir: &Path,
    explicit: &[String],
    keep_done: Option<usize>,
    reason: Option<BacklogReason>,
) -> Result<(Vec<String>, Vec<(BacklogItem, Vec<String>)>)> {
    let done_in_order: Vec<&BacklogItem> = ordered(items)
        .into_iter()
        .filter(|item| item.state == BacklogState::Done)
        .collect();
    let mut selected: Vec<String> = Vec::new();
    if !explicit.is_empty() {
        for id in explicit {
            crate::backlog::command::validate_id(id)?;
            if selected.iter().any(|seen| seen == id) {
                continue;
            }
            let Some(item) = items.iter().find(|item| item.id == *id) else {
                bail!(
                    "backlog item `{id}` not found at {}",
                    dir.join(format!("{id}.md")).display()
                );
            };
            if item.state != BacklogState::Done {
                bail!(
                    "refused: backlog item `{id}` is `{}`, not `done` — only a `done` item can be pruned",
                    item.state.as_str()
                );
            }
            selected.push(id.clone());
        }
    } else if let Some(keep) = keep_done {
        selected = done_in_order
            .iter()
            .skip(keep)
            .map(|item| item.id.clone())
            .collect();
    } else if let Some(reason) = reason {
        selected = done_in_order
            .iter()
            .filter(|item| item.reason == Some(reason))
            .map(|item| item.id.clone())
            .collect();
    }
    let mut rewrites: Vec<(BacklogItem, Vec<String>)> = Vec::new();
    for item in ordered(items) {
        if selected.contains(&item.id) {
            continue;
        }
        let mut removed: Vec<String> = Vec::new();
        for dep in &item.depends_on {
            if selected.contains(dep) && !removed.contains(dep) {
                removed.push(dep.clone());
            }
        }
        if !removed.is_empty() {
            rewrites.push((item.clone(), removed));
        }
    }
    Ok((selected, rewrites))
}

/// The pure archive selection over in-memory `items` (no filesystem, git,
/// index or registry access): the ids to archive from the explicit `args`, in
/// the caller's order, deduped. Each id must be a valid id, name an existing
/// item (else refused with the item path under `dir`), be `done` (else refused
/// naming its state), and have no existing archive file (`archive_exists` on
/// `dir/archive/<id>.md`, else refused naming the archive path). The caller
/// performs every filesystem step — the existence probe's real check, the
/// directory creation, the renames and index updates.
pub fn select_archive(
    items: &[BacklogItem],
    dir: &Path,
    args: &[String],
    archive_exists: impl Fn(&Path) -> bool,
) -> Result<Vec<String>> {
    let archive_dir = dir.join("archive");
    let mut ids: Vec<String> = Vec::new();
    for arg in args {
        let id = arg.as_str();
        crate::backlog::command::validate_id(id)?;
        if ids.iter().any(|seen| seen == id) {
            continue;
        }
        let Some(item) = items.iter().find(|item| item.id == id) else {
            bail!(
                "backlog item `{id}` not found at {}",
                dir.join(format!("{id}.md")).display()
            );
        };
        if item.state != BacklogState::Done {
            bail!(
                "refused: backlog item `{id}` is `{}`, not `done` — only a `done` item can be archived",
                item.state.as_str()
            );
        }
        let archive_path = archive_dir.join(format!("{id}.md"));
        if archive_exists(&archive_path) {
            bail!(
                "refused: the archive file `{}` already exists",
                archive_path.display()
            );
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

/// The `apg backlog list` view rendered over the in-memory item list `items`,
/// in queue order ([`ordered`]): the seven-column header `id`, `kind`, `state`,
/// `blocked`, `reason`, `body`, `depends-on`, then one tab-separated row per
/// item. Purely in-memory: the caller loads `items` and prints the returned
/// text.
///
/// `kind` is the item's type stem (empty on a legacy item with no kind), and
/// `depends-on` is the item's full `depends_on` id list joined with `", "`
/// (one cell, empty when it has none). A `doing` item renders its sub-state
/// label in `blocked` and leaves `reason` empty. An unstarted
/// (`later`/`next`/`now`) item renders no `blocked` marker, even with
/// unfinished dependencies. A `done` item renders compactly by default: its
/// completion reason (`merged`/`dropped`, empty for a reason-less legacy item)
/// in `reason`, an empty body cell, and no `blocked by <ids>` text. `full`
/// renders the full item instead — the body's newlines escaped and `reason`
/// reading `blocked by <ids>` naming each unfinished dependency in the item's
/// own `depends_on` order.
pub fn render_list(items: &[BacklogItem], full: bool) -> String {
    let mut out = String::from("id\tkind\tstate\tblocked\treason\tbody\tdepends-on\n");
    for item in ordered(items) {
        let (blocked, reason, body) = match item.state {
            BacklogState::Doing => (
                doing_substate_label(item, items),
                String::new(),
                escape(&item.body),
            ),
            BacklogState::Done => {
                let unfinished = unfinished_depends_on(item, items);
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
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            item.id,
            item.kind.as_deref().unwrap_or(""),
            item.state.as_str(),
            blocked,
            reason,
            body,
            item.depends_on.join(", ")
        ));
    }
    out
}

/// The `apg backlog board` view rendered over the in-memory item list `items`:
/// the five state buckets (`later`, `next`, `now`, `doing`, `done`) each on
/// their own header line, every header present even when its bucket is empty,
/// and each bucket's items in queue order ([`ordered`]) as
/// `  <id>\t[<kind>]\t<body>` rows. Purely in-memory: the caller loads `items`
/// and prints the returned text.
///
/// `kind` is the item's type stem (empty brackets on a legacy item with no
/// kind). A `done` item renders compactly by default: its completion reason
/// ([`done_reason_label`]) in place of the body; `full` renders the body
/// instead, escaped with [`escape`]. A `doing` row appends one trailing
/// [`doing_substate_label`] cell. A `done` row keeps its trailing
/// `blocked by <ids>` cell naming each unfinished dependency in the item's own
/// `depends_on` order. An unstarted (`later`/`next`/`now`) row renders no
/// `blocked` marker, even with unfinished dependencies.
pub fn render_board(items: &[BacklogItem], full: bool) -> String {
    let ordered_items = ordered(items);
    let mut out = String::new();
    for state in [
        BacklogState::Later,
        BacklogState::Next,
        BacklogState::Now,
        BacklogState::Doing,
        BacklogState::Done,
    ] {
        out.push_str(state.as_str());
        out.push('\n');
        for item in ordered_items
            .iter()
            .copied()
            .filter(|item| item.state == state)
        {
            let suffix = match item.state {
                BacklogState::Doing => format!("\t{}", doing_substate_label(item, items)),
                BacklogState::Done => {
                    let unfinished = unfinished_depends_on(item, items);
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
            out.push_str(&format!(
                "  {}\t[{}]\t{}{}\n",
                item.id,
                item.kind.as_deref().unwrap_or(""),
                cell,
                suffix
            ));
        }
    }
    out
}

/// The spacing between neighbouring ranks when an item is appended past a
/// bucket end, and the seed rank of an empty bucket. Wide spacing leaves room
/// to insert between neighbours without renumbering them.
const RANK_STEP: i64 = 1024;

/// Returns a sparse rank strictly between the neighbouring ranks `prev` and
/// `next`, so a moved item slots in between them without renumbering any other
/// item.
///
/// - both neighbours: the integer midpoint between them;
/// - only `prev` (a bucket's top): `prev` + [`RANK_STEP`];
/// - only `next` (a bucket's bottom): `next` - [`RANK_STEP`];
/// - neither (an empty bucket): [`RANK_STEP`].
///
/// When the neighbours leave no integer gap (they are equal or adjacent), no
/// rank lies strictly between them and this returns `prev` unchanged — the
/// documented exhaustion limit: exact placement then needs a renumber of the
/// bucket, the one case where moving one item rewrites more than its own file.
pub fn sparse_rank_between(prev: Option<i64>, next: Option<i64>) -> i64 {
    match (prev, next) {
        (Some(prev), Some(next)) => {
            // i128 keeps both the gap and the midpoint overflow-free at the
            // i64 ends; the average of two i64 values always fits back in i64.
            let gap = next as i128 - prev as i128;
            if gap > 1 {
                ((prev as i128 + next as i128) / 2) as i64
            } else {
                prev
            }
        }
        (Some(prev), None) => prev.saturating_add(RANK_STEP),
        (None, Some(next)) => next.saturating_sub(RANK_STEP),
        (None, None) => RANK_STEP,
    }
}

/// Moves `item` to `state` at the position between the destination bucket's
/// neighbouring ranks `prev` and `next`, returning the updated item.
///
/// Any state moves to any other state — the `now` bucket included; `now` is a
/// queue state, not a single focus slot, and is not special-cased. Only the
/// returned item changes: its state becomes `state` and its rank is the sparse
/// rank from [`sparse_rank_between`]; the body and reason carry over
/// unchanged, and every other item keeps its rank (so a move rewrites only
/// the moved item's file).
pub fn move_item(
    item: &BacklogItem,
    state: BacklogState,
    prev: Option<i64>,
    next: Option<i64>,
) -> BacklogItem {
    BacklogItem {
        state,
        rank: sparse_rank_between(prev, next),
        ..item.clone()
    }
}

/// Advances `item` one state along the queue (`later` → `next` → `now` →
/// `doing` → `done`), returning the updated item. An item already `done`
/// stays `done` (idempotent).
///
/// The item keeps its rank, so it holds its numeric position within the
/// destination bucket and only its state changes. When an exact destination
/// position matters, the caller re-places the promoted item with
/// [`move_item`] and [`sparse_rank_between`] against the destination bucket's
/// neighbouring ranks, just as for any other move.
pub fn promote(item: &BacklogItem) -> BacklogItem {
    let state = match item.state {
        BacklogState::Later => BacklogState::Next,
        BacklogState::Next => BacklogState::Now,
        BacklogState::Now => BacklogState::Doing,
        BacklogState::Doing | BacklogState::Done => BacklogState::Done,
    };
    BacklogItem {
        state,
        ..item.clone()
    }
}

/// Lands `item` in `done` from any state, recording `reason` as why it left
/// the queue. Passing `None` records no reason — the completion stays
/// unrecorded, which is exactly what the lint's unrecorded-completion check
/// flags — so a bare completion stays distinguishable from a `merged` or
/// `dropped` one. Any previously recorded reason is replaced by `reason`.
///
/// The item keeps its rank, so it holds its numeric position within the
/// `done` bucket and only its state, reason, doing sub-state and blocked
/// record change: `done` carries no doing sub-state or blocked record. As with
/// [`promote`], the caller can re-place it with [`move_item`] and
/// [`sparse_rank_between`] when an exact destination position matters.
pub fn complete(item: &BacklogItem, reason: Option<BacklogReason>) -> BacklogItem {
    BacklogItem {
        state: BacklogState::Done,
        reason,
        substate: None,
        blocked_reason: None,
        ..item.clone()
    }
}

/// One inconsistency found in a backlog item set by [`lint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LintFinding {
    /// An item shares its rank with at least one other item in the same state.
    DuplicateRank {
        /// The offending item.
        item_id: String,
        /// The state whose bucket holds the rank collision.
        state: BacklogState,
        /// The rank shared within that state.
        rank: i64,
    },
    /// A `doing` item whose id names no live registered project.
    DoingWithoutLiveProject {
        /// The offending item id (the project it claims to be).
        item_id: String,
    },
    /// A `done` item records no completion reason.
    DoneWithoutReason {
        /// The offending item.
        item_id: String,
    },
    /// An item lists itself among its `depends-on` ids.
    DependsOnSelfEdge {
        /// The offending item.
        item_id: String,
    },
    /// An item's `depends-on` ids close a cycle back to it.
    DependsOnCycle {
        /// The offending item.
        item_id: String,
        /// The cycle's ids in order, the offending item's id first and last.
        path: Vec<String>,
    },
    /// An item names a `depends-on` id that no item in the queue carries. One
    /// finding per missing id, so an item naming several dangling ids reports
    /// each one; the `item_id` sort groups them, and the stable sort keeps
    /// their `depends-on` order within that group.
    DependsOnDangling {
        /// The offending item.
        item_id: String,
        /// The named dependency id the queue does not carry.
        missing: String,
    },
    /// An item's `kind` is absent, or names no definition under `apg/types/`.
    UnknownKind {
        /// The offending item.
        item_id: String,
        /// The kind stem the item names, or `None` when it has no `kind:` line.
        kind: Option<String>,
    },
    /// An item outside `done` records a completion reason: the artifact of a
    /// reopen attempt.
    NotDoneWithReason {
        /// The offending item.
        item_id: String,
    },
    /// A `doing.active` item shares the active slot with at least one other.
    MultipleActiveDoing {
        /// The offending item.
        item_id: String,
    },
    /// A `doing.blocked` item records neither a reason nor a dependency-blocked
    /// marker.
    BlockedWithoutReason {
        /// The offending item.
        item_id: String,
    },
    /// A sub-state-less `doing` item in a legacy two-doing queue.
    LegacyDoingWithoutSubstate {
        /// The offending item.
        item_id: String,
    },
}

impl LintFinding {
    /// The finding kind ordinal: findings sort by this, then by item id, so the
    /// report is stable whatever the input order.
    fn kind_rank(&self) -> u8 {
        match self {
            LintFinding::DuplicateRank { .. } => 0,
            LintFinding::DoingWithoutLiveProject { .. } => 1,
            LintFinding::DoneWithoutReason { .. } => 2,
            LintFinding::DependsOnSelfEdge { .. } => 3,
            LintFinding::DependsOnCycle { .. } => 4,
            LintFinding::DependsOnDangling { .. } => 5,
            LintFinding::UnknownKind { .. } => 6,
            LintFinding::NotDoneWithReason { .. } => 7,
            LintFinding::MultipleActiveDoing { .. } => 8,
            LintFinding::BlockedWithoutReason { .. } => 9,
            LintFinding::LegacyDoingWithoutSubstate { .. } => 10,
        }
    }

    /// The offending item id.
    fn item_id(&self) -> &str {
        match self {
            LintFinding::DuplicateRank { item_id, .. }
            | LintFinding::DoingWithoutLiveProject { item_id, .. }
            | LintFinding::DoneWithoutReason { item_id }
            | LintFinding::DependsOnSelfEdge { item_id }
            | LintFinding::DependsOnCycle { item_id, .. }
            | LintFinding::DependsOnDangling { item_id, .. }
            | LintFinding::UnknownKind { item_id, .. }
            | LintFinding::NotDoneWithReason { item_id }
            | LintFinding::MultipleActiveDoing { item_id }
            | LintFinding::BlockedWithoutReason { item_id }
            | LintFinding::LegacyDoingWithoutSubstate { item_id } => item_id,
        }
    }
}

/// Scans `items` against the live registered project names `live_projects`,
/// the defined backlog kind stems `defined_kinds`, and returns every
/// inconsistency, ordered by finding kind then item id.
///
/// The checks are:
///
/// - **duplicate rank** — two or more items in the *same* state share a `rank`
///   (equal ranks in different states are normal and never a finding); each
///   item in the collision is reported;
/// - **`doing` without a live registered project** — a `doing` item whose id
///   names no project in `live_projects` (the id is the project identity);
/// - **`done` without a recorded completion reason** — a `done` item whose
///   `reason` is `None`;
/// - **reason on a non-`done` item** — an item outside `done` whose `reason`
///   is recorded, the artifact of a reopen attempt;
/// - **`depends-on` self-edge** — an item naming its own id; it reports only
///   this finding, never the one-element cycle [`dependency_cycle`] also sees;
/// - **`depends-on` cycle** — [`dependency_cycle`] finds a path back to the
///   item over the rest of the queue, reported verbatim;
/// - **dangling `depends-on` id** — an id no item in `items` carries;
/// - **absent or undefined kind** — an item whose `kind` is `None`, or names a
///   stem not in `defined_kinds` (the stems defined under `apg/types/`);
/// - **multiple `doing.active` items** — more than one `doing` item whose
///   effective sub-state is `active` (an absent `substate:` reads as active);
///   each active item is reported;
/// - **`doing.blocked` without a recorded reason** — a `doing` item whose
///   effective sub-state is `blocked` and whose `blocked_reason` is `None`
///   (neither an explicit reason nor the dependency-blocked marker); a
///   dependency-blocked item keeping its marker after its dependencies are
///   `done` is not reported;
/// - **legacy two-doing queue without sub-state** — two or more `doing` items
///   whose item file carries no explicit `substate:` line (via
///   [`legacy_doing_ids`]); each is reported, and no item is rewritten.
///
/// Purely in-memory: the caller supplies the item set, the live project names
/// and the defined kind set, and nothing here reads a file, registry or
/// database.
pub fn lint(
    items: &[BacklogItem],
    live_projects: &HashSet<String>,
    defined_kinds: &HashSet<String>,
) -> Vec<LintFinding> {
    let active_doing = items
        .iter()
        .filter(|item| {
            item.state == BacklogState::Doing
                && item.effective_doing_status() == DoingStatus::Active
        })
        .count();
    let mut findings = Vec::new();
    for (i, item) in items.iter().enumerate() {
        // A rank collision only counts within one state; the same rank in two
        // different buckets is normal.
        let shared = items
            .iter()
            .enumerate()
            .any(|(j, other)| j != i && other.state == item.state && other.rank == item.rank);
        if shared {
            findings.push(LintFinding::DuplicateRank {
                item_id: item.id.clone(),
                state: item.state,
                rank: item.rank,
            });
        }
        if item.state == BacklogState::Doing && !live_projects.contains(&item.id) {
            findings.push(LintFinding::DoingWithoutLiveProject {
                item_id: item.id.clone(),
            });
        }
        if item.state == BacklogState::Doing
            && item.effective_doing_status() == DoingStatus::Active
            && active_doing > 1
        {
            findings.push(LintFinding::MultipleActiveDoing {
                item_id: item.id.clone(),
            });
        }
        if item.state == BacklogState::Doing
            && item.effective_doing_status() == DoingStatus::Blocked
            && item.blocked_reason.is_none()
        {
            findings.push(LintFinding::BlockedWithoutReason {
                item_id: item.id.clone(),
            });
        }
        if item.state == BacklogState::Done && item.reason.is_none() {
            findings.push(LintFinding::DoneWithoutReason {
                item_id: item.id.clone(),
            });
        }
        if item.state != BacklogState::Done && item.reason.is_some() {
            findings.push(LintFinding::NotDoneWithReason {
                item_id: item.id.clone(),
            });
        }
        // An absent kind or a stem with no `apg/types/` definition is itself an
        // inconsistency: the item names a type the queue cannot resolve.
        let kind_defined = item
            .kind
            .as_ref()
            .is_some_and(|kind| defined_kinds.contains(kind));
        if !kind_defined {
            findings.push(LintFinding::UnknownKind {
                item_id: item.id.clone(),
                kind: item.kind.clone(),
            });
        }
        // A self-edge is the precise finding, so an item naming itself reports
        // that alone: `dependency_cycle` would also see its `[id, id]` cycle,
        // and a one-element cycle is noise beside it.
        let self_edge = item.depends_on.iter().any(|dep| dep == &item.id);
        if self_edge {
            findings.push(LintFinding::DependsOnSelfEdge {
                item_id: item.id.clone(),
            });
        } else if let Some(path) = dependency_cycle(&item.id, &item.depends_on, items) {
            findings.push(LintFinding::DependsOnCycle {
                item_id: item.id.clone(),
                path,
            });
        }
        for missing in &item.depends_on {
            if !items.iter().any(|other| &other.id == missing) {
                findings.push(LintFinding::DependsOnDangling {
                    item_id: item.id.clone(),
                    missing: missing.clone(),
                });
            }
        }
    }
    let legacy = legacy_doing_ids(items);
    if legacy.len() > 1 {
        for item_id in legacy {
            findings.push(LintFinding::LegacyDoingWithoutSubstate { item_id });
        }
    }
    findings.sort_by(|a, b| {
        a.kind_rank()
            .cmp(&b.kind_rank())
            .then_with(|| a.item_id().cmp(b.item_id()))
    });
    findings
}

/// Gathers the backlog lint's inputs and runs the pure [`lint`] analysis.
///
/// Loads every item from the backlog directory `backlog_dir` via [`load_dir`],
/// reads the live project names from the main checkout's read-only project
/// registry (`<main_root>/apg/.trans/projects.db`), and reads the defined kind
/// stems from `type_dir(main_root)` via [`types::load_types`], then returns
/// [`lint`]'s findings in their stable order.
///
/// A missing registry file means a repository with no live projects — the live
/// set is empty rather than an error, so a `doing` item is reported against no
/// live project. A missing types directory likewise yields an empty defined-kind
/// set, so every item is reported as having an unknown kind. Any other read
/// failure is surfaced.
pub fn lint_from_disk(backlog_dir: &Path, main_root: &Path) -> Result<Vec<LintFinding>> {
    let items = load_dir(backlog_dir)?;
    let live_projects = live_project_names(main_root)?;
    let defined_kinds = types::load_types(&types::type_dir(main_root))?;
    Ok(lint(&items, &live_projects, &defined_kinds))
}

/// The live project names in the main checkout's registry at `main_root`, or an
/// empty set when the registry file is absent (a repository that never
/// registered a project).
fn live_project_names(main_root: &Path) -> Result<HashSet<String>> {
    let path = registry::registry_path(main_root);
    let exists = path
        .try_exists()
        .with_context(|| format!("reading the project registry `{}`", path.display()))?;
    if !exists {
        return Ok(HashSet::new());
    }
    let registry = registry::Registry::open_read_only(&path)?;
    Ok(registry
        .entries()?
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

/// The backlog index file name inside a checkout's `apg/.trans/`.
pub const BACKLOG_INDEX_FILE: &str = "backlog.db";

/// How long an index open waits for a competing opener before failing with
/// [`BacklogContention`].
const BACKLOG_INDEX_LOCK_BUDGET: Duration = Duration::from_secs(10);

/// The pause between `try_lock` attempts while waiting out a competing opener.
const BACKLOG_INDEX_LOCK_POLL: Duration = Duration::from_millis(50);

/// The environment variable overriding [`BACKLOG_INDEX_LOCK_BUDGET`], in
/// milliseconds.
const BACKLOG_INDEX_LOCK_BUDGET_ENV: &str = "APG_BACKLOG_INDEX_LOCK_BUDGET_MS";

/// The external advisory lock file beside `backlog.db`: the cross-process open
/// gate redb's own open cannot provide.
const BACKLOG_INDEX_LOCK_FILE: &str = "backlog.lock";

/// The item table: item id -> the item's rendered markdown bytes.
///
/// The value is `item.render()`: [`BacklogItem::render`] is [`BacklogItem::parse`]'s
/// exact inverse, so a later read reconstructs the item with
/// [`BacklogItem::parse`] against a synthetic `<id>.md` path (the id is the
/// file stem). One encoding serves every read and write of the index.
const ITEMS: TableDefinition<&str, &[u8]> = TableDefinition::new("items");

/// The metadata table: one row recording the content key the item rows were
/// built from, so a read can tell whether the item files have moved on without
/// trusting the index file's own modification time.
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");

/// The [`META`] row key holding the content key of the last rebuild.
const CONTENT_KEY: &str = "content-key";

/// The backlog index path under a repository root:
/// `<root>/apg/.trans/backlog.db`.
pub fn index_path(root: &Path) -> PathBuf {
    root.join("apg").join(".trans").join(BACKLOG_INDEX_FILE)
}

/// The lock path for the index at `index_path`: [`BACKLOG_INDEX_LOCK_FILE`]
/// beside it in the same directory (`<root>/backlog.db` -> `<root>/backlog.lock`).
fn lock_path(index_path: &Path) -> PathBuf {
    let mut path = index_path.to_path_buf();
    path.set_file_name(BACKLOG_INDEX_LOCK_FILE);
    path
}

/// The named backlog index contention: another invocation held the external
/// `backlog.lock` gate past the wait budget. Typed so a caller can distinguish
/// contention from an ordinary open failure.
#[derive(Debug)]
pub struct BacklogContention {
    /// The index path whose open gate could not be taken.
    pub path: PathBuf,
    /// How long the open waited before giving up.
    pub waited: Duration,
    /// The budget that wait spent.
    pub budget: Duration,
}

impl std::fmt::Display for BacklogContention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "backlog index `{}` is held by another invocation; waited {:?} for the open lock (budget {:?}); the call is retryable",
            self.path.display(),
            self.waited,
            self.budget
        )
    }
}

impl std::error::Error for BacklogContention {}

/// The named contention error: another invocation held the external
/// `backlog.lock` gate past the budget.
fn contention_error(path: &Path, waited: Duration, budget: Duration) -> anyhow::Error {
    anyhow::Error::new(BacklogContention {
        path: path.to_path_buf(),
        waited,
        budget,
    })
}

/// The held external open gate: an exclusive advisory lock on `backlog.lock`,
/// released when the owned file is dropped (or explicitly unlocked). A lock
/// holding no file is an in-memory store's no-op gate.
pub struct BacklogLock {
    file: Option<std::fs::File>,
}

impl BacklogLock {
    /// Takes the external open gate for the index at `index_path`, creating the
    /// lock file (and its directory) on demand. A live holder is waited out for
    /// at most the resolved [`lock_wait_budget`], then the failure is the named
    /// [`BacklogContention`]; every other I/O failure propagates.
    pub fn acquire(index_path: &Path) -> Result<BacklogLock> {
        let path = lock_path(index_path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "creating the backlog index lock directory `{}`",
                    parent.display()
                )
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening the backlog index lock `{}`", path.display()))?;
        let budget = lock_wait_budget()?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(BacklogLock { file: Some(file) }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let waited = started.elapsed();
                    if waited >= budget {
                        return Err(contention_error(index_path, waited, budget));
                    }
                    std::thread::sleep(BACKLOG_INDEX_LOCK_POLL);
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(err).with_context(|| {
                        format!("locking the backlog index lock `{}`", path.display())
                    });
                }
            }
        }
    }
}

impl Drop for BacklogLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

/// The wait budget for taking the index gate: [`BACKLOG_INDEX_LOCK_BUDGET`],
/// unless `APG_BACKLOG_INDEX_LOCK_BUDGET_MS` names a positive millisecond
/// count. A non-empty unparseable or zero value fails closed, naming the
/// variable: a zero budget could never wait.
fn lock_wait_budget() -> Result<Duration> {
    let Some(raw) = std::env::var_os(BACKLOG_INDEX_LOCK_BUDGET_ENV) else {
        return Ok(BACKLOG_INDEX_LOCK_BUDGET);
    };
    let raw = raw.to_string_lossy();
    if raw.is_empty() {
        return Ok(BACKLOG_INDEX_LOCK_BUDGET);
    }
    let millis: u64 = raw.trim().parse().with_context(|| {
        format!("parsing {BACKLOG_INDEX_LOCK_BUDGET_ENV}=`{raw}` as a millisecond count")
    })?;
    if millis == 0 {
        bail!("{BACKLOG_INDEX_LOCK_BUDGET_ENV} must be a positive millisecond count (got `0`)");
    }
    Ok(Duration::from_millis(millis))
}

/// Whether a failed open may clear on a retry: another invocation holds the
/// store's write lock, is repairing it, or the open hit a transient filesystem
/// condition.
fn open_is_transient(err: &DatabaseError) -> bool {
    match err {
        // No reachable producer under the external gate: kept as classification
        // defence in depth, so a transient open failure is never treated as
        // damage.
        DatabaseError::DatabaseAlreadyOpen | DatabaseError::RepairAborted => true,
        DatabaseError::Storage(redb::StorageError::Io(io)) => matches!(
            io.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ),
        _ => false,
    }
}

/// Whether an index whose last rebuild recorded the content key `stored` is
/// stale against the item files' current content key `computed`.
///
/// Pure: it compares two keys and does no I/O. A missing stored key (a fresh
/// index, or one from before the key existed) is stale; an equal key means the
/// queue is unchanged and the index may be served.
fn index_is_stale(stored: Option<&[u8]>, computed: &[u8]) -> bool {
    stored != Some(computed)
}

/// The content key of the `*.md` item files directly inside `dir`: a blake3
/// digest folded over each item's id and raw bytes in sorted-by-id order.
///
/// The key changes whenever an item is added, removed or edited — even in the
/// same filesystem tick or with a preserved modification time, which a
/// timestamp comparison cannot see. An empty (or missing) directory folds to
/// the digest of no input, so an empty queue has a stable key. The name is
/// historical: this once returned the newest modification time.
fn newest_item_mtime(dir: &Path) -> Result<[u8; 32]> {
    let mut entries = item_files(dir)?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut hasher = blake3::Hasher::new();
    for entry in entries {
        let path = entry.path();
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let bytes = std::fs::read(&path)
            .with_context(|| format!("reading the backlog item `{}`", path.display()))?;
        hasher.update(id.as_bytes());
        hasher.update(b"\0");
        hasher.update(&bytes);
        hasher.update(b"\0");
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Removes a damaged derived index so it can be recreated. A missing file is
/// already discarded.
fn discard_index(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("discarding the backlog index `{}`", path.display()))
        }
    }
}

/// The opened backlog index: the derived, disposable store at
/// `apg/.trans/backlog.db`, keyed by item id. The `apg/backlog/<id>.md` item
/// files stay the source of truth; the index is rebuilt from them.
pub struct BacklogIndex {
    db: Database,
    path: PathBuf,
    /// The held external open gate. Kept last so declaration-order drop closes
    /// the database handle before the gate is released — exactly the span redb
    /// holds its own file lock.
    _gate: Arc<BacklogLock>,
}

impl BacklogIndex {
    /// An index record around an already-open store at `path`, keeping `gate`
    /// held for as long as the index lives.
    fn at(db: Database, path: &Path, gate: Arc<BacklogLock>) -> BacklogIndex {
        BacklogIndex {
            db,
            path: path.to_path_buf(),
            _gate: gate,
        }
    }

    /// Opens (or creates) the store at `path` under an already-held `gate`.
    pub(crate) fn open_gated(path: &Path, gate: Arc<BacklogLock>) -> Result<BacklogIndex> {
        let db = if path.exists() {
            Database::open(path)
        } else {
            Database::create(path)
        }
        .with_context(|| format!("opening the backlog index `{}`", path.display()))?;
        Ok(BacklogIndex::at(db, path, gate))
    }

    /// The backlog index database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the index's recorded content key is absent or differs from the
    /// item files' current key in `dir`, so serving it would show stale
    /// content. The item files stay the source of truth; a stale index is
    /// rebuilt with [`rebuild`](Self::rebuild) rather than served.
    pub fn is_stale(&self, dir: &Path) -> Result<bool> {
        Ok(index_is_stale(
            self.stored_key()?.as_deref(),
            &newest_item_mtime(dir)?,
        ))
    }

    /// The content key recorded by the last rebuild, or `None` when the index
    /// has never been rebuilt (a fresh store, or one from before the key
    /// existed).
    fn stored_key(&self) -> Result<Option<Vec<u8>>> {
        let txn = self
            .db
            .begin_read()
            .with_context(|| format!("reading the backlog index `{}`", self.path.display()))?;
        let table = match txn.open_table(META) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => {
                return Err(anyhow::Error::from(err)).with_context(|| {
                    format!("opening the backlog index `{}`", self.path.display())
                });
            }
        };
        let stored = table.get(CONTENT_KEY)?.map(|value| value.value().to_vec());
        Ok(stored)
    }

    /// Every indexed item, ordered by the queue position [`ordered`] defines:
    /// state ordinal first, then rank within the state, then the id. The read
    /// is one read transaction over the derived index and never touches the
    /// `apg/backlog/<id>.md` item files.
    pub fn list(&self) -> Result<Vec<BacklogItem>> {
        let txn = self
            .db
            .begin_read()
            .with_context(|| format!("reading the backlog index `{}`", self.path.display()))?;
        let table = match txn.open_table(ITEMS) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => {
                return Err(anyhow::Error::from(err)).with_context(|| {
                    format!("opening the backlog index `{}`", self.path.display())
                });
            }
        };
        let mut items = Vec::new();
        for row in table.iter()? {
            let (key, value) = row?;
            let id = key.value();
            let content = std::str::from_utf8(value.value()).with_context(|| {
                format!(
                    "decoding the backlog index row `{id}` in `{}`",
                    self.path.display()
                )
            })?;
            // The row stores `item.render()` and the key is the id, so parsing
            // against a synthetic `<id>.md` path reconstructs the item exactly.
            let path = PathBuf::from(format!("{id}.md"));
            let item = BacklogItem::parse(&path, content)
                .with_context(|| format!("reading the backlog index row `{id}`"))?;
            items.push(item);
        }
        Ok(ordered(&items).into_iter().cloned().collect())
    }

    /// The board view: every queue state in board order (`later`, `next`,
    /// `now`, `doing`, `done`), each carrying its items in the same ordered
    /// position as [`list`]. Every state is present — an empty one carries an
    /// empty bucket — so a caller always renders the full board.
    pub fn board(&self) -> Result<Vec<(BacklogState, Vec<BacklogItem>)>> {
        let mut buckets: [Vec<BacklogItem>; 5] = Default::default();
        for item in self.list()? {
            buckets[item.state.ordinal() as usize].push(item);
        }
        let states = [
            BacklogState::Later,
            BacklogState::Next,
            BacklogState::Now,
            BacklogState::Doing,
            BacklogState::Done,
        ];
        Ok(states.into_iter().zip(buckets).collect())
    }

    /// Replaces every index row from the `*.md` item files in the backlog
    /// directory `dir`, in one write transaction, and records their content key
    /// in the metadata table. The item files are the source of truth: each row
    /// is rebuilt from its file's [`BacklogItem`], every row whose key is no
    /// longer present (an item deleted since the last rebuild) is removed, so
    /// the index mirrors the files exactly. The open gate is held for the
    /// index's whole lifetime, so the write lands under it. Loads the items
    /// with [`load_dir`] and delegates to [`rebuild_items`](Self::rebuild_items).
    pub fn rebuild(&self, dir: &Path) -> Result<()> {
        let items = load_dir(dir)?;
        self.rebuild_items(dir, &items)
    }

    /// Replaces every index row from `items` in one write transaction and
    /// records the content key of the `*.md` item files in `dir` in the
    /// metadata table. The key is still read from the files, so a non-canonical
    /// hand edit keeps the index stale under [`open_fresh`];
    /// the rows themselves come from the caller's already-loaded items. Every
    /// row whose key is no longer present is removed, so the index mirrors the
    /// files exactly. The open gate is held for the index's whole lifetime, so
    /// the write lands under it.
    pub fn rebuild_items(&self, dir: &Path, items: &[BacklogItem]) -> Result<()> {
        let key = newest_item_mtime(dir)?;
        let txn = self
            .db
            .begin_write()
            .with_context(|| format!("writing the backlog index `{}`", self.path.display()))?;
        {
            let mut table = txn.open_table(ITEMS)?;
            let mut keys = Vec::new();
            for row in table.iter()? {
                let (key, _) = row?;
                keys.push(key.value().to_string());
            }
            for key in keys {
                table.remove(key.as_str())?;
            }
            for item in items {
                table.insert(item.id.as_str(), item.render().as_bytes())?;
            }
        }
        {
            let mut meta = txn.open_table(META)?;
            meta.insert(CONTENT_KEY, key.as_slice())?;
        }
        txn.commit().context("committing the backlog index")?;
        Ok(())
    }
}

/// Opens the backlog index at `path` fresh for serving: create it if missing,
/// rebuild it from the item files in `dir` when its recorded content key is
/// absent or differs, and never serve a stale index.
///
/// The index is derived and disposable. A damaged or unopenable store is
/// discarded and rebuilt from the item files rather than refusing, so a corrupt
/// `apg/.trans/backlog.db` never blocks a read. The external gate is taken
/// exactly once and reused for the discard-then-rebuild retry, so the retry
/// never re-enters it.
pub fn open_fresh(path: &Path, dir: &Path) -> Result<BacklogIndex> {
    let gate = Arc::new(BacklogLock::acquire(path)?);
    match open_and_refresh(path, dir, Arc::clone(&gate)) {
        Ok(index) => Ok(index),
        // A transient store conflict (locked or under repair) is not damage:
        // surface it rather than deleting a file another opener is using.
        Err(err)
            if err
                .downcast_ref::<DatabaseError>()
                .is_some_and(open_is_transient) =>
        {
            Err(err)
        }
        Err(_) => {
            discard_index(path)?;
            open_and_refresh(path, dir, gate)
        }
    }
}

/// Opens (or creates) the backlog index at `path` under an already-held `gate`,
/// discarding and recreating a damaged store rather than refusing, so a corrupt
/// `apg/.trans/backlog.db` never blocks a queue edit. The discard and retry
/// reuse `gate` (never re-acquiring it), so a competing opener is never raced.
/// A transient store conflict is surfaced rather than treated as damage.
pub(crate) fn open_healing_gated(path: &Path, gate: Arc<BacklogLock>) -> Result<BacklogIndex> {
    match BacklogIndex::open_gated(path, Arc::clone(&gate)) {
        Ok(index) => Ok(index),
        Err(err)
            if err
                .downcast_ref::<DatabaseError>()
                .is_some_and(open_is_transient) =>
        {
            Err(err)
        }
        Err(_) => {
            discard_index(path)?;
            BacklogIndex::open_gated(path, gate)
        }
    }
}

/// Opens (or creates) the index under the already-held `gate` and refreshes it
/// from the item files: rebuild only when the recorded content key is absent or
/// differs from the files' current key. A fresh index has no key, so the first
/// read builds it; an unchanged queue is served from the index with no rebuild,
/// and an empty queue folds to its own stable key so it too reads as current.
fn open_and_refresh(path: &Path, dir: &Path, gate: Arc<BacklogLock>) -> Result<BacklogIndex> {
    let index = BacklogIndex::open_gated(path, gate)?;
    if index.is_stale(dir)? {
        index.rebuild(dir)?;
    }
    Ok(index)
}

pub mod command;
pub mod store;
pub mod types;

pub use store::BacklogStore;

#[cfg(test)]
mod tests;
