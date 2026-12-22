//! `apg project sync` — bring a behind project branch current by rebasing it
//! onto the default branch **inside its own worktree** (git2; the git CLI is
//! never shelled out to). A current branch (its merge-base already equals the
//! default tip) is a no-op. A conflicted or failed rebase is aborted, leaving
//! the project branch and its worktree exactly as they were. The default branch
//! is only read as the rebase target and is never touched.
//!
//! The capability has two layers: [`rebase_branch_onto_default`] is the git
//! half, and [`project_sync_at`] is the full sync — it runs that rebase and,
//! only when the branch actually moved, re-scans and re-verifies the rebased
//! branch graph so a sync never leaves the branch graph stale or
//! unverifiable. The `apg project merge` composition builds on
//! [`project_sync_at`].

use std::path::Path;

use crate::artifacts::parse_args;
use crate::git;
use crate::plan_cmd;
use crate::specs;

use super::require_apg_root;
use super::start::{ScanFn, real_scan};

/// `apg project sync <name>` — bring a behind project branch current by
/// rebasing it onto the default branch inside its worktree. A current branch is
/// a no-op; a rebased branch is re-scanned and re-verified by the core.
pub(crate) fn project_sync(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(name) = p.positional.first() else {
        anyhow::bail!("usage: apg project sync <name>");
    };
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let apg_root = require_apg_root()?;
    // The production real scan is the re-scan seam; a current branch is a no-op
    // inside the core, a rebased branch is re-scanned and re-verified.
    if project_sync_at_durable(&apg_root, name, None, durable)? {
        println!("Project `{name}` synced with the default branch.");
    } else {
        println!("Project `{name}` is already current with the default branch.");
    }
    Ok(())
}

/// Thin 3-arg core of `apg project sync` (split from the CLI wrapper so tests
/// drive it against a fixture and inject the scan): it delegates to
/// [`project_sync_at_durable`] with `durable = false`, and that function holds
/// the three spans. Brings the **behind** project branch `name` current: it
/// rebases the branch onto the default branch inside its worktree
/// ([`rebase_branch_onto_default`]) and, when that rebase moved the branch,
/// re-scans the branch graph (the injected `ScanFn`; the production default
/// [`real_scan`] is a forced scan of the worktree) and re-verifies it
/// ([`plan_cmd::plan_verify_at`]), so a sync that leaves the branch graph stale
/// or unverifiable refuses. A **current** branch is a no-op: no ref moves, no
/// scan and no verify.
///
/// Three spans live in [`project_sync_at_durable`], each under the close-aware
/// session fence (`session.lock` before `specs.lock`): the rebase span holds
/// the branch `specs.lock` across [`rebase_branch_onto_default`] (a conflicted
/// or failed rebase is aborted with its named refusal, leaving the branch, its
/// worktree and the default branch untouched and the project retryable); when
/// the branch moved, the rebuild span takes the branch `RebuildGuard`
/// (`session.lock`, closing the branch session) and runs the re-scan in-process
/// inside the fence whose ensure ping is skipped, dropping `specs.lock` before
/// `session.lock`; the verify span's own fence lazily starts a fresh branch
/// session before taking the branch `specs.lock` and re-verifying the rebuilt
/// graph. Returns `true` when the rebase moved the branch and the
/// re-scan/re-verify ran, `false` when the branch was already current.
///
/// The `moved` flag is a call-local of [`project_sync_at_durable`] across its
/// three spans: no caller carries a moved flag into sync, `apg project merge`
/// calls [`project_sync_at`] once (its outer retries never re-enter sync), and
/// there is no `project_sync_at_with_moved` API.
pub(crate) fn project_sync_at(
    apg_root: &Path,
    name: &str,
    rescan: Option<&ScanFn>,
) -> anyhow::Result<bool> {
    project_sync_at_durable(apg_root, name, rescan, false)
}

/// [`project_sync_at`] with an explicit `durable` session barrier; holds the
/// three-span body (rebase, rebuild only when the branch moved, verify). The
/// `moved` flag is call-local to this function across those spans: no caller
/// carries it in, the merge calls [`project_sync_at`] once and its outer
/// retries never re-enter sync, and there is no `project_sync_at_with_moved`
/// API.
///
/// When `durable` is true, a read-only `query` request carrying `durable: true`
/// is sent to the branch worktree's live session before the post-rebase verify
/// reads: the session waits behind every earlier pending write's durable step
/// before replying, so the verify sees the durable state; the barrier performs
/// no write step of its own. When `durable` is false, no barrier request is
/// sent.
pub(crate) fn project_sync_at_durable(
    apg_root: &Path,
    name: &str,
    rescan: Option<&ScanFn>,
    durable: bool,
) -> anyhow::Result<bool> {
    let identity = git::repo_identity(apg_root)?;
    if identity.is_worktree {
        anyhow::bail!(
            "refused: `apg project sync` is a main-checkout operation (binary-operated from the main checkout). Fix: run `apg project sync {name}` from the main checkout."
        );
    }
    // The project must exist before anything is touched: resolve its worktree
    // and refuse a missing one up front so the lock below never creates a bogus
    // worktree directory in its place.
    let wt_dir = git::project_worktree_dir(&identity.main_root, name);
    if !wt_dir.is_dir() {
        anyhow::bail!(
            "no project `{name}`: expected worktree {} does not exist. Fix: `apg project start {name}` from the main checkout.",
            wt_dir.display()
        );
    }
    let wt_apg = wt_dir.join(specs::LAYOUT);

    // 1. Rebase span: the close-aware fence ensures the branch worktree's live
    // session before taking the branch `specs.lock` (session.lock before
    // specs.lock) and holds `specs.lock` across the rebase, so an in-flight
    // durable write's critical section closes first. `moved` is a call-local of
    // this function shared across the three spans (no caller-carried flag, no
    // `project_sync_at_with_moved` API, and the merge calls `project_sync_at`
    // once so its outer retries never re-enter sync); it outlives a fence retry
    // of this closure so the just-rebased branch is never taken as the no-op.
    let mut moved = false;
    crate::session::with_session_before_spec_lock(&wt_apg, || -> anyhow::Result<()> {
        if !moved {
            moved = rebase_branch_onto_default(apg_root, name)?;
        }
        Ok(())
    })?;
    if !moved {
        return Ok(false);
    }

    // 2. Rebuild span, only when the branch moved: the branch `RebuildGuard`
    // takes `session.lock` and drains/closes the branch session (durable drain,
    // Closed, held handle release, socket unlink) before the fence takes
    // `specs.lock`; the fence's ensure ping is skipped because this process
    // holds the guard. `real_scan` -> `cmd_scan --force` re-enters
    // `RebuildGuard::acquire` for the same canonical root and gets a nested
    // guard sharing the held `session.lock` fd, and its own fence likewise
    // skips the ping. The guard is declared before the fence result and dropped
    // after the fence returned: `specs.lock` drops first, `session.lock` last.
    // A direct `LockOrderRefusal` returned from the rescan body is returned
    // without re-running while the `RebuildGuard` is held: the fence's
    // guard-held arm returns it (src/session.rs:466-476, 508-509), not a retry.
    let rescan = rescan.unwrap_or(&real_scan);
    let rebuild_guard = crate::session::RebuildGuard::acquire(&wt_apg)?;
    let rescanned = crate::session::with_session_before_spec_lock(&wt_apg, || rescan(&wt_dir));
    drop(rebuild_guard);
    rescanned?;

    // 3. Verify span: the branch `session.lock` is free, so the verify fence's
    // own ensure ping lazily starts a fresh branch session before taking the
    // branch `specs.lock` and verifying the rebuilt graph through it.
    // A durable sync waits for every earlier pending write on the branch
    // worktree's session to become durable before the verify reads: a read-side
    // `durable: true` query whose reply comes only after those durable steps
    // complete (no write step of its own).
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
                        .unwrap_or_else(|| { "durable session barrier query failed".to_string() })
                );
            }
        }
    }
    plan_cmd::plan_verify_at(&wt_apg, name)?;
    Ok(true)
}

/// Rebase the project branch `name` onto the default branch inside the
/// project's worktree, then leave the branch ref, its HEAD and the working tree
/// updated to the rebased commits. Returns `true` when the branch was behind
/// and the rebase ran, `false` when it is already current (a no-op that moves
/// nothing).
///
/// Preflight, before anything is rewritten: the main checkout must own the
/// project (branch + the fixed worktree at `<main>/apg/.worktrees/<name>`, with
/// `name` checked out there), the worktree must be clean, and no rebase/merge
/// may already be in progress. A merge-base equal to the default tip means the
/// branch already contains the default, so there is nothing to rebase.
///
/// The rebase replays the commits the default branch lacks onto the default
/// tip; a change already upstream (an empty-after-rebase commit,
/// [`git2::ErrorCode::Applied`]) is skipped. Any conflict or error aborts the
/// rebase, so no half-rebased worktree is left behind. The default branch is
/// read only as the target and is never moved.
pub(crate) fn rebase_branch_onto_default(apg_root: &Path, name: &str) -> anyhow::Result<bool> {
    let identity = git::repo_identity(apg_root)?;
    if identity.is_worktree {
        anyhow::bail!(
            "refused: `apg project sync` is a main-checkout operation (binary-operated from the main checkout). Fix: run `apg project sync {name}` from the main checkout."
        );
    }
    let Some(default) = identity.default_branch.as_deref() else {
        anyhow::bail!(
            "refused: the repo has no default branch (no origin/HEAD and the main checkout is detached). Fix: check out the default branch first."
        );
    };
    if name == default {
        anyhow::bail!(
            "refused: `{name}` is the repo's default branch — it cannot be rebased onto itself. Fix: sync a project branch, not `{default}`."
        );
    }

    // The default tip, read from the main checkout (refs are shared across
    // linked worktrees).
    let main_repo = git2::Repository::open(&identity.main_root)?;
    let default_oid = main_repo
        .find_reference(&format!("refs/heads/{default}"))
        .or_else(|_| main_repo.find_reference(&format!("refs/remotes/origin/{default}")))
        .map_err(|_| {
            anyhow::anyhow!(
                "refused: the default branch `{default}` has no ref in the main checkout. Fix: check out `{default}` and re-run `apg project sync {name}`."
            )
        })?
        .peel_to_commit()?
        .id();

    // Resolve the project exactly as `apg project merge` does: its branch and
    // the fixed worktree location, with the branch checked out there.
    let wt_dir = git::project_worktree_dir(&identity.main_root, name);
    let branch = main_repo.find_branch(name, git2::BranchType::Local).map_err(|_| {
        anyhow::anyhow!(
            "no project `{name}`: branch `{name}` does not exist. Fix: `apg project start {name}` from the main checkout."
        )
    })?;
    let wt_repo = git2::Repository::open(&wt_dir)?;
    let on_branch = wt_repo
        .head()
        .ok()
        .and_then(|head| head.shorthand().map(str::to_string));
    if on_branch.as_deref() != Some(name) {
        anyhow::bail!(
            "refused: {} is not branch `{name}`'s worktree (it holds `{}`). Fix: `apg project start {name}` from the main checkout (after removing the stale directory), then re-run `apg project sync {name}`.",
            wt_dir.display(),
            on_branch.as_deref().unwrap_or("<none>")
        );
    }

    // Preflight: a rebase rewrites the worktree, so it must be clean and free
    // of an in-flight git operation.
    if !git::checkout_clean(&wt_dir) {
        anyhow::bail!(
            "refused: project `{name}`'s worktree at {} is dirty — a rebase rewrites it. Fix: commit or stash your changes (`git status`), then re-run `apg project sync {name}`.",
            wt_dir.display()
        );
    }
    if wt_repo.state() != git2::RepositoryState::Clean {
        anyhow::bail!(
            "refused: project `{name}`'s worktree at {} already has a git operation in progress (a merge, rebase, cherry-pick or similar). Fix: finish or abort it (`git status` shows it), then re-run `apg project sync {name}`.",
            wt_dir.display()
        );
    }

    // Behind when the merge-base is not the default tip: the default has
    // commits the branch lacks. Equal tips (or the branch ahead of the
    // default) make the base the default tip and are a current no-op.
    let branch_oid = branch.get().peel_to_commit()?.id();
    let merge_base = main_repo.merge_base(branch_oid, default_oid).map_err(|err| {
        anyhow::anyhow!(
            "refused: project `{name}` and `{default}` share no common history ({err}), so there is nothing to rebase onto. Fix: reconcile the branch by hand, then re-run `apg project sync {name}`."
        )
    })?;
    if merge_base == default_oid {
        return Ok(false);
    }

    // Rebase the worktree's current branch (the project branch) onto the
    // default tip: replay the commits the default lacks. `onto` is `None`, so
    // the rebase lands on the upstream (the default) commit.
    let upstream = wt_repo.find_annotated_commit(default_oid)?;
    let mut rebase = wt_repo.rebase(None, Some(&upstream), None, None).map_err(|err| {
        anyhow::anyhow!(
            "refused: could not start rebasing project `{name}` onto `{default}` in {} ({err}). Fix: check `git status` in the worktree, then re-run `apg project sync {name}`.",
            wt_dir.display()
        )
    })?;
    let signature = wt_repo
        .signature()
        .or_else(|_| git2::Signature::now("apg", "apg@localhost"))?;

    while let Some(step) = rebase.next() {
        // `git_rebase_next` reports an unmerged operation (a conflict) as an
        // error; either way the rebase is aborted and the branch left as-was.
        if let Err(err) = step {
            let _ = rebase.abort();
            anyhow::bail!(
                "refused: rebasing project `{name}` onto `{default}` hit a conflict or error ({err}); the rebase was aborted, so `{name}`'s branch and worktree are unchanged. Fix: rebase it by hand inside {} (`git rebase {default}`), resolve the conflicts, commit, then re-run `apg project sync {name}`.",
                wt_dir.display()
            );
        }
        // A conflict applied to the index is the same hard stop.
        if wt_repo
            .index()
            .map(|index| index.has_conflicts())
            .unwrap_or(false)
        {
            let _ = rebase.abort();
            anyhow::bail!(
                "refused: rebasing project `{name}` onto `{default}` could not apply cleanly; the rebase was aborted, so `{name}`'s branch and worktree are unchanged. Fix: rebase it by hand inside {} (`git rebase {default}`), resolve the conflicts, commit, then re-run `apg project sync {name}`.",
                wt_dir.display()
            );
        }
        match rebase.commit(Some(&signature), &signature, None) {
            Ok(_) => {}
            // The change is already upstream: skip the now-empty commit.
            Err(err) if err.code() == git2::ErrorCode::Applied => {}
            Err(err) => {
                let _ = rebase.abort();
                anyhow::bail!(
                    "refused: rebasing project `{name}` onto `{default}` failed while replaying a commit ({err}); the rebase was aborted, so `{name}`'s branch and worktree are unchanged. Fix: rebase it by hand inside {} (`git rebase {default}`), commit, then re-run `apg project sync {name}`.",
                    wt_dir.display()
                );
            }
        }
    }

    if let Err(err) = rebase.finish(Some(&signature)) {
        let _ = rebase.abort();
        anyhow::bail!(
            "refused: could not finish rebasing project `{name}` onto `{default}` ({err}); `{name}`'s branch may be mid-rebase. Fix: check `git status` inside {} and finish or abort it by hand (`git rebase --continue` / `git rebase --abort`), then re-run `apg project sync {name}`.",
            wt_dir.display()
        );
    }
    Ok(true)
}
