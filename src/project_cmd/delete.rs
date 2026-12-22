//! `apg project delete` — the explicit abandon act for an unmerged project.

use std::path::Path;

use crate::artifacts::parse_args;
use crate::artifacts::stamp::{serialise::serialise_log, store::StampStore};
use crate::backlog::BacklogState;
use crate::git;
use crate::specs;

use super::{require_apg_root, validate_project_name};

/// `apg project delete <name> [--dump-log]` — the explicit abandon act for a
/// project that is NOT merged. Refuses (naming the actual state + one fix
/// command) unless deleting the branch is safe; on success removes the
/// project's worktree at `<main>/apg/.worktrees/<name>` and deletes
/// `refs/heads/<name>` via the shared project helpers. Discarding the branch's
/// commits is the point — delete does NOT require the branch to be merged.
pub(crate) fn project_delete(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(name) = p.positional.first() else {
        anyhow::bail!("usage: apg project delete <name> [--dump-log] [--requeue <now|next|later>]");
    };
    let dump_log = p.has("dump-log");
    let requeue = if p.has("requeue") {
        let Some(dest) = p.get("requeue") else {
            anyhow::bail!("--requeue requires a destination (expected one of: now, next, later)");
        };
        Some(match dest.as_str() {
            "now" => BacklogState::Now,
            "next" => BacklogState::Next,
            "later" => BacklogState::Later,
            other => anyhow::bail!(
                "invalid --requeue destination `{other}` (expected one of: now, next, later)"
            ),
        })
    } else {
        None
    };
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let apg_root = require_apg_root()?;
    project_delete_at_with_durable(&apg_root, name, dump_log, requeue, durable)?;
    println!(
        "Deleted project `{name}`: removed its worktree and deleted branch `{name}` (its commits were discarded)."
    );
    Ok(())
}

/// Core of `project delete` (split from the CLI wrapper so tests drive it
/// against a fixture root). The refusal preflight mirrors `refuse_start`: each
/// refusal names the actual state and one fix command (delete-refuses-unsafe).
/// Safe-to-delete means: valid project name; the branch is NOT the default
/// branch; the branch is NOT the main checkout's current branch (there is
/// nothing to delete from here); the branch IS hosted in the project's own
/// worktree at the fixed location `<main>/apg/.worktrees/<name>` (leftover
/// branch / mismatched worktree states are refused with a manual fix, never
/// guessed); the worktree has no tracked uncommitted changes (commit or
/// stash first, mirroring merge's dirty refusal); and the worktree's blocking
/// lock is taken before anything is removed, so an in-flight durable write's
/// critical section (node files, commit, projection) closes first and the
/// worktree is removed between writes. The branch may be unmerged —
/// delete is the abandon path. This entry point is the default abandon
/// path: it requeues nothing, so a linked `doing` backlog item lands `done`
/// with reason `dropped` (`project_delete_at_with` is the variant that can
/// requeue instead). It delegates through [`project_delete_at_with`] to the
/// session-closing body [`project_delete_at_with_durable`] with `durable =
/// false`, so the default abandon path sends no durable read-side barrier
/// request. On success `git::remove_worktree` +
/// `git::delete_branch` remove the project and its registry row is removed
/// best-effort; the default branch and the main checkout are never touched.
pub fn project_delete_at(main_apg_root: &Path, name: &str) -> anyhow::Result<()> {
    project_delete_at_with(main_apg_root, name, false, None)
}

/// [`project_delete_at`] with the change-set log dumped to stdout first.
///
/// Identical delete sequence: the same refusal preflight, the worktree's
/// blocking lock, and the clean-tree check. When `dump_log` is true and every
/// refusal has passed, the worktree's in-flight stamp/feedback event log is
/// opened read-only (a missing store is an empty log and is never created),
/// rendered with [`serialise_log`] and printed as JSONL immediately before the
/// worktree and branch are removed — the last point at which the log exists.
/// An empty or missing log prints nothing; a refused delete dumps nothing.
pub fn project_delete_at_with(
    main_apg_root: &Path,
    name: &str,
    dump_log: bool,
    requeue: Option<BacklogState>,
) -> anyhow::Result<()> {
    project_delete_at_with_durable(main_apg_root, name, dump_log, requeue, false)
}

/// [`project_delete_at_with`] with an explicit `durable` session barrier.
///
/// When `durable` is true, a read-only `query` request carrying `durable: true`
/// is sent to the project worktree's live session after the refusal preflight
/// and before the session close, so it waits behind every earlier pending
/// write's durable step before the worktree is removed; the barrier performs no
/// write step of its own. When `durable` is false, no barrier request is sent.
pub fn project_delete_at_with_durable(
    main_apg_root: &Path,
    name: &str,
    dump_log: bool,
    requeue: Option<BacklogState>,
    durable: bool,
) -> anyhow::Result<()> {
    let identity = git::repo_identity(main_apg_root)?;
    if identity.is_worktree {
        anyhow::bail!(
            "refused: `apg project delete` is a main-checkout operation (binary-operated from the main checkout). Fix: run `apg project delete {name}` from the main checkout."
        );
    }

    // Name validity (delete-refuses-unsafe AC-a: refuses for an invalid name).
    validate_project_name(name)?;

    // Safety law: the default branch and the main checkout are never touched
    // (never-touch-default-branch). Deleting the default branch itself is a
    // hard refusal, before anything else looks at the project.
    let Some(default) = identity.default_branch.as_deref() else {
        anyhow::bail!(
            "refused: the repo has no default branch (no origin/HEAD and the main checkout is detached). Fix: check out the default branch first."
        );
    };
    if default == name {
        anyhow::bail!(
            "refused: `{name}` is the repo's default branch and is never deleted by lifecycle cleanup. Fix: work on it where it is (`git checkout {default}`), and abandon projects with `apg project delete <name>`."
        );
    }

    // The main checkout's current branch cannot be deleted (a checked-out
    // branch cannot be removed — delete-refuses-unsafe AC-b); there is
    // nothing to delete from here anyway.
    if identity.branch.as_deref() == Some(name) {
        anyhow::bail!(
            "refused: project `{name}` cannot be deleted from here — branch `{name}` is the main checkout's current branch (the branch-without-worktree state). Fix: `git checkout {default}`, then re-run `apg project delete {name}`.",
            default = default
        );
    }

    // The project must exist: the branch exists and is hosted in the project's
    // own worktree at the fixed location. A missing branch is a hard refusal
    // (AC-c — no project); a branch not hosted in the fixed worktree is a
    // leftover-branch / mismatched-worktree state, refused with a manual fix
    // (AC-d), never guessed.
    let wt_dir = git::project_worktree_dir(&identity.main_root, name);
    let repo = git2::Repository::open(&identity.main_root)?;
    if repo.find_branch(name, git2::BranchType::Local).is_err() {
        anyhow::bail!(
            "no project `{name}`: branch `{name}` does not exist. Fix: `apg project start {name}` from the main checkout."
        );
    }
    if !wt_dir.is_dir() {
        anyhow::bail!(
            "no project `{name}`: expected worktree {} does not exist. Fix: `apg project start {name}` from the main checkout (a project worktree lives at the fixed location).",
            wt_dir.display()
        );
    }
    let wt_repo = git2::Repository::open(&wt_dir)?;
    let on_branch = wt_repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().map(str::to_string));
    if on_branch.as_deref() != Some(name) {
        anyhow::bail!(
            "refused: {} is not branch `{name}`'s worktree (it holds `{}`) — a mismatched-worktree state is never guessed. Fix: decide manually (remove the stale directory or check out the branch into it: `git worktree remove {name}` / `git worktree add {} {name}`), then re-run `apg project delete {name}`.",
            wt_dir.display(),
            on_branch.as_deref().unwrap_or("<none>"),
            wt_dir.display()
        );
    }

    // Lifecycle exclusivity: a durable write holds the worktree's blocking
    // lock for its whole critical section (the node-file write, the one commit
    // and the database projection), so take the same lock here before removing
    // anything. Delete queues behind an in-flight write and removes the
    // worktree between writes instead of racing one. First close the worktree's
    // live session under `session.lock` (session.lock before specs.lock), and
    // hold both across the removal; declaration order drops specs.lock first.
    let wt_apg = wt_dir.join(specs::LAYOUT);
    if durable {
        let barrier = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        for response in crate::session::request(&wt_apg, &barrier)? {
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
    let _session_guard = crate::session::RebuildGuard::acquire(&wt_apg)?;
    let _lock = crate::artifacts::acquire_spec_lock(&wt_apg)?;

    // The worktree must have no tracked uncommitted changes: delete discards
    // the branch's commits, and uncommitted work in the worktree would be
    // destroyed with them (delete-refuses-unsafe AC-e).
    if !git::checkout_clean(&wt_dir) {
        anyhow::bail!(
            "refused: the project worktree has tracked uncommitted changes — deleting the project would discard them (the branch's commits are already the abandon act; this would destroy work not in any commit). Fix: commit or stash them (`git status` inside {}), then re-run `apg project delete {name}`.",
            wt_dir.display()
        );
    }

    // Every refusal has passed, so the project is about to be destroyed: dump
    // the worktree's change-set log now, immediately before the removal. The
    // store is opened read-only and a missing log is empty — delete never
    // creates one — and an empty log prints nothing.
    if dump_log && let Some(store) = StampStore::open(&wt_apg)? {
        print!("{}", serialise_log(&store.events()?));
    }

    // The queue abandonment and the registry-row removal run inside the main
    // checkout's blocking doing-slot critical section — the same spec lock
    // `apg project start`, `apg backlog block` and `apg backlog unblock` hold —
    // so a concurrent transition waits here and reads a consistent queue.
    super::backlog::with_doing_slot(main_apg_root, || {
        // The branch may be unmerged — delete is the explicit abandon path and
        // discarding the branch's commits is its purpose (delete-subcommand AC-c).
        // Settle the item linked to the project first. By default it is
        // abandoned: it lands `done` with reason `dropped` (never back in a
        // queue state), so a deleted project leaves no item `doing`. With
        // `--requeue <dest>` it instead returns to the pre-start bucket `<dest>`
        // (`now`, `next` or `later`) so it can be claimed again. An unlinked
        // project (item absent or already terminal) is a no-op that touches no
        // item. Durable mode commits the item on the default branch; local mode
        // writes the gitignored item with no commit. A failure refuses the
        // delete rather than orphaning the item.
        match requeue {
            Some(dest) => super::backlog::requeue(main_apg_root, name, dest)?,
            None => super::backlog::abandon(main_apg_root, name)?,
        }
        // Worktree first, then the branch: libgit2 refuses to delete a branch
        // that is still a linked worktree's HEAD. delete_branch hard-refuses the
        // default branch again (the safety law's last line of defense).
        git::remove_worktree(&identity.main_root, name)?;
        git::delete_branch(&identity.main_root, name)?;
        // The project is gone, so its registry row goes too — after the worktree
        // and branch were removed, never before. Best-effort by design: the delete
        // has completed, so a failure on this disposable index must not turn a
        // completed delete red. An absent row is a no-op (`Registry::remove`);
        // anything else gets one repair warning.
        let registry_path = crate::registry::registry_path(&identity.main_root);
        if let Err(err) = crate::registry::Registry::open(&registry_path)
            .and_then(|registry| registry.remove(name))
        {
            eprintln!(
                "apg: warning: project `{name}` was deleted but its registry row could not be removed from {} ({err:#}); run `apg project reconstruct` to rebuild the registry from the worktree list.",
                registry_path.display()
            );
        }
        Ok(())
    })?;
    Ok(())
}
