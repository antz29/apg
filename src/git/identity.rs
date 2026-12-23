use std::path::{Path, PathBuf};

use crate::registry::RegistryEntry;
use crate::specs;

use super::state::{canonical, discover_repo, head_sha};

// ---------------------------------------------------------------------------
// Repo identity (R7): the walk-up stays the layout resolver; git2 is identity.
// ---------------------------------------------------------------------------

/// The identity of the checkout that contains a walked-up `apg/` layout root.
#[derive(Debug, Clone)]
pub struct RepoIdentity {
    /// Root of the **main** checkout (the repo's original working tree; a
    /// linked worktree's `commondir` parent).
    pub main_root: PathBuf,
    /// Root of the checkout that actually contains the layout — equal to
    /// `main_root` unless the layout lives inside a linked project worktree.
    pub checkout_root: PathBuf,
    /// True when the containing checkout is a linked worktree (≠ main).
    pub is_worktree: bool,
    /// The current branch's shorthand name (`None` when detached or unborn).
    pub branch: Option<String>,
    /// The symbolic HEAD of the **main** checkout — the repo's DEFAULT branch
    /// (R1: project branches come off it; `None` when the main checkout is
    /// detached or unborn).
    pub default_branch: Option<String>,
    /// The current HEAD commit sha (`None` when unborn).
    pub head_sha: Option<String>,
}

/// Resolves the identity of the git checkout containing the walked-up layout
/// root `apg_root` (R7). Gathers the git2 facts — repo discovery, checkout
/// root, worktree topology, HEAD branch/sha and the two default-branch
/// candidates — and delegates the in-memory decision (main-root/worktree
/// topology, layout-divergence refusal, default-branch precedence) to the pure
/// [`identity_decision`].
pub fn repo_identity(apg_root: &Path) -> anyhow::Result<RepoIdentity> {
    let repo = discover_repo(apg_root)?;
    if repo.is_bare() {
        anyhow::bail!(
            "{} is inside a bare git repository — a working checkout is required",
            apg_root.display()
        );
    }
    let workdir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("repository has no working directory"))?;
    let checkout_root = canonical(workdir);
    let gitdir = canonical(repo.path());

    // The default-branch candidates are git2 reads against the main checkout:
    // a linked worktree's common git dir is `<main>/.git`, so its parent is
    // the main root; the main checkout is its own main root.
    let main_root = if repo.is_worktree() {
        crate::cache::common_git_dir(&repo)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| checkout_root.clone())
    } else {
        checkout_root.clone()
    };
    let origin_default = origin_default_branch(&main_root);
    let main_checkout_head = main_checkout_head(&main_root);

    let head = repo.head().ok();
    let detached = repo.head_detached().unwrap_or(true);
    let branch = match &head {
        Some(h) if !detached => h.shorthand().map(str::to_string),
        _ => None,
    };
    let head_sha = head_sha(&repo);

    identity_decision(
        &canonical(apg_root),
        &checkout_root,
        &gitdir,
        branch,
        head_sha,
        origin_default,
        main_checkout_head,
    )
}

/// The pure identity decision behind [`repo_identity`]: data-in/data-out over
/// the git2 facts, with no filesystem, git or process access, so every topology
/// arm can be pinned in memory.
///
/// - `layout` — the canonical walked-up `apg/` layout root;
/// - `checkout_root` — the canonical workdir of the discovered checkout;
/// - `gitdir` — the canonical gitdir (`<main>/.git` for the main checkout,
///   `<main>/.git/worktrees/<name>` for a linked worktree), whose `worktrees`
///   parent component identifies the main root;
/// - `branch` — the current branch shorthand (`None` when detached or unborn);
/// - `head_sha` — the current HEAD commit sha (`None` when unborn);
/// - `origin_default` — the branch `refs/remotes/origin/HEAD` names, if any;
/// - `main_checkout_head` — the main checkout's own symbolic HEAD branch, if
///   any.
///
/// Decides the main-root/worktree topology: a linked worktree's gitdir
/// `<main>/.git/worktrees/<name>` yields `<main>`, any other gitdir yields
/// `checkout_root`; `is_worktree` is `checkout_root != main_root`. Refuses a
/// `layout` that does not sit inside `checkout_root` (R7 divergence). Folds the
/// DEFAULT branch origin-first: `origin_default` is authoritative even while
/// the main checkout itself holds a project branch (the R20 bootstrap state —
/// the branch-without-worktree case git cannot host anywhere else); without an
/// origin default, `main_checkout_head` is the fallback.
pub fn identity_decision(
    layout: &Path,
    checkout_root: &Path,
    gitdir: &Path,
    branch: Option<String>,
    head_sha: Option<String>,
    origin_default: Option<String>,
    main_checkout_head: Option<String>,
) -> anyhow::Result<RepoIdentity> {
    // Main checkout root: a linked worktree's gitdir is
    // `<main>/.git/worktrees/<name>`; the main checkout's gitdir is
    // `<main>/.git`. Deriving from the gitdir keeps the worktree case exact.
    let gitdir_parent = gitdir.parent().unwrap_or(gitdir);
    let main_root = if gitdir_parent.file_name().is_some_and(|n| n == "worktrees") {
        // <main>/.git/worktrees → <main>/.git → <main>
        gitdir_parent
            .parent()
            .and_then(|g| g.parent())
            .unwrap_or(gitdir)
            .to_path_buf()
    } else {
        checkout_root.to_path_buf()
    };

    // R7 invariant: the walked-up apg/ must sit inside the checkout.
    if !layout.starts_with(checkout_root) {
        anyhow::bail!(
            "layout divergence: the walked-up apg/ ({}) is not inside the git checkout ({}) — move the apg/ layout under the checkout root",
            layout.display(),
            checkout_root.display()
        );
    }

    Ok(RepoIdentity {
        is_worktree: checkout_root != main_root.as_path(),
        main_root,
        checkout_root: checkout_root.to_path_buf(),
        branch,
        default_branch: origin_default.or(main_checkout_head),
        head_sha,
    })
}

/// The repo's true default branch: the symbolic target of
/// `refs/remotes/origin/HEAD` (`refs/heads/main` or `refs/remotes/origin/main`).
fn origin_default_branch(main_root: &Path) -> Option<String> {
    let repo = git2::Repository::open(main_root).ok()?;
    let head = repo.find_reference("refs/remotes/origin/HEAD").ok()?;
    let target = head.symbolic_target()?;
    target
        .strip_prefix("refs/heads/")
        .or_else(|| target.strip_prefix("refs/remotes/origin/"))
        .map(str::to_string)
}

/// The main checkout's own symbolic HEAD branch (its checked-out branch).
fn main_checkout_head(main_root: &Path) -> Option<String> {
    let repo = git2::Repository::open(main_root).ok()?;
    let head = repo.head().ok()?;
    if repo.head_detached().unwrap_or(true) {
        return None;
    }
    head.shorthand().map(str::to_string)
}

// ---------------------------------------------------------------------------
// Membership (R3/R4): writes only happen in the project's worktree on the
// project's branch. Reads are always unguarded.
// ---------------------------------------------------------------------------

/// The gitignored directory under the layout that hosts project worktrees.
pub const WORKTREES: &str = ".worktrees";

/// The canonical project worktree location: `<main>/apg/.worktrees/<project>`.
pub fn project_worktree_dir(main_root: &Path, project: &str) -> PathBuf {
    main_root.join(specs::LAYOUT).join(WORKTREES).join(project)
}

// ---------------------------------------------------------------------------
// Lifecycle self-cleanup (merge self-cleanup / delete subcommand): the
// shared git2 helpers the lifecycle flows call. Both tolerate "already gone"
// states — the merge success path cleans up only after a fully successful
// verify → merge → rebuild; a partially-gone project must not turn a
// successful merge into a failure.
// ---------------------------------------------------------------------------

/// Removes the project worktree `project` of the repo containing `main_root`:
/// its registration (the admin gitdir under `<main>/.git/worktrees/<name>`)
/// and its working directory at `<main>/apg/.worktrees/<project>`. Wired to
/// libgit2's `git_worktree_prune` with `prune.valid` set (a merged worktree is
/// valid — the branch still exists until [`delete_branch`] runs) and
/// `prune.working_tree` set (remove the working directory). Tolerates missing,
/// unregistered, or already-pruned worktrees as safe no-ops: a project whose
/// worktree is already gone must still merge cleanly.
///
/// Never touches the main checkout's own worktree — this removes the **linked**
/// worktree named `project`, and the name is validated to be a single-segment
/// local branch name first (callers additionally refuse the default branch
/// before this ever runs).
pub fn remove_worktree(main_root: &Path, project: &str) -> anyhow::Result<()> {
    if !git2::Reference::is_valid_name(&format!("refs/heads/{project}"))
        || project.contains('/')
        || project == "HEAD"
    {
        anyhow::bail!(
            "refused: `{project}` is not a valid project (branch) name — nothing was removed. Fix: use the name `apg project start` accepted."
        );
    }
    let repo = git2::Repository::open(main_root)?;
    let Some(wt) = repo.find_worktree(project).ok() else {
        // No registration to remove; the working dir (if any) is untracked
        // leftovers at the fixed location.
        return Ok(());
    };
    let mut opts = git2::WorktreePruneOptions::new();
    opts.valid(true).working_tree(true);
    if let Err(e) = wt.prune(Some(&mut opts)) {
        // A locked or in-use worktree blocks pruning; a merged-then-failed
        // cleanup must not look like a merge failure.
        anyhow::bail!(
            "cleanup failed: could not remove worktree `{project}` at {} ({e}). Fix: remove it manually (`git worktree remove {project}` or delete {}), then re-run `apg project merge {project}` to finish the cleanup.",
            wt.path().display(),
            project_worktree_dir(main_root, project).display()
        );
    }
    Ok(())
}

/// Deletes the local project branch `refs/heads/<name>` in the repo containing
/// `main_root`. Hard-refuses when `name` equals the repo's default branch —
/// the never-touch-default-branch law: `apg project merge`'s self-cleanup (and
/// `apg project delete`) may never delete `refs/heads/<default>`. Tolerates an
/// already-deleted branch as a safe no-op (a merged branch's ref may already
/// be gone). Callers must remove the project's worktree first — libgit2
/// refuses to delete a branch that is still a linked worktree's HEAD (mirrors
/// `git branch -d`).
pub fn delete_branch(main_root: &Path, name: &str) -> anyhow::Result<()> {
    let identity = repo_identity(main_root)?;
    if identity.default_branch.as_deref() == Some(name) {
        anyhow::bail!(
            "refused: `{name}` is the repo's default branch and is never deleted by lifecycle cleanup. Fix: merge it manually (`git checkout {name} && git merge main`) instead."
        );
    }
    let repo = git2::Repository::open(main_root)?;
    let mut branch = match repo.find_branch(name, git2::BranchType::Local) {
        Ok(b) => b,
        Err(_) => return Ok(()),
    };
    branch.delete()?;
    Ok(())
}

/// The two membership halves (R3):
///
/// - **half 1 (branch)**: the current branch is `project`; and `project` is
///   not the repo's default branch (the default branch — main — is never a
///   mutation place, delivered or not);
/// - **half 2 (worktree)**: the current checkout is the project's worktree at
///   `<main>/apg/.worktrees/<project>` — **or** the bootstrap carve-out (R20):
///   the project branch is the main checkout's own HEAD (the
///   branch-without-worktree state this change-set bootstraps in; git cannot
///   host that branch in any other checkout while the main checkout holds
///   it). The default branch is excluded from the carve-out by half 1.
///
/// Pure: the identity's paths are compared as constructed, with no filesystem
/// canonicalisation. [`repo_identity`] canonicalizes `checkout_root` and
/// `main_root` (and `identity_decision` carries those canonical paths through),
/// so `<main>/apg/.worktrees/<project>` is already the canonical worktree
/// location. `pub(crate)` so the unit/int tiers can exercise the decision on
/// constructed identities.
pub(crate) fn membership_holds(identity: &RepoIdentity, project: &str) -> bool {
    identity.branch.as_deref() == Some(project)
        && identity.default_branch.as_deref() != Some(project)
        && (identity.checkout_root == project_worktree_dir(&identity.main_root, project)
            || !identity.is_worktree)
}

/// The pure project-context decision behind [`require_membership`] and
/// [`require_project_context`]: data-in/data-out over a constructed
/// [`RepoIdentity`], with no filesystem, git, process or registry access, so
/// every membership and context-refusal arm can be pinned in memory.
///
/// - `project` — `Some(name)` judges the named-membership guard (R3: the
///   project's branch and worktree, or the main-checkout carve-out) and
///   refuses through [`membership_refusal`]; `None` judges the universal
///   project context (any project context satisfies it, the default branch
///   never does, a detached or unborn HEAD refuses as no context), deriving
///   the project from the current branch.
/// - `bound_row` — the env-bound registry row (from
///   `crate::registry::require_project`), when present: the checkout root and
///   branch must match the row before any membership or context decision is
///   judged, and a mismatch refuses naming the row's worktree and branch.
///
/// Paths are compared as constructed: [`repo_identity`] yields canonical
/// `checkout_root`/`main_root` paths and the wrapper ([`require_project_context`])
/// canonicalises the bound row's worktree before handing it in, so no filesystem
/// canonicalisation happens in the decision itself.
pub fn project_context_decision(
    identity: &RepoIdentity,
    project: Option<&str>,
    bound_row: Option<&RegistryEntry>,
) -> anyhow::Result<()> {
    if let Some(row) = bound_row
        && (identity.checkout_root != row.worktree
            || identity.branch.as_deref() != row.branch.as_deref())
    {
        // A bound caller refused because it stands outside the row's worktree
        // or branch: name the row's own worktree and branch (not the fixed
        // `<main>/apg/.worktrees/<name>` path) beside the caller's current
        // branch and checkout, so the one repair is to stand in that worktree.
        let current = identity.branch.as_deref().unwrap_or("<detached>");
        let row_branch = row.branch.as_deref().unwrap_or("<detached>");
        return Err(anyhow::anyhow!(
            "mutation refused — project `{}` is registered at {} on branch `{row_branch}`, but you are on branch `{current}` at {}. Fix: run `apg project start {}` from the main checkout, then work inside its worktree.",
            row.name,
            row.worktree.display(),
            identity.checkout_root.display(),
            row.name
        ));
    }
    let target = match project {
        Some(project) => project.to_string(),
        None => match identity.branch.clone() {
            Some(branch) => branch,
            None => anyhow::bail!(
                "mutation refused — no project context: the checkout holds no branch (detached or unborn HEAD). Fix: run `apg project start <name>` from the main checkout and work inside its worktree."
            ),
        },
    };
    if membership_holds(identity, &target) {
        return Ok(());
    }
    if project.is_none() && identity.default_branch.as_deref() == Some(target.as_str()) {
        anyhow::bail!(
            "mutation refused — no project context: you are on branch `{target}`, the repo's default branch, and the default branch is never a mutation place. Fix: run `apg project start <name>` from the main checkout and work inside its worktree."
        );
    }
    Err(membership_refusal(identity, &target))
}

/// The project membership guard (R3): `project` mutations may only run from
/// the project's worktree on the project's branch. Errors name which
/// membership half failed plus one fix line (exit 1 at the CLI).
pub fn require_membership(apg_root: &Path, project: &str) -> anyhow::Result<()> {
    let identity = repo_identity(apg_root)?;
    project_context_decision(&identity, Some(project), None)
}

/// Universal-scope mutations (e.g. the shared `_invariants.jsonl` ledger) have
/// no project argument: R3 — universal artifacts are authored from inside a
/// project like any mutation; scope is orthogonal to mutation context. Any
/// project context satisfies the guard; the default branch still never does.
pub fn require_project_context(apg_root: &Path) -> anyhow::Result<()> {
    let identity = repo_identity(apg_root)?;
    // The registry binding is env-gated: `require_project` returns `None` when
    // `APG_PROJECT` is absent, leaving a raw CLI call's behaviour unchanged.
    let row = crate::registry::require_project(apg_root)?;
    // The registry may store a non-canonical spelling of the worktree (e.g.
    // `/var/folders/...` on macOS), so canonicalise it to match the canonical
    // `checkout_root` before the filesystem-free decision compares them.
    let bound_row = row.map(|mut entry| {
        entry.worktree = canonical(&entry.worktree);
        entry
    });
    project_context_decision(&identity, None, bound_row.as_ref())
}

/// The two-part refusal message (R3 error UX): which membership half failed
/// plus one actionable fix line. `pub(crate)` (test-only re-export in `git`)
/// so the unit tier can exercise every flavour on constructed identities.
pub(crate) fn membership_refusal(identity: &RepoIdentity, project: &str) -> anyhow::Error {
    let current = identity.branch.as_deref().unwrap_or("<detached>");
    let expected = project_worktree_dir(&identity.main_root, project);
    if current != project {
        // Half 1 (branch). The default-branch flavor gets its own message:
        // main is never a mutation place.
        if identity.default_branch.as_deref() == Some(current) {
            return anyhow::anyhow!(
                "mutation refused — membership half 1 (branch) failed: you are on branch `{current}` (the repo's default branch), and the default branch is never a mutation place. Fix: run `apg project start {project}` from the main checkout and work inside its worktree."
            );
        }
        return anyhow::anyhow!(
            "mutation refused — membership half 1 (branch) failed: on branch `{current}`, but `{project}` mutations require branch `{project}`. Fix: run `apg project start {project}` from the main checkout and work inside its worktree."
        );
    }
    if identity.default_branch.as_deref() == Some(project) {
        return anyhow::anyhow!(
            "mutation refused — membership half 1 (branch) failed: `{project}` is the repo's default branch (you are on branch `{current}`), and the default branch is never a mutation place. Fix: run `apg project start <name>` from the main checkout and work inside its worktree."
        );
    }
    // Half 2 (worktree): on the right branch, but this checkout is not the
    // project's worktree (and the bootstrap carve-out does not apply — the
    // carve-out only covers the main checkout holding the project branch).
    anyhow::anyhow!(
        "mutation refused — membership half 2 (worktree) failed: you are on branch `{current}` at {}, which is not the project's worktree (expected {}). Fix: run `apg project start {project}` from the main checkout and work inside its worktree.",
        identity.checkout_root.display(),
        expected.display()
    )
}

// ---------------------------------------------------------------------------
// Identity base
// ---------------------------------------------------------------------------

/// The canonical repository-relative identity base of the checkout containing
/// `root`: the git **toplevel** (the workdir, canonicalized) when `root` is
/// inside a git repository, else `root` itself (the scan-root fallback for a
/// non-git tree). This is the single base every identity-rendering module
/// renders against — the ingestor's File/module identities and the fact cache's
/// cross-checkout re-basing both consume it. A linked worktree resolves to its
/// OWN root, so two checkouts at the same commit mint the same identities.
///
/// The base is canonicalized so a `/var` → `/private/var` symlink cannot make
/// two spellings of one checkout diverge.
pub fn repo_rel(root: &Path) -> PathBuf {
    match git2::Repository::discover(root) {
        Ok(repo) => repo
            .workdir()
            .map(canonical)
            .unwrap_or_else(|| canonical(root)),
        Err(_) => canonical(root),
    }
}
