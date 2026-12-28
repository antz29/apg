use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::artifacts::probe::SeedFallback;
use crate::specs;

/// The git state of a directory at a point in time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitState {
    /// The full HEAD commit sha of the enclosing repo, or `None` when `dir` is
    /// not inside a git repo (or the repo has no commits yet).
    pub sha: Option<String>,
    /// True when `git status --porcelain` is empty. Meaningful only when
    /// `sha` is `Some`.
    pub clean: bool,
    /// The content-identity key of the tree: a digest over the non-backlog HEAD
    /// tree plus the non-backlog working-tree + index + untracked file
    /// **content**, never mtime. `apg/backlog/**` is excluded from both folds,
    /// so a backlog-only commit or edit never enters the key. `None` when there
    /// is no sha (not a git repo / unborn HEAD) or the identity cannot be read.
    pub content_key: Option<String>,
}

fn db_path(apg_root: &Path) -> PathBuf {
    apg_root.join(specs::TRANS).join("db.lbug")
}

// ---------------------------------------------------------------------------
// git2 plumbing helpers
// ---------------------------------------------------------------------------

/// Discovers the repo enclosing `dir` (walking up, like `git CLI`).
pub(crate) fn discover_repo(dir: &Path) -> anyhow::Result<git2::Repository> {
    git2::Repository::discover(dir).map_err(|e| {
        anyhow::anyhow!(
            "mutation refused — no project context: the checkout holds no branch ({e} — {} is not inside a git repository). Fix: run `git init`, commit an initial state, then `apg init`; from the main checkout run `apg project start <name>` and work inside its worktree.",
            dir.display()
        )
    })
}

/// True when `git status --porcelain` would be empty: no tracked changes and
/// no untracked non-ignored files (ignored content — `apg/.trans/`,
/// `apg/.worktrees/` — never counts).
fn repo_is_clean(repo: &git2::Repository) -> bool {
    RepoStatusSource::untracked_only(repo)
        .capture()
        .map(|collection| collection.is_clean())
        .unwrap_or(false)
}

/// Canonicalizes a path for comparison, falling back to the lexical path.
pub(crate) fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Canonicalize a path whose leaf may no longer exist (a staged deletion):
/// canonicalize the deepest existing ancestor and re-append the missing
/// components. Falls back to the lexical path when nothing resolves. Needed
/// because `std::fs::canonicalize` follows symlinks only through existing
/// components — a removed file would otherwise compare un-canonicalized
/// against the canonical workdir (the `/var` → `/private/var` macOS alias).
pub(crate) fn canonical_allow_missing(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(base) = std::fs::canonicalize(&cur) {
            let mut out = base;
            for name in tail.iter().rev() {
                out.push(name);
            }
            return out;
        }
        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
            return path.to_path_buf();
        };
        tail.push(name);
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent.to_path_buf(),
            _ => return path.to_path_buf(),
        }
    }
}

/// The head commit sha of the repo, or `None` when HEAD is unborn or missing.
pub(crate) fn head_sha(repo: &git2::Repository) -> Option<String> {
    let head = repo.head().ok()?;
    head.peel_to_commit().ok().map(|c| c.id().to_string())
}

/// True when the checkout containing `dir` is clean (`git status --porcelain`
/// empty, ignoring gitignored content). Used by `project start`/`project
/// merge` to refuse operating on a dirty main checkout (R2).
pub fn checkout_clean(dir: &Path) -> bool {
    match discover_repo(dir) {
        Ok(repo) => repo_is_clean(&repo),
        Err(_) => false,
    }
}

/// True when the ignore rules of the checkout containing `main_root` cover
/// `path` (the project worktree location must be gitignored — a nested
/// checkout that is not ignored would dirty the main checkout forever; the
/// ingestor also uses it to keep gitignored build trees out of the graph).
///
/// `path` may be handed in any spelling a scan produces: an absolute scanner
/// path (possibly through a `/var` → `/private/var` symlink), or a
/// repo-relative identity. libgit2's ignore lookup wants a workdir-relative
/// path, so an absolute input is made relative to the canonicalized workdir
/// first (a path outside the checkout is not ignored); a relative input is
/// taken as already workdir-relative.
///
/// A **tracked** path is never reported ignored: Git's ignore rules apply to
/// untracked content only, and the scan's walk emits every tracked file, so
/// treating a tracked file that happens to match an ignore glob as ignored
/// would silently drop it from the graph (the walk's claim and the ingestor's
/// blacklist must agree — `requirements.constraint.structural-file-graphing-scope`:
/// every Git-tracked file is graphed). The checkout-identity use — an untracked
/// worktree-location probe — is unaffected.
pub fn path_is_ignored(main_root: &Path, path: &Path) -> bool {
    let Ok(repo) = discover_repo(main_root) else {
        return false;
    };
    let Some(workdir) = repo.workdir() else {
        return false;
    };
    let rel = if path.is_absolute() {
        match canonical_allow_missing(path).strip_prefix(canonical_allow_missing(workdir)) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => return false,
        }
    } else {
        path.to_path_buf()
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    // Index-blind rule lookup: decline a tracked path before consulting the
    // rules. A tracked path that is staged as deleted is absent from the index
    // and falls through to the rules, which is correct — it is being removed.
    if repo
        .index()
        .ok()
        .and_then(|index| index.get_path(&rel, 0).map(|_| ()))
        .is_some()
    {
        return false;
    }
    repo.status_should_ignore(&rel).unwrap_or(false)
}

/// Captures the current git state of the repo containing `dir`: HEAD sha plus
/// tree cleanliness. The repo is resolved by walking up, so passing a
/// subdirectory (a scanned module dir, or the `apg/` layout root) observes the
/// whole repo's state.
///
/// The content-identity key is [`filtered_tree_identity`]: the backlog
/// (`apg/backlog/**`) is excluded from both the tracked HEAD-tree fold and the
/// working-tree status-entry fold, so a backlog-only commit or edit never moves
/// the key. `clean` stays the raw status emptiness (display only); the key is
/// the verdict input.
///
/// Both facts fold from ONE [`StatusCollection`] captured through a
/// [`StatusSource`] (one status walk, rename detection off).
pub fn git_state(dir: &Path) -> GitState {
    let Ok(repo) = git2::Repository::discover(dir) else {
        return GitState {
            sha: None,
            clean: false,
            content_key: None,
        };
    };
    let Some(sha) = head_sha(&repo) else {
        return GitState {
            sha: None,
            clean: false,
            content_key: None,
        };
    };
    match RepoStatusSource::scan(&repo).capture() {
        Some(collection) => git_state_from(&repo, sha, &collection),
        // A failed walk fails closed: not clean, and no verifiable identity (a
        // missing content key reads stale).
        None => GitState {
            sha: Some(sha),
            clean: false,
            content_key: None,
        },
    }
}

/// Folds a captured [`StatusCollection`] into a [`GitState`] under `sha`, so a
/// caller that took the one collection can reuse it for the delta and manifest
/// without a second walk. Cleanliness and the content key both come from
/// `collection`; `sha` is the HEAD the caller resolved.
pub fn git_state_from(
    repo: &git2::Repository,
    sha: String,
    collection: &StatusCollection,
) -> GitState {
    let content_key = tree_identity(repo).map(|tree_key| collection.fold(&tree_key).1);
    GitState {
        sha: Some(sha),
        clean: collection.is_clean(),
        content_key,
    }
}

/// FNV-1a 64-bit over `bytes`, folded into `h` (a small, dependency-free,
/// deterministic digest — equal bytes always give equal digests across
/// processes; it is only ever compared within the same binary's rule).
fn fnv1a(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// One `git status` entry flattened to plain data, so [`fold_status_entries`]
/// needs no repository, index or filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: String,
    /// The entry's `git2` status bits.
    pub bits: u32,
    /// The staged (index) blob oid for the path, when it is in the index.
    pub index_oid: Option<String>,
    /// The working-tree file's bytes, when the path is an existing file.
    pub content: Option<Vec<u8>>,
}

/// Folds one status collection into `(clean, content_key)`: clean when the
/// collection is empty, and the content-identity digest over the HEAD sha plus
/// each entry's path, status bits, index oid and working-tree bytes. Entries
/// are sorted by `(path, bits)` first, so the digest is order-independent.
pub fn fold_status_entries(head: &str, entries: &[StatusEntry]) -> (bool, String) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV offset basis
    fnv1a(&mut h, head.as_bytes());
    let mut ordered: Vec<&StatusEntry> = entries.iter().collect();
    ordered.sort_by(|a, b| (a.path.as_str(), a.bits).cmp(&(b.path.as_str(), b.bits)));
    for e in ordered {
        fnv1a(&mut h, e.path.as_bytes());
        fnv1a(&mut h, &e.bits.to_le_bytes());
        if let Some(oid) = &e.index_oid {
            fnv1a(&mut h, oid.as_bytes());
        }
        if let Some(bytes) = &e.content {
            fnv1a(&mut h, bytes);
        }
    }
    (entries.is_empty(), format!("{h:016x}"))
}

/// One index entry flattened to plain data: the tracked-file half of a status
/// collection, so the manifest builder can consume it without a repository
/// handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// The workdir-relative, `/`-separated path.
    pub path: String,
    /// The git file mode (regular, symlink, gitlink, …).
    pub mode: u32,
    /// The staged blob/commit object id.
    pub oid: String,
    /// The `git2` index-entry flags (the stage bits select a merge stage).
    pub flags: u16,
}

/// One rename's old path carried beside its status entry. Rename detection is
/// OFF for every collection this module captures, so this is normally empty; it
/// is inert parity data for the delta fold and is never digested into the
/// content key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameOld {
    /// The entry's working-tree path (the status entry's own path).
    pub path: String,
    /// The old path the entry's diff delta names.
    pub old: String,
}

/// The one git status collection: the index entries and the flattened status
/// entries captured together, with rename detection off. Cleanliness, the
/// content key, the delta and the manifest all derive from this one value, so a
/// scan never walks git status twice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusCollection {
    /// The flattened `git status` entries.
    pub entries: Vec<StatusEntry>,
    /// The index entries read alongside them.
    pub index: Vec<IndexEntry>,
    /// Rename old paths — inert parity data (empty with rename detection off).
    pub renames: Vec<RenameOld>,
}

impl StatusCollection {
    /// The raw clean verdict: the collection holds no status entry. Ignored
    /// content never appears in the collection, so it never dirties this.
    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    /// Folds the collection into `(clean, content_key)` for the given
    /// non-backlog HEAD-tree key: clean is the raw emptiness and the key is the
    /// backlog-filtered status fold. Pure — no repository or filesystem. The
    /// rename old paths are never folded in.
    pub fn fold(&self, tree_key: &str) -> (bool, String) {
        (
            self.is_clean(),
            filtered_status_key(tree_key, &self.entries),
        )
    }
}

/// The seam over the one status collection. [`RepoStatusSource`] captures it
/// from libgit2; a unit test can supply a pure or counting source without a
/// repository.
pub trait StatusSource {
    /// Captures the one collection. `None` when the status walk fails (fail
    /// closed — the caller then has no verifiable identity).
    fn capture(&self) -> Option<StatusCollection>;
}

/// The libgit2-backed [`StatusSource`] for a checkout.
pub struct RepoStatusSource<'a> {
    repo: &'a git2::Repository,
    recurse_untracked_dirs: bool,
}

impl<'a> RepoStatusSource<'a> {
    /// The scan's capture: recursion-enabled untracked directories, ignored
    /// content excluded, rename detection off.
    pub fn scan(repo: &'a git2::Repository) -> Self {
        Self {
            repo,
            recurse_untracked_dirs: true,
        }
    }

    /// The clean probes' historical capture: untracked files only (no
    /// recursion), ignored content excluded, rename detection off.
    pub fn untracked_only(repo: &'a git2::Repository) -> Self {
        Self {
            repo,
            recurse_untracked_dirs: false,
        }
    }
}

impl StatusSource for RepoStatusSource<'_> {
    fn capture(&self) -> Option<StatusCollection> {
        let index = self.repo.index().ok();
        let index_entries: Vec<IndexEntry> = index
            .as_ref()
            .map(|index| {
                index
                    .iter()
                    .map(|entry| IndexEntry {
                        path: String::from_utf8_lossy(&entry.path).into_owned(),
                        mode: entry.mode,
                        oid: entry.id.to_string(),
                        flags: entry.flags,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true)
            .recurse_untracked_dirs(self.recurse_untracked_dirs)
            .include_ignored(false);
        // Rename detection stays off: a rename arrives as a delete+add pair,
        // which keeps the delta's add/remove flattening and the content key
        // bit-identical to the pre-collection capture.
        let statuses = self.repo.statuses(Some(&mut opts)).ok()?;
        let workdir = self.repo.workdir().map(Path::to_path_buf);
        let mut entries = Vec::new();
        let mut renames = Vec::new();
        for entry in statuses.iter() {
            let path = entry.path().unwrap_or_default().to_string();
            let status = entry.status();
            let index_oid = index
                .as_ref()
                .and_then(|index| index.get_path(Path::new(&path), 0))
                .map(|index_entry| index_entry.id.to_string());
            let content = workdir
                .as_ref()
                .map(|wd| wd.join(&path))
                .filter(|full| full.is_file())
                .and_then(|full| std::fs::read(full).ok());
            if status.intersects(git2::Status::INDEX_RENAMED | git2::Status::WT_RENAMED)
                && let Some(old) = entry
                    .head_to_index()
                    .or_else(|| entry.index_to_workdir())
                    .filter(|delta| delta.status() == git2::Delta::Renamed)
                    .and_then(|delta| {
                        delta
                            .old_file()
                            .path()
                            .map(|old| old.to_string_lossy().into_owned())
                    })
            {
                renames.push(RenameOld {
                    path: path.clone(),
                    old,
                });
            }
            entries.push(StatusEntry {
                path,
                bits: status.bits(),
                index_oid,
                content,
            });
        }
        Some(StatusCollection {
            entries,
            index: index_entries,
            renames,
        })
    }
}

/// The `/`-separated repo-relative prefixes whose content the freshness
/// content identity excludes: the backlog item store and the change-set log
/// store. Both are unmodelled content (`apg/config.json` ignores them for the
/// scan), so every path under them is dropped — in both the tracked HEAD-tree
/// fold and the working-tree status fold. Only these prefixes are excluded;
/// every other path keeps moving the key.
const EXCLUDED_PREFIXES: &[&str] = &["apg/backlog", "apg/logs"];

/// True when `path` (a `/`-separated repo-relative path) is an excluded
/// prefix's root or lies under it. Crate-visible so the plan-name resolver
/// reuses the one inert-path predicate rather than declaring a second copy.
pub(crate) fn is_backlog_path(path: &str) -> bool {
    EXCLUDED_PREFIXES.iter().any(|prefix| {
        path == *prefix
            || path
                .strip_prefix(*prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// True when `path` is an excluded prefix itself or one of its ancestor
/// directories — the only directories [`fold_tree`] opens.
fn is_excluded_prefix_ancestor(path: &str) -> bool {
    EXCLUDED_PREFIXES.iter().any(|prefix| {
        *prefix == path
            || prefix
                .strip_prefix(path)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Folds the HEAD tree into `h`: every entry's path, file mode and object id,
/// skipping each excluded prefix's subtree wholesale. A subtree the walk is not
/// descended into is folded by its object id alone (the id already captures its
/// whole content), so only the union of the excluded prefixes' ancestor chains
/// is opened. Entries are sorted by name so the digest is order-independent.
fn fold_tree(h: &mut u64, repo: &git2::Repository, tree: &git2::Tree<'_>, prefix: &str) {
    let mut entries: Vec<git2::TreeEntry<'_>> = tree.iter().collect();
    entries.sort_by(|a, b| a.name().cmp(&b.name()));
    for entry in entries {
        let name = entry.name().unwrap_or_default();
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if is_backlog_path(&path) {
            continue;
        }
        // Only an excluded prefix's ancestor chain is descended: a non-ancestor
        // subtree's oid captures its whole content, so it is folded whole.
        if entry.kind() == Some(git2::ObjectType::Tree) && is_excluded_prefix_ancestor(&path) {
            if let Ok(subtree) = entry.to_object(repo).and_then(|o| o.peel_to_tree()) {
                fold_tree(h, repo, &subtree, &path);
            }
            continue;
        }
        fnv1a(h, path.as_bytes());
        fnv1a(h, &entry.filemode().to_le_bytes());
        fnv1a(h, entry.id().as_bytes());
    }
}

/// The digest of the non-backlog HEAD tree ([`fold_tree`]), or `None` when the
/// HEAD commit/tree cannot be read (fail closed).
fn tree_identity(repo: &git2::Repository) -> Option<String> {
    let commit = repo.head().ok()?.peel_to_commit().ok()?;
    let tree = commit.tree().ok()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV offset basis
    fold_tree(&mut h, repo, &tree, "");
    Some(format!("{h:016x}"))
}

/// The backlog-filtered status fold over `tree_key` (the non-backlog HEAD-tree
/// key): the working-tree half of the content-identity key. Pure.
fn filtered_status_key(tree_key: &str, entries: &[StatusEntry]) -> String {
    let filtered: Vec<StatusEntry> = entries
        .iter()
        .filter(|entry| !is_backlog_path(&entry.path))
        .cloned()
        .collect();
    fold_status_entries(tree_key, &filtered).1
}

/// The tree/content-identity key with every `apg/backlog/**` path excluded from
/// **both** folds: the tracked HEAD tree ([`tree_identity`], backlog subtree
/// skipped) and the working-tree status collection ([`fold_status_entries`]
/// over the backlog-filtered entries). A backlog-only commit leaves the HEAD
/// tree fold unchanged and a backlog-only working-tree edit is dropped before
/// the status fold, so neither moves the key; every non-backlog path still
/// folds, so any other commit or edit moves it.
///
/// `None` when the HEAD tree cannot be read — fail closed, because an
/// unverifiable identity never matches a recorded key.
pub fn filtered_tree_identity(repo: &git2::Repository, entries: &[StatusEntry]) -> Option<String> {
    let tree_key = tree_identity(repo)?;
    Some(filtered_status_key(&tree_key, entries))
}

/// The recorded state of the scan that built the live DB (its own `Scan` row,
/// [`db_recorded_scan`]).
///
/// The freshness verdict compares only `content_key` (the backlog-blind tree
/// identity). `sha` and `clean` are recorded for the staleness renders and the
/// `recorded scan` precondition; they are no longer verdict inputs, so a
/// backlog-only commit (which moves `sha`) or edit (which moves `clean`) never
/// stales the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedScan {
    pub sha: String,
    pub clean: bool,
    /// The content-identity key; `None` on a pre-hardening record (freshness
    /// cannot be verified then).
    pub content_key: Option<String>,
}

/// The outcome of **one** freshness evaluation: the verdict plus the captured
/// checkout state and recorded scan it was derived from, so every
/// refuse-on-stale site renders its reasons from this one capture instead of
/// re-reading git or the database.
///
/// The arm *is* the verdict — [`NotApplicable`](Self::NotApplicable) when there
/// is nothing to compare, [`Fresh`](Self::Fresh) when every input matches,
/// [`Stale`](Self::Stale) when at least one input differs, and
/// [`Contended`](Self::Contended) when the database could not be read at all.
/// The stale/read-failure split is the load-bearing one: a `Stale` verdict
/// always carries a **non-empty** `differing` list, while the `Contended` arm
/// is **never** stale and names no differing input — a database read failure
/// lands there, never in a stale verdict (see
/// [`Contended`](Self::Contended) for the retried/terminal split).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshnessSnapshot {
    /// Nothing to compare: no `db.lbug`, or no git repo / unborn HEAD.
    /// `differing` names the precondition that made it N/A (`"database"` or
    /// `"git sha"`) so the collect-all callers can still report it.
    NotApplicable {
        current: GitState,
        recorded: Option<RecordedScan>,
        differing: Vec<&'static str>,
    },
    /// Every freshness input matches the recorded scan.
    Fresh {
        current: GitState,
        recorded: Option<RecordedScan>,
    },
    /// At least one input differs, each named in `differing` — never empty, so
    /// a stale verdict always names at least one differing input.
    Stale {
        current: GitState,
        recorded: Option<RecordedScan>,
        differing: Vec<&'static str>,
    },
    /// A database read failure: the freshness gather's opening read (or the
    /// [`db_presence`] probe) returned an error — a transient lock/busy failure
    /// retried to the budget, or a terminal failure that never retried. Never
    /// [`Stale`](Self::Stale) and never a differing-input label.
    ///
    /// `database` is the path the read targeted and `current` the captured
    /// checkout state so a render can still name it. `waited`/`budget` are the
    /// retry's own pair, populated only when a transient lock/busy read
    /// retried: `waited` is the total the retry sleeper was asked to wait (zero
    /// when the read never retried — a terminal first read, or the no-retry
    /// presence probe) and `budget` the configured bound it exhausted
    /// ([`FRESHNESS_READ_BUDGET`]; zero for the presence probe and the
    /// zero-budget data probes, which carry no budget). `presence_probe_failure`
    /// is the explicit discriminator: only the no-retry [`db_presence`]
    /// metadata failure is `true` (it keeps its `CONTENDED (database …
    /// unreadable: <cause>)` render shape); every data read failure — a
    /// terminal first read, a zero-budget probe failure, or any other error
    /// reaching the infallible wrapper — is `false` and renders as an
    /// unreadable database with no verdict label.
    Contended {
        current: GitState,
        database: PathBuf,
        waited: Duration,
        budget: Duration,
        /// True only for the [`db_presence`] metadata probe's own failure.
        presence_probe_failure: bool,
        /// The underlying read failure, rendered (`{:#}`) so a refusal site
        /// names the cause from this one snapshot instead of re-probing.
        cause: String,
    },
}

/// The distinguished session [`crate::session::LockOrderRefusal`] carried
/// anywhere in `err`'s chain (downcast match, never the error's message text).
fn lock_order_refusal(err: &anyhow::Error) -> Option<crate::session::LockOrderRefusal> {
    err.chain()
        .find_map(|source| source.downcast_ref::<crate::session::LockOrderRefusal>())
        .cloned()
}

/// True when a freshness read failed on the engine's **transient lock/busy
/// family** — the database is held open by another process (lock) or is being
/// mutated (busy) — rather than being absent, corrupt or permanently
/// unreadable. Pure: it scans only the error's whole message chain (`{err:#}`),
/// so no I/O, clock or global state, and a lock failure wrapped with context
/// still classifies.
///
/// A chain carrying the session's [`crate::session::LockOrderRefusal`] is
/// **never** transient (matched by downcast), even though its wording names
/// `specs.lock`: it is a lock-order refusal the caller releases `specs.lock`
/// for and re-runs, not contention to retry.
///
/// The freshness read's retry arm consumes this to retry a bounded number of
/// times and then refuse as named contention
/// ([`crate::cache::store::Contention`]); a terminal error is never retried.
/// The marker list is deliberately conservative: a missed transient ends as a
/// contention refusal (safe), and a false transient costs only a bounded retry
/// that ends in the same terminal failure.
///
/// The engine's wording is `Could not set lock on file …`; the other markers
/// cover the OS `EWOULDBLOCK`/`EBUSY` wording a wrapped lock failure can carry.
/// Single-word markers match whole words only, so `clock` never classifies.
pub fn is_transient_read_error(err: &anyhow::Error) -> bool {
    if lock_order_refusal(err).is_some() {
        return false;
    }
    let message = format!("{err:#}").to_lowercase();
    const PHRASES: [&str; 8] = [
        "could not set lock",
        "would block",
        // Covers `Resource temporarily unavailable` (EAGAIN/EWOULDBLOCK).
        "temporarily unavailable",
        // Covers `already in use`.
        "in use",
        "database is locked",
        "file is locked",
        "lock conflict",
        "lock timeout",
    ];
    if PHRASES.iter().any(|phrase| message.contains(*phrase)) {
        return true;
    }
    message
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| matches!(word, "lock" | "locked" | "busy"))
}

/// How long a freshness read keeps retrying a transient lock/busy failure
/// before refusing as named contention ([`FreshnessReadFailure`]).
pub const FRESHNESS_READ_BUDGET: Duration = Duration::from_millis(500);

/// One retry step: the caller's injected sleeper is asked to wait this long
/// between attempts. `FRESHNESS_READ_BUDGET / FRESHNESS_READ_STEP` bounds the
/// loop at 20 retries.
pub const FRESHNESS_READ_STEP: Duration = Duration::from_millis(25);

/// The failure value a freshness read (or the [`db_presence`] probe) yields: the
/// database it read, how long the caller's sleeper was asked to wait, the
/// budget that bounded the wait, and the last underlying read error.
///
/// Every failure is wrapped — a terminal one on the first read
/// ([`is_transient_read_error`] false) carries `waited == Duration::ZERO` — so
/// downstream contention rendering reads one uniform value instead of
/// re-deriving the wait. `waited` is the sum of the injected sleeps, never a
/// clock reading. `presence_probe_failure` marks the [`db_presence`] metadata
/// probe's failure, whose render shape differs from a zero-budget terminal
/// data read's.
#[derive(Debug)]
pub struct FreshnessReadFailure {
    /// The database the read targeted (e.g. `<apg_root>/.trans/db.lbug`).
    pub database: PathBuf,
    /// The total the injected sleeper was asked to wait before giving up.
    pub waited: Duration,
    /// The retry budget that bounded `waited` ([`FRESHNESS_READ_BUDGET`]);
    /// `Duration::ZERO` for a probe that performs no retry.
    pub budget: Duration,
    /// True only for the [`db_presence`] metadata probe's failure; every data
    /// read failure carries `false`.
    pub presence_probe_failure: bool,
    /// The last read error (transient on exhaustion, terminal otherwise).
    pub source: anyhow::Error,
}

impl std::fmt::Display for FreshnessReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A terminal first read never retried, so a wait/budget contention claim would misstate it.
        if self.waited.is_zero() {
            return write!(
                f,
                "database `{}` is unreadable: {:#}",
                self.database.display(),
                self.source
            );
        }
        write!(
            f,
            "database `{}` is unreadable — waited {:?} of a {:?} budget for the contention to clear: {:#}",
            self.database.display(),
            self.waited,
            self.budget,
            self.source
        )
    }
}

impl std::error::Error for FreshnessReadFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Run one freshness read, retrying a transient lock/busy failure
/// ([`is_transient_read_error`]) until [`FRESHNESS_READ_BUDGET`] is spent.
///
/// The function never sleeps itself: `sleep` is the caller's injected sleeper,
/// asked to wait [`FRESHNESS_READ_STEP`] between attempts, so the unit tier
/// drives it with no I/O and no clock. The loop is bounded by the accumulated
/// injected wait (at most `FRESHNESS_READ_BUDGET / FRESHNESS_READ_STEP`
/// retries), never by wall time and never unbounded.
///
/// A terminal failure returns at once, no retry. Every failure — terminal or
/// exhausted — is wrapped in [`FreshnessReadFailure`] carrying the database,
/// the waited total (zero for a terminal first read) and the last underlying
/// error, so downstream rendering has one uniform contention value.
///
/// A read error whose chain carries the session's
/// [`crate::session::LockOrderRefusal`] is returned immediately as a direct
/// refusal — one read, no sleep, never wrapped in [`FreshnessReadFailure`] —
/// so the caller can release `specs.lock` and re-run.
pub fn freshness_read_retry<T>(
    database: &Path,
    mut read: impl FnMut() -> anyhow::Result<T>,
    mut sleep: impl FnMut(Duration),
) -> anyhow::Result<T> {
    let mut waited = Duration::ZERO;
    loop {
        match read() {
            Ok(value) => return Ok(value),
            Err(source) => {
                if let Some(refusal) = lock_order_refusal(&source) {
                    return Err(anyhow::Error::new(refusal));
                }
                if !is_transient_read_error(&source) || waited >= FRESHNESS_READ_BUDGET {
                    return Err(anyhow::Error::new(FreshnessReadFailure {
                        database: database.to_path_buf(),
                        waited,
                        budget: FRESHNESS_READ_BUDGET,
                        presence_probe_failure: false,
                        source,
                    }));
                }
                sleep(FRESHNESS_READ_STEP);
                waited += FRESHNESS_READ_STEP;
            }
        }
    }
}

/// One production freshness read through the bounded retry
/// ([`freshness_read_retry`]) with `std::thread::sleep` as the sleeper, yielding
/// the typed [`FreshnessReadFailure`] the freshness facts carry, except that a
/// chain carrying the session's [`crate::session::LockOrderRefusal`] is carried
/// through unwrapped as a direct refusal (outermost refusal, not a
/// [`FreshnessReadFailure`]).
///
/// [`freshness_read_retry`] wraps every non-refusal failure — terminal or
/// exhausted — in that one error type, so the downcast recovers it unchanged;
/// the fallback keeps the projection total and panic-free for any other error.
fn freshness_read<T>(
    database: &Path,
    read: impl FnMut() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    freshness_read_retry(database, read, std::thread::sleep).map_err(|err| {
        if let Some(refusal) = lock_order_refusal(&err) {
            return anyhow::Error::new(refusal);
        }
        match err.downcast::<FreshnessReadFailure>() {
            Ok(failure) => anyhow::Error::new(failure),
            Err(source) => anyhow::Error::new(FreshnessReadFailure {
                database: database.to_path_buf(),
                waited: Duration::ZERO,
                budget: FRESHNESS_READ_BUDGET,
                presence_probe_failure: false,
                source,
            }),
        }
    })
}

/// The recorded state of the scan that built the live DB, read from the DB's
/// **own** single `Scan` row (SCAN_HEAD) in `<apg_root>/.trans/db.lbug` — the
/// DB's account of itself, with an unreadable database reported as a read
/// failure rather than as an absent row.
///
/// The recorded `Scan` row is read over the handle-free live session request
/// ([`crate::session::request`] query operation), with no `Database::new`,
/// `Connection::new` or direct lbug open; the read never modifies the DB.
/// Three outcomes:
///
/// - `Err` — the database itself could not be read: a failed session request
///   or an `error` response, or a failing query;
/// - `Ok(None)` — the database is readable but carries no usable recorded
///   scan: no `Scan` row, an empty `git_sha` (a non-git scan), a `git_clean`
///   that is neither `"true"` nor `"false"`, or an empty `content_key` (a
///   pre-hardening DB, parsed to `content_key: None`);
/// - `Ok(Some(_))` — one usable row.
///
/// Every field is parsed from the row itself: an empty `git_sha` means
/// non-git, `git_clean` is `"true"`/`"false"`, and an empty `content_key` is
/// `None`.
///
/// This is the freshness-scoped read: the retry/contention arm distinguishes
/// "unreadable now" from "nothing recorded" instead of collapsing both into an
/// absent row. [`db_recorded_scan`] is its fail-closed legacy projection.
pub fn db_recorded_scan_result(apg_root: &Path) -> anyhow::Result<Option<RecordedScan>> {
    let request = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({
            "cypher": "MATCH (s:Scan) RETURN s.git_sha AS git_sha, s.git_clean AS git_clean, s.content_key AS content_key"
        }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    let mut first: Option<serde_json::Value> = None;
    for response in crate::session::request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response.error.unwrap_or_else(|| "query failed".to_string())
            );
        }
        if first.is_none() {
            first = response.rows.into_iter().next();
        }
    }
    let Some(serde_json::Value::Object(object)) = first else {
        return Ok(None);
    };
    let Some(sha) = object.get("git_sha").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    if sha.is_empty() {
        return Ok(None);
    }
    let clean = match object.get("git_clean").and_then(|v| v.as_str()) {
        Some("true") => true,
        Some("false") => false,
        _ => return Ok(None),
    };
    let key = object
        .get("content_key")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Ok(Some(RecordedScan {
        sha: sha.to_string(),
        clean,
        content_key: (!key.is_empty()).then_some(key.to_string()),
    }))
}

/// The recorded state of the scan that built the live DB, read from the DB's
/// **own** single `Scan` row (SCAN_HEAD) in `<apg_root>/.trans/db.lbug` — the
/// DB's account of itself. This row is the ONE recorded-state source of the
/// freshness check ([`is_fresh`]).
///
/// The fail-closed legacy projection of [`db_recorded_scan_result`]: every
/// failure — a missing, unopenable or locked DB, or a readable DB with no
/// usable row (no `Scan` row; an empty `git_sha`; a `git_clean` other than
/// `"true"`/`"false"`; an empty `content_key`) — is `None`, and it never
/// panics. A caller that must distinguish "unreadable now" from "nothing
/// recorded" uses [`db_recorded_scan_result`].
pub fn db_recorded_scan(apg_root: &Path) -> Option<RecordedScan> {
    db_recorded_scan_result(apg_root).ok().flatten()
}

/// True when `<apg_root>/.trans/db.lbug` exists, false when the filesystem
/// reports it absent ([`std::io::ErrorKind::NotFound`] alone); any other
/// metadata error — permission, symlink loop, I/O — is a named
/// [`FreshnessReadFailure`] carrying the database path and the underlying
/// error, never a silent "absent".
///
/// The probe is a single `try_exists` metadata read, not a data read: it
/// performs no retry, so a failure carries a zero wait and a zero budget
/// (there is no retry wait to claim).
pub fn db_presence(apg_root: &Path) -> Result<bool, FreshnessReadFailure> {
    let database = db_path(apg_root);
    database
        .try_exists()
        .map_err(|source| FreshnessReadFailure {
            database,
            waited: Duration::ZERO,
            budget: Duration::ZERO,
            presence_probe_failure: true,
            source: source.into(),
        })
}

/// Fold the schema-shape and authored-digest probes' outcomes into the
/// freshness inputs they contribute, or the availability failure that makes the
/// read contended.
///
/// **PURE**: no git, filesystem, database or process access — [`freshness_facts`]
/// runs the two probes and this only folds their results, so the unit tier can
/// pass values and assert each arm.
///
/// The arm map:
///
/// - a probe whose session-backed read was refused on lock order
///   ([`SeedFallback::LockOrder`]) returns the distinguished
///   [`crate::session::LockOrderRefusal`] directly as this function's anyhow
///   error (outermost refusal, never a [`FreshnessReadFailure`]) — even when a
///   schema mismatch was also seen — so the freshness gather caller can release
///   `specs.lock` and re-run;
/// - a probe that cannot open/read the database
///   ([`SeedFallback::Unreadable`] — unreadable, locked or corrupt) is the
///   availability failure [`FreshnessReadFailure`], wrapped as this function's
///   anyhow error, which [`freshness_snapshot`] renders as
///   [`Contended`](FreshnessSnapshot::Contended) — never a differing-input
///   label;
/// - a schema probe on an **openable** database whose table shape differs
///   ([`SeedFallback::IncompatibleSchema`]) is the `"schema"` verdict, never
///   contention — and a schema-broken database keeps that label even when the
///   authored probe then cannot read it, because the database itself opened;
/// - a readable authored-digest divergence (`Ok(false)`) is the
///   `"authored digest"` verdict.
///
/// The labels keep the gather's order: `"schema"` before `"authored digest"`.
pub fn seed_freshness_inputs(
    database: &Path,
    schema: Result<(), SeedFallback>,
    authored: Result<bool, SeedFallback>,
) -> anyhow::Result<Vec<&'static str>> {
    let failure = |source: String| {
        anyhow::Error::new(FreshnessReadFailure {
            database: database.to_path_buf(),
            waited: Duration::ZERO,
            budget: Duration::ZERO,
            presence_probe_failure: false,
            source: anyhow::Error::msg(source),
        })
    };
    let mut differing: Vec<&'static str> = Vec::new();
    let schema_broken = match schema {
        Ok(()) => false,
        Err(SeedFallback::Unreadable(source)) => return Err(failure(source)),
        Err(SeedFallback::LockOrder(refusal)) => {
            return Err(anyhow::Error::new(refusal.clone()));
        }
        Err(_) => {
            differing.push("schema");
            true
        }
    };
    match authored {
        Ok(true) => {}
        Ok(false) => differing.push("authored digest"),
        // A schema-broken (but openable) database keeps its `"schema"` label: an
        // authored read failure on it is a digest that could not be computed —
        // the old `"authored digest"` verdict — never contention.
        Err(SeedFallback::Unreadable(source)) if !schema_broken => {
            return Err(failure(source));
        }
        Err(SeedFallback::LockOrder(refusal)) => {
            return Err(anyhow::Error::new(refusal.clone()));
        }
        Err(_) => differing.push("authored digest"),
    }
    Ok(differing)
}

/// The probe-injected freshness gather: the same labels, order and verdict
/// logic as [`freshness_facts`], with every database fact supplied by a caller
/// probe so the session server can evaluate freshness on its held handle with
/// no nested `crate::session::request`.
///
/// `presence` is the caller's database-presence probe (production passes
/// [`db_presence`] over `apg_root`), so a pure unit test can supply it without
/// filesystem I/O — `false` yields the `"database"` absence and a metadata
/// error stays a [`FreshnessReadFailure`]. `recorded_scan` and `pending_state`
/// run through the bounded retry ([`freshness_read`]); the schema and
/// authored-digest probes fold through [`seed_freshness_inputs`]. The tree-side
/// authored digest runs once per evaluation; an `Err` whose chain carries the
/// session's [`crate::session::LockOrderRefusal`] propagates out of this gather
/// as a direct refusal (outermost refusal, not a [`FreshnessReadFailure`]),
/// while any other tree-probe error folds to `false` and yields the `"authored
/// digest"` difference (and pushes the `"authored ingest"` label beside the DB
/// facts and on the `recorded scan` short-circuit).
#[allow(clippy::too_many_arguments)]
pub(crate) fn freshness_facts_with_probes(
    apg_root: &Path,
    state: &GitState,
    mut presence: impl FnMut() -> Result<bool, FreshnessReadFailure>,
    mut recorded_scan: impl FnMut() -> anyhow::Result<Option<RecordedScan>>,
    mut pending_state: impl FnMut() -> anyhow::Result<bool>,
    mut schema: impl FnMut() -> Result<(), crate::artifacts::probe::SeedFallback>,
    mut authored_digest: impl FnMut() -> Result<String, crate::artifacts::probe::SeedFallback>,
    mut tree_authored_digest: impl FnMut() -> anyhow::Result<String>,
) -> anyhow::Result<(bool, Option<RecordedScan>, Vec<&'static str>)> {
    if !presence()? {
        return Ok((false, None, vec!["database"]));
    }
    if state.sha.is_none() {
        return Ok((true, None, vec!["git sha"]));
    };
    let database = db_path(apg_root);
    // One tree authored-ingest probe per evaluation: every path that can reach
    // a `Stale` verdict uses it, the `recorded scan` short-circuit included.
    let tree_authored = tree_authored_digest();
    let tree_ingest_failed = tree_authored.is_err();
    if let Err(err) = &tree_authored
        && let Some(refusal) = lock_order_refusal(err)
    {
        return Err(anyhow::Error::new(refusal));
    }
    let Some(rec) = freshness_read(&database, &mut recorded_scan)? else {
        let mut differing = vec!["recorded scan"];
        if tree_ingest_failed {
            differing.push("authored ingest");
        }
        return Ok((true, None, differing));
    };
    let mut differing: Vec<&'static str> = Vec::new();
    if freshness_read(&database, &mut pending_state)? {
        differing.push("pending state");
    }
    let schema = schema();
    let authored = match authored_digest() {
        Ok(db) => match &tree_authored {
            Ok(tree) => Ok(tree == &db),
            Err(err) => match lock_order_refusal(err) {
                Some(refusal) => return Err(anyhow::Error::new(refusal.clone())),
                None => Ok(false),
            },
        },
        Err(fallback) => Err(fallback),
    };
    differing.extend(seed_freshness_inputs(&database, schema, authored)?);
    if tree_ingest_failed {
        differing.push("authored ingest");
    }
    // The verdict's tree comparison is the content-identity key alone: it folds
    // the backlog-blind HEAD tree and working-tree status, so a backlog-only
    // commit or edit never differs while every non-backlog commit/edit does. The
    // recorded raw HEAD sha and cleanliness are NOT compared — a backlog-only
    // commit moves the sha and a backlog-only edit moves the cleanliness, but
    // neither moves content, so comparing them would stale a backlog-blind key.
    match rec.content_key.as_deref() {
        // Pre-hardening (or an unreadable current identity): freshness cannot
        // be verified.
        None => differing.push("content key"),
        Some(rec_key) => {
            if state.content_key.as_deref() != Some(rec_key) {
                differing.push("content key");
            }
        }
    }
    Ok((true, Some(rec), differing))
}

/// The digest-aware session gather: collects the freshness facts from **one**
/// live per-worktree session on `<apg_root>/.trans/db.lbug` and the caller's
/// already-captured [`GitState`]: whether `db.lbug` exists, its own
/// [`RecordedScan`] row (when readable) and the other DB facts (pending state,
/// schema, authored digest), folded into the list of inputs that differ
/// (empty = fresh). Delegates to [`freshness_facts_with_probes`] with the
/// session-request probes
/// ([`db_recorded_scan_result`], [`crate::artifacts::db::db_has_pending_state_result`],
/// [`crate::artifacts::probe::validate_compatible`],
/// [`crate::artifacts::probe::seed_authored_identity`],
/// [`crate::artifacts::probe::tree_authored_identity`]).
///
/// The presence precondition is [`db_presence`]: `NotFound` alone is the
/// `"database"` absence; any other metadata error is the facts' `Err`, a named
/// read failure rather than a silent absence.
///
/// Only the `NotApplicable` preconditions — `"database"` and `"git sha"` — are
/// reported alone: without them the remaining inputs cannot be evaluated. The
/// `"recorded scan"` short-circuit still probes the tree through
/// [`crate::artifacts::probe::tree_authored_identity`] and is accompanied by
/// `"authored ingest"` when that probe errors. [`freshness_snapshot`] is the
/// digest-free write-path wrapper over [`freshness_snapshot_with_probes`] with
/// inert agreeing digest closures, so its evaluation consults the content key
/// and DB probes alone, not these digest probes.
///
/// The recorded `Scan` row is read over the handle-free live session request
/// ([`crate::session::request`] query operation), with no `Session::open`,
/// `Connection::new` or `Database::new`. The pending-state
/// probe runs through the bounded retry ([`freshness_read`] over
/// [`freshness_read_retry`], with `std::thread::sleep` as the production
/// sleeper) against the same `db.lbug` path. A terminal or budget-exhausted
/// read failure is the facts' `Err`, which [`freshness_snapshot`] renders as
/// [`Contended`](FreshnessSnapshot::Contended) — carrying the failure's cause
/// and, only when the read retried, its waited/budget pair — never a
/// differing-input label. A request failure (or a failed session attach/start)
/// is likewise that terminal `Err`.
///
/// The tree authored-ingest probe
/// ([`crate::artifacts::probe::tree_authored_identity`]) runs once per evaluation
/// on every path that can reach a `Stale` verdict. When it returns `Err`, the
/// `"authored ingest"` differing label is pushed beside the DB facts and
/// probes folded by [`seed_freshness_inputs`].
///
/// The schema-shape ([`crate::artifacts::probe::validate_compatible`]) and authored
/// digest ([`crate::artifacts::probe::seed_authored_identity`] against the tree
/// probe) probes are folded by the pure [`seed_freshness_inputs`]: a
/// **readable** database's mismatch stays a verdict (`"schema"`,
/// `"authored digest"`), while a probe that cannot open/read the database
/// ([`SeedFallback::Unreadable`]) is this function's `Err` — named contention,
/// never a differing-input label. An `IncompatibleSchema` probe opened the
/// database, so it stays the `"schema"` verdict. A session-backed probe's
/// distinguished [`crate::session::LockOrderRefusal`] — on any of the session
/// reads in the gather — propagates out of this function as a direct refusal
/// (outermost `LockOrderRefusal`), never wrapped in
/// [`FreshnessReadFailure`].
///
/// The recorded-vs-current tree comparison is the backlog-blind content key
/// ([`filtered_tree_identity`]) only; the recorded raw HEAD sha and cleanliness
/// are **not** verdict inputs, so a commit or working-tree change confined to
/// `apg/backlog/**` stays fresh. Any non-backlog divergence moves the key.
fn freshness_facts(
    apg_root: &Path,
    state: &GitState,
) -> anyhow::Result<(bool, Option<RecordedScan>, Vec<&'static str>)> {
    let database = db_path(apg_root);
    freshness_facts_with_probes(
        apg_root,
        state,
        || db_presence(apg_root),
        || db_recorded_scan_result(apg_root),
        || crate::artifacts::db::db_has_pending_state_result(apg_root),
        || crate::artifacts::probe::validate_compatible(&database),
        || crate::artifacts::probe::seed_authored_identity(&database),
        || crate::artifacts::probe::tree_authored_identity(apg_root),
    )
}

/// Maps already-captured freshness facts to the [`FreshnessSnapshot`] verdict.
///
/// **PURE**: no git, filesystem, database or process access — the caller
/// ([`freshness_snapshot`]) does the one capture and this only folds it, so the
/// unit tier can test the verdict in memory. `NotApplicable` when there is no
/// database or no HEAD sha (not a repo / unborn HEAD); `Fresh` when the
/// differing-label set is empty; `Stale` carrying the non-empty label set
/// otherwise — so a stale verdict can never render an empty `differing` list.
pub fn classify_freshness(
    current: GitState,
    recorded: Option<RecordedScan>,
    database_present: bool,
    differing: Vec<&'static str>,
) -> FreshnessSnapshot {
    if !database_present || current.sha.is_none() {
        return FreshnessSnapshot::NotApplicable {
            current,
            recorded,
            differing,
        };
    }
    if differing.is_empty() {
        FreshnessSnapshot::Fresh { current, recorded }
    } else {
        FreshnessSnapshot::Stale {
            current,
            recorded,
            differing,
        }
    }
}

/// The [`FreshnessSnapshot::Contended`] arm for a gather `Err`: a typed
/// [`FreshnessReadFailure`] keeps its database, waited/budget pair, presence-
/// probe discriminator and rendered cause, while any other error — a
/// [`crate::session::LockOrderRefusal`] reaching an infallible wrapper —
/// renders with zero waited/budget, the terminal (non-presence) shape, and its
/// rendered text as the cause.
pub(crate) fn contended_snapshot(
    current: GitState,
    database: PathBuf,
    failure: anyhow::Error,
) -> FreshnessSnapshot {
    match failure.downcast::<FreshnessReadFailure>() {
        Ok(failure) => FreshnessSnapshot::Contended {
            current,
            database: failure.database,
            waited: failure.waited,
            budget: failure.budget,
            presence_probe_failure: failure.presence_probe_failure,
            cause: format!("{:#}", failure.source),
        },
        Err(err) => FreshnessSnapshot::Contended {
            current,
            database,
            waited: Duration::ZERO,
            budget: Duration::ZERO,
            presence_probe_failure: false,
            cause: format!("{:#}", err),
        },
    }
}

/// The probe-injected freshness evaluation: **one** pass over the
/// caller-captured [`GitState`] and the caller-supplied probes
/// ([`freshness_facts_with_probes`]), folded by the pure
/// [`classify_freshness`] into a [`FreshnessSnapshot`]. Reads no repository
/// itself. Mirrors [`freshness_snapshot`] so the session server can evaluate
/// the identical verdict from its held handle with zero nested
/// `crate::session::request` calls.
///
/// `presence` is the caller's database-presence probe (production passes
/// [`db_presence`] over `apg_root`; the session server passes its held-handle
/// probe), so a pure int test can supply it without filesystem I/O.
///
/// A facts read failure ([`FreshnessReadFailure`]) is
/// [`Contended`](FreshnessSnapshot::Contended), carrying the captured
/// [`GitState`], the path the read targeted, the failure's rendered cause and
/// the waited/budget pair, exactly as in [`freshness_snapshot`].
///
/// `_authored_digest` and `_tree_authored_digest` are ignored: they remain only
/// for the 8-parameter compatibility signature, and the body forwards inert
/// agreeing digest closures to [`freshness_facts_with_probes`].
#[allow(clippy::too_many_arguments)]
pub fn freshness_snapshot_with_probes(
    apg_root: &Path,
    current: GitState,
    presence: impl FnMut() -> Result<bool, FreshnessReadFailure>,
    recorded_scan: impl FnMut() -> anyhow::Result<Option<RecordedScan>>,
    pending_state: impl FnMut() -> anyhow::Result<bool>,
    schema: impl FnMut() -> Result<(), crate::artifacts::probe::SeedFallback>,
    // Ignored: the write-path snapshot consults no digest probes; the two
    // parameters stay for the 8-parameter compatibility signature.
    _authored_digest: impl FnMut() -> Result<String, crate::artifacts::probe::SeedFallback>,
    _tree_authored_digest: impl FnMut() -> anyhow::Result<String>,
) -> FreshnessSnapshot {
    match freshness_facts_with_probes(
        apg_root,
        &current,
        presence,
        recorded_scan,
        pending_state,
        schema,
        // Inert agreeing digest closures: the write-path snapshot evaluates the
        // content key and the database probes alone.
        || Ok(String::new()),
        || Ok(String::new()),
    ) {
        Ok((database_present, recorded, differing)) => {
            classify_freshness(current, recorded, database_present, differing)
        }
        Err(err) => contended_snapshot(current, db_path(apg_root), err),
    }
}

/// The single freshness evaluation the refuse-on-stale sites share: **one**
/// [`git_state`] read plus **one** pass over the database's own facts,
/// folded by the pure [`classify_freshness`] into a [`FreshnessSnapshot`]
/// carrying the verdict, the captured current [`GitState`] and the recorded
/// [`RecordedScan`]. Delegates to [`freshness_snapshot_with_probes`] with the
/// session-request probes, so a session-server caller and this client entry
/// point evaluate the identical verdict. The one-capture contract: the
/// [`GitState`] is captured into the single local `current` before the call
/// and that same value is passed into [`freshness_snapshot_with_probes`] and
/// carried by the returned snapshot — nothing in the path re-reads, so the
/// verdict, the snapshot's carried state, and any later projection's refusal
/// message all derive from this one capture rather than re-evaluating
/// freshness.
///
/// A facts read failure ([`FreshnessReadFailure`]) — a transient lock/busy read
/// that exhausted the bounded retry, or a terminal read (or presence-probe)
/// error that never retried — is
/// [`Contended`](FreshnessSnapshot::Contended), carrying the captured
/// [`GitState`], the path the read targeted, the failure's rendered cause and
/// the waited/budget pair (both populated only by a retried read; zero for a
/// no-retry presence failure); every readable database folds through
/// [`classify_freshness`] exactly as before.
pub fn freshness_snapshot(apg_root: &Path) -> FreshnessSnapshot {
    let database = db_path(apg_root);
    let current = git_state(apg_root);
    freshness_snapshot_with_probes(
        apg_root,
        current,
        || db_presence(apg_root),
        || db_recorded_scan_result(apg_root),
        || crate::artifacts::db::db_has_pending_state_result(apg_root),
        || crate::artifacts::probe::validate_compatible(&database),
        // Inert placeholders: the write-path snapshot consults no digest probes.
        || Ok(String::new()),
        || Ok(String::new()),
    )
}

/// The content-identity freshness predicate: the live DB is reusable
/// as-is iff it exists AND the current tree's content identity matches the git
/// state recorded in the DB's **own** `Scan` row exactly — recorded HEAD sha,
/// cleanliness and content-identity key all equal the current values. mtime is
/// never consulted: a touch without a byte change stays fresh, a byte edit is
/// stale.
///
/// The verdict is exactly [`freshness_differences_with`]'s — the body is
/// `matches!(freshness_differences_with(apg_root, state),
/// FreshnessSnapshot::Fresh { .. })` — so the predicate and the collect-all
/// form can never disagree. It is the **`Fresh`-only** predicate and fails
/// closed: [`NotApplicable`](FreshnessSnapshot::NotApplicable),
/// [`Stale`](FreshnessSnapshot::Stale) and
/// [`Contended`](FreshnessSnapshot::Contended) are all NOT fresh, so only the
/// `Fresh` arm reuses the DB and an unreadable database is never fresh.
///
/// The DB-existence precondition comes FIRST. The fast-path's action is "reuse
/// the existing DB", so with no `db.lbug` at all there is nothing to reuse →
/// NOT fresh. A missing/pre-hardening recorded key means freshness cannot be
/// verified → NOT fresh. The recorded state is read from the DB alone
/// ([`freshness_facts`]); the DB↔export agreement half has retired, so
/// `graph.jsonl` plays no part in the verdict.
///
/// **Live-session request path**: every database probe in [`freshness_facts`]
/// — the `Scan` row, pending state, table shape, authored digest and the
/// tree-side digest read — goes through the handle-free
/// [`crate::session::request`] to the worktree's live session (one session
/// process; each probe issues one or more query requests); none of them opens
/// a database handle directly.
///
/// **Authored/transient reconciliation**: the
/// DB's own authored/transient digest ([`crate::artifacts::probe::seed_authored_identity`])
/// must also equal the on-disk tree's ([`crate::artifacts::probe::tree_authored_identity`])
/// — the independent source of truth. This is the recovery safety net: a
/// durability commit that re-anchors the DB `Scan` row to the current state
/// cannot mask an authored row the DB dropped, because the DB digest is
/// compared to the tree, never to a value refreshed from the DB. An error
/// computing either digest is NOT fresh (fail closed).
///
/// **Pending state and table shape**: the DB must
/// carry no pending state — no dirty row and no pending-removal identity
/// ([`crate::artifacts::db::db_has_pending_state_result`], over the same
/// session-request path) — because a database left
/// ahead of the last durable state by the retired save model must not be served
/// by the on-disk fast path; and its tables must match this
/// binary's schema ([`crate::artifacts::probe::validate_compatible`]), because a
/// database another binary wrote cannot be reasoned about. Either verdict is
/// NOT fresh (fail closed).
///
/// Every failure **fails closed** (never panics): a missing/unopenable/locked
/// DB, a DB with no readable `Scan` row, or a mismatch all mean "not fresh".
///
/// This is deliberately not `!is_stale`: `is_stale` is N/A (false) when there
/// is no DB or the dir is not a git repo, so `is_stale != !is_fresh` there.
///
/// The final recorded/git comparison consumes the caller's `state` (its `sha`,
/// `clean` and `content_key`) instead of re-reading the tree, so a caller that
/// already captured a [`GitState`] pays for one status walk, not two.
pub fn is_fresh_with_state(apg_root: &Path, state: &GitState) -> bool {
    matches!(
        freshness_differences_with(apg_root, state),
        FreshnessSnapshot::Fresh { .. }
    )
}

/// The collect-all freshness evaluation: the shared gather ([`freshness_facts`])
/// folded by the pure [`classify_freshness`] with the caller's already-captured
/// `state`, returning the shared [`FreshnessSnapshot`] verdict. The contention
/// arm propagates unchanged. It is the collect-all form of
/// [`is_fresh_with_state`] — that predicate and this form can never disagree,
/// because both consume the one [`freshness_facts`] evaluation; the STALE
/// refusal / scan preamble can name every reported input.
///
/// A [`Contended`](FreshnessSnapshot::Contended) database is a read failure,
/// never a differing-input label and never stale: the arm carries the captured
/// checkout state, the path the read targeted, the failure's cause and — only
/// when the read retried — the waited/budget pair, and only the
/// [`Fresh`](FreshnessSnapshot::Fresh) arm means the DB is reusable as-is.
///
/// The label strings (stable — pinned by tests):
///
/// - `"database"` — no `db.lbug` under `apg_root`;
/// - `"git sha"` — the checkout has no HEAD sha (not a git repo / unborn HEAD);
/// - `"recorded scan"` — the DB has no readable, hardening-era `Scan` row;
/// - `"pending state"` — the DB carries pending state left by the retired save
///   model;
/// - `"schema"` — the DB's table shape is not this binary's;
/// - `"authored digest"` — the DB's authored/transient digest differs from the
///   tree's, the tree's digest could not be computed, or the DB digest could
///   not be read on a schema-broken-but-openable database (an unreadable DB
///   digest on a schema-`Ok` database is named contention, not this label);
/// - `"authored ingest"` — the tree authored-ingest probe
///   ([`crate::artifacts::probe::tree_authored_identity`]) errored, so a scan of
///   the checkout cannot succeed;
/// - `"content key"` — the recorded content-identity key is absent
///   (pre-hardening), the current identity cannot be read, or the key differs
///   from the current tree's. The key folds only non-backlog content, so this
///   names every real commit/working-tree divergence and never a backlog-only
///   one.
///
/// The `NotApplicable` preconditions are `"database"` and `"git sha"` only:
/// without them the remaining inputs cannot be evaluated, so each is reported
/// alone. `"recorded scan"` short-circuits the gather as one
/// differing input — reaching `Stale` while a HEAD sha is present, and
/// `NotApplicable`'s `differing` only when there is none — and may be
/// accompanied by `"authored ingest"` when the authored-ingest probe errors.
/// The remaining labels are collected together, each probe issuing one or more
/// query requests over [`crate::session::request`] to the live session (one
/// session process); there is no read skip.
pub fn freshness_differences(apg_root: &Path, state: &GitState) -> FreshnessSnapshot {
    freshness_differences_with(apg_root, state)
}

/// The collect-all projection of the shared digest-aware freshness evaluation:
/// the snapshot is built from the shared gather ([`freshness_facts`]) folded by
/// the pure [`classify_freshness`] with the caller's already-captured `state`.
/// [`freshness_snapshot`] no longer uses this gather — it is the digest-free
/// write-path wrapper over [`freshness_snapshot_with_probes`] with inert
/// agreeing digest closures, evaluating the content key and database probes
/// alone.
/// [`NotApplicable`](FreshnessSnapshot::NotApplicable) is NOT short-circuited:
/// it carries its precondition label (`"database"` or `"git sha"`) exactly as
/// the collect-all form always has. The label set and the `Fresh`
/// partition match the shared snapshot.
///
/// A gather `Err` (a database read failure — a transient lock/busy read that
/// exhausted the bounded retry, or a terminal read/presence error that never
/// retried) is the [`Contended`](FreshnessSnapshot::Contended) arm — never a
/// differing-input label — carrying the captured [`GitState`], the path the
/// read targeted, the rendered cause and the waited/budget pair (both populated
/// only by a retried read; zero for a no-retry presence failure). A
/// distinguished [`crate::session::LockOrderRefusal`] reaching this infallible
/// wrapper is likewise `Contended` with waited zero and the refusal text as the
/// cause; callers that must release `specs.lock` and re-run use
/// [`freshness_differences_with_result`].
pub fn freshness_differences_with(apg_root: &Path, state: &GitState) -> FreshnessSnapshot {
    freshness_differences_with_result(apg_root, state)
        .unwrap_or_else(|err| contended_snapshot(state.clone(), db_path(apg_root), err))
}

/// The fallible collect-all freshness evaluation: the shared gather
/// ([`freshness_facts`]) folded by [`classify_freshness`] exactly like
/// [`freshness_differences_with`], except that a session-backed probe's
/// distinguished [`crate::session::LockOrderRefusal`] — this process holds
/// `specs.lock` and no live session was discovered, on the schema, DB-authored
/// or tree-authored probe — is returned as an `Err` whose outermost error is
/// that refusal, so the caller can release `specs.lock`, re-ensure the
/// session, re-take `specs.lock` and re-run.
///
/// Every non-lock-order outcome is `Ok(...)` with the identical
/// Fresh / Stale / NotApplicable / Contended snapshot
/// [`freshness_differences_with`] returns (unchanged waited/budget/cause for
/// every read failure).
pub fn freshness_differences_with_result(
    apg_root: &Path,
    state: &GitState,
) -> anyhow::Result<FreshnessSnapshot> {
    match freshness_facts(apg_root, state) {
        Ok((database_present, recorded, differing)) => Ok(classify_freshness(
            state.clone(),
            recorded,
            database_present,
            differing,
        )),
        Err(err) => match lock_order_refusal(&err) {
            Some(refusal) => Err(anyhow::Error::new(refusal)),
            None => Ok(contended_snapshot(state.clone(), db_path(apg_root), err)),
        },
    }
}

/// The `&Path` entry point to [`is_fresh_with_state`]: it captures the current
/// [`GitState`] once and runs the one shared predicate. There is no local
/// existence pre-check — the DB-existence precondition is the shared gather's
/// [`db_presence`], so [`std::io::ErrorKind::NotFound`] alone means not fresh
/// while any other metadata read error is classified
/// [`Contended`](FreshnessSnapshot::Contended), also not fresh. Every
/// non-[`Fresh`](FreshnessSnapshot::Fresh) arm is not fresh.
pub fn is_fresh(apg_root: &Path) -> bool {
    is_fresh_with_state(apg_root, &git_state(apg_root))
}

/// The refuse-on-stale predicate, projected from the shared digest-aware
/// freshness evaluation ([`freshness_differences_with`]): **true iff** that
/// snapshot is [`FreshnessSnapshot::Stale`]. It reads the same gather
/// [`is_fresh`] consumes, so the stale verdict stays digest-aware and
/// consistent with the freshness predicate.
///
/// - [`NotApplicable`](FreshnessSnapshot::NotApplicable) → **false**: no
///   `db.lbug` (nothing to be stale), or no git repo / unborn HEAD (no
///   recorded state to compare). These N/A short-circuits are why this is not
///   simply `!is_fresh`.
/// - [`Fresh`](FreshnessSnapshot::Fresh) → **false**: every freshness input
///   matches the recorded scan.
/// - [`Stale`](FreshnessSnapshot::Stale) → **true**: at least one input
///   differs, always named in the snapshot's non-empty `differing` list. A
///   missing/pre-hardening recorded key counts here (freshness cannot be
///   verified).
/// - [`Contended`](FreshnessSnapshot::Contended) → **false**: a database read
///   failure is **never** stale. The split is the read's: a retried transient
///   lock/busy failure is contention, reported with the database path and the
///   waited/budget pair, while a terminal failure is reported by naming the
///   path and its cause and claims no contention (no wait, budget or another
///   process) — neither is a stale verdict.
///
/// The verdict comes from the single snapshot capture — one git read plus one
/// pass over the database's own facts — never a second freshness pass, so the
/// refusal gate and the sites rendering the reasons derive from one evaluation.
/// This is the public refuse-on-stale predicate; its former in-tree callers now
/// take the snapshot directly.
pub fn is_stale(apg_root: &Path) -> bool {
    match freshness_differences_with(apg_root, &git_state(apg_root)) {
        FreshnessSnapshot::Stale { .. } => true,
        FreshnessSnapshot::NotApplicable { .. }
        | FreshnessSnapshot::Fresh { .. }
        | FreshnessSnapshot::Contended { .. } => false,
    }
}

/// `<sha>@<clean>` for a git state, or `-@-` when there is no sha to display.
fn state_str(sha: Option<&str>, clean: bool) -> String {
    match sha {
        Some(s) => format!("{s}@{clean}"),
        None => "-@-".to_string(),
    }
}

/// The refusal message for a stale DB **or a named contention**, or `None` when
/// the snapshot's verdict is fresh (or N/A).
///
/// **One** [`freshness_differences_with`] call over one captured [`git_state`]
/// supplies everything the message renders — the verdict, the captured current
/// [`GitState`], the recorded [`RecordedScan`] and the differing-label list — so
/// the message can never disagree with the verdict it accompanies. It reads the
/// shared digest-aware gather (the same evaluation [`is_fresh`] consumes), so
/// the merge `post_rebuild_guard` pairing stays consistent with the freshness
/// predicate. A
/// [`Stale`](FreshnessSnapshot::Stale) verdict always carries a non-empty
/// `differing`, so the message always names at least one differing input.
///
/// The exact stale shape (stable — pinned by tests) is conditional:
///
/// `graph is stale (recorded <rec>, current <cur>; differing: <labels>) — run `apg scan` before mutating`
///
/// when `<labels>` lacks `authored ingest`; when `<labels>` includes
/// `authored ingest` (the tree authored-ingest probe errored, so a scan of the
/// checkout cannot succeed) the remedy suffix is omitted and the message ends
/// after the differing labels:
///
/// `graph is stale (recorded <rec>, current <cur>; differing: <labels>)`
///
/// `<rec>`/`<cur>` are [`state_str`] (`<sha>@<clean>`, or `-@-` when there is
/// no sha to display) and `<labels>` is the snapshot's differing labels joined
/// by `, `: `database`, `git sha`, `recorded scan`, `authored ingest`,
/// `pending state`, `schema`, `authored digest`, `content key`. The
/// record/current sha and clean are display only; the content key
/// (backlog-blind tree identity) is the tree verdict input, so a backlog-only
/// divergence is never named. A snapshot with no recorded row (the `recorded
/// scan` stale) records `-@-`.
///
/// A [`Contended`](FreshnessSnapshot::Contended) verdict renders the read
/// failure instead, retry-conditionally. When the read retried a transient
/// lock/busy failure, it reports the contention, naming the database path and
/// the waited/budget pair:
///
/// `database `<path>` is unreadable — waited <waited> of a <budget> budget for the contention to clear; retry once the other process finishes (a stale-graph scan is not the fix)`
///
/// When it failed terminally without retrying, it names the database path and
/// the underlying cause and makes no contention claim (no wait, budget or
/// another process):
///
/// `database `<path>` is unreadable: <cause>`
///
/// Neither message says `graph is stale`, and the retried one never asks for
/// `apg scan` — re-running the scan is not the fix for another process holding
/// the database.
pub fn refusal_message(apg_root: &Path) -> Option<String> {
    refusal_message_from_snapshot(freshness_differences_with(apg_root, &git_state(apg_root)))
}

/// Render the refusal message from one already-captured [`FreshnessSnapshot`]
/// — **PURE** data-in/string-out, performing no freshness read, so the session
/// server can render the refusal from its held-handle snapshot without a
/// second evaluation. The message shapes are exactly those of
/// [`refusal_message`].
pub fn refusal_message_from_snapshot(snapshot: FreshnessSnapshot) -> Option<String> {
    match snapshot {
        FreshnessSnapshot::Stale {
            current,
            recorded,
            differing,
        } => {
            let rec = match recorded {
                Some(rec) => state_str(Some(&rec.sha), rec.clean),
                None => state_str(None, false),
            };
            let cur = state_str(current.sha.as_deref(), current.clean);
            let labels = differing.join(", ");
            let remedy = if differing.contains(&"authored ingest") {
                ""
            } else {
                " — run `apg scan` before mutating"
            };
            Some(format!(
                "graph is stale (recorded {rec}, current {cur}; differing: {labels}){remedy}"
            ))
        }
        FreshnessSnapshot::Contended {
            database,
            waited,
            budget,
            cause,
            ..
        } => {
            // A terminal first read never retried, so a wait/budget contention claim would misstate it.
            if waited.is_zero() {
                return Some(format!(
                    "database `{}` is unreadable: {cause}",
                    database.display()
                ));
            }
            Some(format!(
                "database `{}` is unreadable — waited {waited:?} of a {budget:?} budget for the contention to clear; retry once the other process finishes (a stale-graph scan is not the fix)",
                database.display()
            ))
        }
        FreshnessSnapshot::Fresh { .. } | FreshnessSnapshot::NotApplicable { .. } => None,
    }
}

/// The one-line staleness summary `apg scan` prints (requirement 5): recorded
/// `<sha>@<clean>` vs current `<sha>@<clean>` → `STALE`/`FRESH`/`CONTENDED`, or
/// a named read failure when the database cannot be read, evaluated against the
/// *pre-scan* DB before the new scan overwrites it. N/A when the scan is not in
/// a git repo, or when there is no prior scan to be stale.
///
/// The exact line shapes:
///
/// - `Git state: N/A (not a git repo)` — no HEAD sha to compare;
/// - `Git state: no scan yet (current <sha>@<clean>)` — [`db_presence`] reports
///   the database absent ([`std::io::ErrorKind::NotFound`] alone);
/// - `Git state: recorded <rec> vs current <cur> → FRESH` — byte-identical to
///   the pre-collect-all line, with no parenthetical;
/// - `Git state: recorded <rec> vs current <cur> → STALE (differing: <labels>)`
///   — `<labels>` is [`freshness_differences_with`]'s differing list joined by
///   `, `, so every differing freshness input is named. A DB with no readable
///   `Scan` row reports the single `recorded scan` label with recorded `-@-`.
/// - `Git state: recorded -@- vs current <cur> → database `<path>` is
///   unreadable: <cause>` — the snapshot's data read failed terminally (it never
///   retried) after the presence probe passed, so the line names the database
///   and the underlying cause and claims no contention: no `CONTENDED` label and
///   no waited/budget pair. This arm never prints `STALE` and never prints an
///   empty or misleading differing list; the recorded state is `-@-` because
///   nothing about the DB is known.
/// - `Git state: recorded -@- vs current <cur> → CONTENDED (database `<path>`
///   unreadable; waited <waited> of a <budget> budget)` — the same data read
///   retried a transient lock/busy failure and exhausted its bounded budget, so
///   the pair is the one it actually spent. Also `-@-` recorded, never `STALE`,
///   never an empty or misleading differing list.
/// - `Git state: recorded -@- vs current <cur> → CONTENDED (database `<path>`
///   unreadable: <cause>)` — the [`db_presence`] metadata probe itself failed
///   with something other than `NotFound` (permission, symlink loop, I/O). The
///   probe never retries, so the line names only the path and the underlying
///   cause, never a wait/budget it did not spend.
///
/// The verdict is the SAME content-identity rule [`is_fresh_with_state`] uses —
/// it is [`freshness_differences_with`]'s verdict — so the printed line and the
/// fast-path decision can never disagree (a
/// recorded-dirty tree whose content digest changed at the same sha prints
/// STALE, never FRESH followed by a full pipeline run). The one exception is
/// `apg scan --force`: it prints this pre-force verdict and then discards the
/// index and rebuilds anyway, so a FRESH line there is followed by a full
/// pipeline run by design — the forced scan is the only path that overrides the
/// verdict it just printed.
///
/// It builds one [`FreshnessSnapshot`] from the caller's captured `current`
/// ([`freshness_differences_with`] — no separate presence probe or re-read) and
/// renders it through the pure [`staleness_line_from_snapshot`], so every line
/// shape is that renderer's.
pub fn staleness_line(apg_root: &Path, current: &GitState) -> String {
    staleness_line_from_snapshot(freshness_differences_with(apg_root, current))
}

/// The one-line staleness summary rendered from one already-captured
/// [`FreshnessSnapshot`] — **PURE** data-in/string-out, calling no presence
/// probe and performing no freshness read, so every verdict shape can be
/// pinned in memory. The line shapes are exactly those of [`staleness_line`]:
///
/// - `Git state: N/A (not a git repo)` — the captured state carries no HEAD
///   sha ([`FreshnessSnapshot::NotApplicable`]'s `"git sha"` precondition, or
///   any arm carrying a sha-less state);
/// - `Git state: no scan yet (current <sha>@<clean>)` —
///   [`NotApplicable`](FreshnessSnapshot::NotApplicable) with a HEAD sha (no
///   `db.lbug`: the `"database"` precondition);
/// - `Git state: recorded <rec> vs current <cur> → FRESH` — [`Fresh`](FreshnessSnapshot::Fresh);
/// - `Git state: recorded <rec> vs current <cur> → STALE (differing: <labels>)`
///   — [`Stale`](FreshnessSnapshot::Stale), its differing labels joined by
///   `, `;
/// - `Git state: recorded -@- vs current <cur> → database `<path>` is
///   unreadable: <cause>` — a terminal data read that never retried
///   (`waited` zero, `presence_probe_failure` false — whether `budget` is the
///   retry budget, zero for a zero-budget probe failure, or zero for a
///   [`crate::session::LockOrderRefusal`] through the infallible wrapper):
///   names the database and its underlying cause and claims no contention;
/// - `Git state: recorded -@- vs current <cur> → CONTENDED (database `<path>`
///   unreadable; waited <waited> of a <budget> budget)` — a read retried to
///   the budget (`waited` non-zero), keeping the pair it spent;
/// - `Git state: recorded -@- vs current <cur> → CONTENDED (database `<path>`
///   unreadable: <cause>)` — the no-retry presence probe failed
///   (`presence_probe_failure` true): names only the path and cause, never a
///   wait/budget it did not spend.
///
/// `<rec>`/`<cur>` are [`state_str`]; the contention arms print `-@-` for the
/// recorded side because nothing about the database is known.
pub fn staleness_line_from_snapshot(snapshot: FreshnessSnapshot) -> String {
    let current = match &snapshot {
        FreshnessSnapshot::NotApplicable { current, .. }
        | FreshnessSnapshot::Fresh { current, .. }
        | FreshnessSnapshot::Stale { current, .. }
        | FreshnessSnapshot::Contended { current, .. } => current,
    };
    let Some(cur_sha) = current.sha.as_deref() else {
        return "Git state: N/A (not a git repo)".to_string();
    };
    let cur = state_str(Some(cur_sha), current.clean);
    let rec = |recorded: Option<&RecordedScan>| match recorded {
        Some(rec) => state_str(Some(&rec.sha), rec.clean),
        None => state_str(None, false),
    };
    match snapshot {
        FreshnessSnapshot::NotApplicable { .. } => {
            format!("Git state: no scan yet (current {cur})")
        }
        FreshnessSnapshot::Fresh { recorded, .. } => format!(
            "Git state: recorded {} vs current {cur} → FRESH",
            rec(recorded.as_ref())
        ),
        FreshnessSnapshot::Stale {
            recorded,
            differing,
            ..
        } => format!(
            "Git state: recorded {} vs current {cur} → STALE (differing: {})",
            rec(recorded.as_ref()),
            differing.join(", ")
        ),
        FreshnessSnapshot::Contended {
            database,
            waited,
            budget,
            cause,
            presence_probe_failure,
            ..
        } => {
            let verdict = if presence_probe_failure {
                // The no-retry presence probe carries no budget; name only the path and cause.
                format!(
                    "CONTENDED (database `{}` unreadable: {cause})",
                    database.display()
                )
            } else {
                // A terminal data read claims no contention; a retried one keeps its pair.
                contended_staleness_line(&database, waited, budget, &cause)
            };
            format!(
                "Git state: recorded {} vs current {cur} → {verdict}",
                rec(None)
            )
        }
    }
}

/// The [`FreshnessSnapshot::Contended`] arm of [`staleness_line`], rendered
/// from the snapshot's own fields — **PURE** data-in/string-out, calling no
/// presence probe and no freshness read, so the unit tier can pin both shapes
/// in memory.
///
/// A **terminal** read (`waited` zero: it never retried) names the database and
/// the underlying cause and claims no contention:
///
/// `database `<path>` is unreadable: <cause>`
///
/// A **retried** read keeps the spent contention pair:
///
/// `CONTENDED (database `<path>` unreadable; waited <waited> of a <budget> budget)`
pub fn contended_staleness_line(
    database: &Path,
    waited: Duration,
    budget: Duration,
    cause: &str,
) -> String {
    if waited.is_zero() {
        return format!("database `{}` is unreadable: {cause}", database.display());
    }
    format!(
        "CONTENDED (database `{}` unreadable; waited {waited:?} of a {budget:?} budget)",
        database.display()
    )
}

/// Which freshness gate is rendering its refusal — the two call sites that
/// refuse on a non-fresh [`FreshnessSnapshot`].
///
/// The two gates word the same verdict differently (`apg project start`
/// refuses a missing main scan as well as a stale one; `apg plan verify` lets
/// a missing branch graph proceed), so the site selects both the refusing arms
/// and the wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshnessGateSite {
    /// `apg project start`: the main checkout must have a current scan (start
    /// copies it into the branch), so [`FreshnessSnapshot::NotApplicable`] is
    /// refused too.
    ProjectStart,
    /// `apg plan verify`: the branch graph must be current;
    /// [`FreshnessSnapshot::NotApplicable`] (no DB or no git repo) proceeds.
    PlanVerify,
}

/// The freshness gate's decision and refusal line from one already-captured
/// [`FreshnessSnapshot`] — **PURE** data-in/string-out, performing no
/// filesystem, database or git read, so both gates can delegate their verdict
/// and message to it.
///
/// `None` when the gate proceeds: [`Fresh`](FreshnessSnapshot::Fresh) on both
/// sites, and [`NotApplicable`](FreshnessSnapshot::NotApplicable) on
/// [`FreshnessGateSite::PlanVerify`]. `Some(line)` otherwise, reproducing the
/// gate's inline refusal line verbatim, with `project` interpolated only where
/// that line names it:
///
/// `FreshnessGateSite::ProjectStart`:
/// - stale: `refused: the main checkout's scan is stale or missing — `apg
///   project start` copies main's scan into the branch, so main must have a
///   current scan (differing: <labels>)` plus `. Fix: run `apg scan` in the
///   main checkout, then re-run `apg project start <project>`` when `<labels>`
///   lacks `authored ingest` (omitted when it includes it: the authored-ingest
///   probe errored, so a scan of the checkout cannot succeed);
/// - not applicable: the same `stale or missing` line ending `. Fix: run `apg
///   scan` in the main checkout, then re-run `apg project start <project>`.`;
/// - contended, terminal (`waited` zero): `refused: the main checkout's scan
///   is not stale or missing — its database at `<path>` is unreadable:
///   <cause>`;
/// - contended, retried: `refused: the main checkout's scan is not stale or
///   missing — its database at `<path>` is unreadable because another process
///   holds it (waited <waited> of a <budget> budget for the contention to
///   clear). Fix: retry `apg project start <project>` once that process
///   finishes; a stale-graph `apg scan` is not the fix.`
///
/// `FreshnessGateSite::PlanVerify`:
/// - stale: `cannot verify `<project>`: the branch graph is stale (differing:
///   <labels>)` plus ` — run `apg scan` inside the project worktree first (a
///   verdict is only meaningful against a fresh branch graph)` when `<labels>`
///   lacks `authored ingest` (omitted when it includes it);
/// - contended, terminal (`waited` zero): `cannot verify `<project>`: the
///   branch database at `<path>` is unreadable: <cause>`;
/// - contended, retried: `cannot verify `<project>`: the branch database at
///   `<path>` is unreadable — waited <waited> of a <budget> budget for the
///   contention to clear; retry once the other process finishes (a stale-graph
///   `apg scan` is not the fix)`.
///
/// `<labels>` is the snapshot's differing labels joined by `, `, and the
/// contention lines render `waited`/`budget` with `{:?}` — the exact inline
/// formats.
pub fn freshness_gate_refusal(
    snapshot: FreshnessSnapshot,
    site: FreshnessGateSite,
    project: &str,
) -> Option<String> {
    match (site, snapshot) {
        (_, FreshnessSnapshot::Fresh { .. }) => None,
        (FreshnessGateSite::PlanVerify, FreshnessSnapshot::NotApplicable { .. }) => None,
        (FreshnessGateSite::ProjectStart, FreshnessSnapshot::NotApplicable { .. }) => {
            Some(format!(
                "refused: the main checkout's scan is stale or missing — `apg project start` copies main's scan into the branch, so main must have a current scan. Fix: run `apg scan` in the main checkout, then re-run `apg project start {project}`."
            ))
        }
        (FreshnessGateSite::ProjectStart, FreshnessSnapshot::Stale { differing, .. }) => {
            let labels = differing.join(", ");
            let remedy = if differing.contains(&"authored ingest") {
                String::new()
            } else {
                format!(
                    ". Fix: run `apg scan` in the main checkout, then re-run `apg project start {project}`"
                )
            };
            Some(format!(
                "refused: the main checkout's scan is stale or missing — `apg project start` copies main's scan into the branch, so main must have a current scan (differing: {labels}){remedy}"
            ))
        }
        (FreshnessGateSite::PlanVerify, FreshnessSnapshot::Stale { differing, .. }) => {
            let remedy = if differing.contains(&"authored ingest") {
                ""
            } else {
                " — run `apg scan` inside the project worktree first (a verdict is only meaningful against a fresh branch graph)"
            };
            Some(format!(
                "cannot verify `{project}`: the branch graph is stale (differing: {}){remedy}",
                differing.join(", ")
            ))
        }
        (
            FreshnessGateSite::ProjectStart,
            FreshnessSnapshot::Contended {
                database,
                waited,
                budget,
                cause,
                ..
            },
        ) => {
            // A terminal first read never retried, so a contention claim would misstate it.
            if waited.is_zero() {
                return Some(format!(
                    "refused: the main checkout's scan is not stale or missing — its database at `{}` is unreadable: {cause}",
                    database.display()
                ));
            }
            Some(format!(
                "refused: the main checkout's scan is not stale or missing — its database at `{}` is unreadable because another process holds it (waited {waited:?} of a {budget:?} budget for the contention to clear). Fix: retry `apg project start {project}` once that process finishes; a stale-graph `apg scan` is not the fix.",
                database.display()
            ))
        }
        (
            FreshnessGateSite::PlanVerify,
            FreshnessSnapshot::Contended {
                database,
                waited,
                budget,
                cause,
                ..
            },
        ) => {
            // A terminal first read never retried, so a wait/budget contention claim would misstate it.
            if waited.is_zero() {
                return Some(format!(
                    "cannot verify `{project}`: the branch database at `{}` is unreadable: {cause}",
                    database.display()
                ));
            }
            Some(format!(
                "cannot verify `{project}`: the branch database at `{}` is unreadable — waited {waited:?} of a {budget:?} budget for the contention to clear; retry once the other process finishes (a stale-graph `apg scan` is not the fix)",
                database.display()
            ))
        }
    }
}
