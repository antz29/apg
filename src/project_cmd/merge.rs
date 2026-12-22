//! `apg project merge` — sync → verify gate → merge-strength validation →
//! squashed landing → main rebuild → self-cleanup. The project branch is synced
//! first: a behind branch is rebased onto the default branch and its graph
//! re-scanned and re-verified, so the gate and landing see the current tip; a
//! current branch is a no-op. A conflicted sync refuses before the default
//! branch is touched. The change-set then lands as exactly one squashed commit
//! whose single parent is the pre-merge default-branch tip and whose tree is
//! the merged tree — never a fast-forward and never a two-parent merge commit.
//! A change-set whose merged tree already equals the default branch's tree (an
//! already-landed leftover) is refused rather than landed as an empty duplicate
//! commit. A failed rebuild — or a rebuild that surfaces a merged spec
//! violation, drops a `Language` root the branch graph carried or leaves main's
//! graph stale — rolls the landing back: the default branch is reset to the
//! pre-merge commit and a stale main derived graph discarded, so the merge is
//! unlanded and retryable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::artifacts::parse_args;
use crate::artifacts::stamp::{serialise::serialise_log, store::StampStore};
use crate::git;
use crate::layers::{self, NodeFile};
use crate::plan_cmd;
use crate::specs;

use super::require_apg_root;
use super::start::{ScanFn, real_scan};

/// `apg project merge <name>` — verify gate → merge-strength validation →
/// merge → main rebuild, then self-cleanup. A failed post-merge rebuild leaves
/// the merge unlanded: the default branch is reset to the pre-merge commit, a
/// now-stale main derived index is discarded, and the worktree and branch are
/// kept, so re-running the command retries the whole act.
pub(crate) fn project_merge(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(name) = p.positional.first() else {
        anyhow::bail!("usage: apg project merge <name>");
    };
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let apg_root = require_apg_root()?;
    project_merge_at_durable(&apg_root, name, None, durable)?;
    println!("Merged project `{name}` into the default branch.");
    Ok(())
}

/// Core of `project merge` (split for tests). The default `rebuild` is a real
/// `apg scan` of the main checkout; tests override it. It is first handed to
/// [`super::sync::project_sync_at`] so a behind branch is rebased and re-scanned
/// before the verify gate (a current branch is a no-op), then it drives the
/// post-merge main rebuild. After the rebuild
/// succeeds, every merged `implemented-by` target is validated against main's
/// rebuilt code universe (a no-op planned set), so a rebuild that omitted a
/// claimed code FQN cannot land a spec-violating index, and the rebuilt graph is
/// then guarded ([`post_rebuild_guard`]): it must be fresh for the merged HEAD
/// and must still carry every `Language` root the branch graph carried. The
/// kind gate refuses a linked backlog item whose kind is absent, names no
/// `apg/types/` definition, or resolves to a `merge: false` definition (a spike
/// reaches `done` through `apg backlog complete` alone) before the default
/// branch is touched. After
/// the verify gate → merge-strength validation → merge → rebuild + post-rebuild
/// validation succeed, the
/// merged project cleans up after itself: its worktree is removed, its branch
/// deleted and its registry row removed (self-cleanup; never the default
/// branch). Every refusal
/// before the merge leaves the checkout, worktree and branch untouched. A
/// rebuild failure after the merge is NOT left landed: the default branch is
/// reset to the pre-merge commit and a main derived graph that no longer
/// matches the restored HEAD is discarded, so the merge is unlanded; the
/// worktree and project branch remain, so re-running `apg project merge`
/// retries the whole act.
///
/// The merge runs in spans under the close-aware session fence (`session.lock`
/// before `specs.lock`): `project_sync_at` first, holding no merge lock; then
/// the branch worktree's blocking `specs.lock` held across the verify gate,
/// merge-strength validation, backlog/kind gates and the squashed landing,
/// releasing it on return; then each in-process rebuild under a
/// `RebuildGuard` (`session.lock`, closing the worktree's live session) with
/// its fence taking `specs.lock` after `session.lock`, dropping `specs.lock`
/// then `session.lock`; then the post-rebuild validation span. An in-flight
/// durable write's critical section (node files, commit, projection) therefore
/// closes first and merge verifies and merges against a settled branch
/// database between writes; the branch worktree's live session is drained and
/// closed under `session.lock` before the worktree is removed on cleanup.
///
/// The main rebuild after the merge is unconditional: every change-set — a
/// spec-only one included — takes the same rebuild, with no source-diff or
/// spec-only short-circuit. The merged authored nodes and edges reach main's
/// database exactly as that rebuild assembles them from `apg/layers/**` plus
/// the scanned code. The rebuild is the correctness path, not an optimisation
/// to skip: a merge that skipped it would leave main's database stale.
pub fn project_merge_at(
    main_apg_root: &Path,
    name: &str,
    rebuild: Option<&ScanFn>,
) -> anyhow::Result<()> {
    project_merge_at_durable(main_apg_root, name, rebuild, false)
}

/// [`project_merge_at`] with an explicit `durable` session barrier.
///
/// When `durable` is true, a read-only `query` request carrying `durable: true`
/// is sent to the branch worktree's live session before the verify gate reads:
/// the session waits behind every earlier pending write's durable step before
/// replying, so the gate sees the durable state; the barrier performs no write
/// step of its own. When `durable` is false, no barrier request is sent.
pub fn project_merge_at_durable(
    main_apg_root: &Path,
    name: &str,
    rebuild: Option<&ScanFn>,
    durable: bool,
) -> anyhow::Result<()> {
    let identity = git::repo_identity(main_apg_root)?;
    if identity.is_worktree {
        anyhow::bail!(
            "refused: `apg project merge` is a main-checkout operation (binary-operated from the main checkout). Fix: run `apg project merge {name}` from the main checkout."
        );
    }
    let Some(head_branch) = identity.branch.as_deref() else {
        anyhow::bail!(
            "refused: the main checkout is not on a branch (unborn or detached HEAD). Fix: check out the default branch first."
        );
    };
    if head_branch == name {
        anyhow::bail!(
            "refused: project `{name}` cannot be merged from here — branch `{name}` is the main checkout's current branch (the bootstrap state; there is nothing to merge into from this checkout). Fix: merge it with git once it is ready (`git checkout {default} && git merge {name}`), or run `apg project merge {name}` after the main checkout holds the default branch.",
            default = identity.default_branch.as_deref().unwrap_or("<default>")
        );
    }
    let Some(default) = identity.default_branch.as_deref() else {
        anyhow::bail!(
            "refused: the repo has no default branch (no origin/HEAD and the main checkout is detached). Fix: check out the default branch first."
        );
    };
    if head_branch != default {
        anyhow::bail!(
            "refused: the main checkout must be on the default branch (`{default}`) to merge a project — it is on `{head_branch}`. Fix: `git checkout {default}`, then re-run `apg project merge {name}`."
        );
    }

    // The project must exist: branch + worktree at the fixed location, with
    // the branch checked out in it.
    let wt_dir = git::project_worktree_dir(&identity.main_root, name);
    let repo = git2::Repository::open(&identity.main_root)?;
    repo.find_branch(name, git2::BranchType::Local)
        .map_err(|_| {
            anyhow::anyhow!(
                "no project `{name}`: branch `{name}` does not exist. Fix: `apg project start {name}` from the main checkout."
            )
        })?;
    if !wt_dir.is_dir() {
        anyhow::bail!(
            "no project `{name}`: expected worktree {} does not exist. Fix: `apg project start {name}` from the main checkout.",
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
            "refused: {} is not branch `{name}`'s worktree (it holds `{}`). Fix: `apg project start {name}` from the main checkout (after removing the stale directory), then re-run `apg project merge {name}`.",
            wt_dir.display(),
            on_branch.as_deref().unwrap_or("<none>")
        );
    }

    // The main checkout must be clean before the merge updates it.
    if !git::checkout_clean(&identity.main_root) {
        anyhow::bail!(
            "refused: the main checkout is dirty — the merge rewrites it. Fix: commit or stash your changes (`git status`), then re-run `apg project merge {name}`."
        );
    }

    // Verify gate: the branch graph must be fresh, and the coherence gate must
    // pass — no remaining planned/dangling nodes, all feedback resolved
    // (R5). `plan_verify_at` also refuses when the branch DB is stale (a
    // verdict is only meaningful against a fresh branch graph).
    let wt_apg = wt_dir.join(specs::LAYOUT);
    let rebuild = rebuild.unwrap_or(&real_scan);
    // The cheap session ping: the session channel discovers or lazily starts
    // the worktree's live session (taking and dropping session.lock while this
    // process holds no specs.lock).
    let ping = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
        caller: serde_json::Value::Null,
        durable: false,
    };

    // 1. Sync span: bring a behind branch current (rebase onto the default,
    // then re-scan and re-verify its graph) before the verify gate and the
    // landing see it, holding no merge lock. Sync owns its own branch rebase,
    // rebuild and verify spans; a current branch is a no-op; a conflicted sync
    // refuses here, before the default branch is touched. The merge's rebuild
    // seam drives the sync's branch re-scan, so the merge never duplicates the
    // rebase and the same seam still drives the post-merge main rebuild below.
    crate::project_cmd::sync::project_sync_at(main_apg_root, name, Some(rebuild))?;

    // 2. Pre-landing validation span: the close-aware fence ensures the branch
    // worktree's live session, takes the branch `specs.lock`, and runs the
    // verify gate, merge-strength validation, the backlog/kind gates and the
    // squashed landing in one fenced span, releasing the branch `specs.lock` on
    // return. A direct refusal before landing drops the lock, re-ensures the
    // refusing worktree's session and re-runs the span from the top; nothing
    // is landed yet.
    let landing = crate::session::with_session_before_spec_lock(
        &wt_apg,
        || -> anyhow::Result<MergeLanding> {
            if !wt_apg.join(specs::TRANS).join("db.lbug").exists() {
                anyhow::bail!(
                    "refused: project `{name}` has no branch graph — run `apg scan` inside {} first (a verdict is only meaningful against the branch's graph).",
                    wt_dir.display()
                );
            }
            // A durable merge waits for every earlier pending write on the
            // branch worktree's session to become durable before the verify gate
            // reads: a read-side `durable: true` query whose reply comes only
            // after those durable steps complete (no write step of its own).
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
                            response.error.unwrap_or_else(|| {
                                "durable session barrier query failed".to_string()
                            })
                        );
                    }
                }
            }
            plan_cmd::plan_verify_at(&wt_apg, name)?;

            // Merge-strength validation (SPEC §8.2/§9.2): plan verification deliberately
            // permits a missing Component `implemented-by` claim; the merge act is where
            // that deferral ends. Validate the whole branch model under
            // `Context::MergeStrength` — every Component carries at least one claim — and
            // require every `implemented-by` target to be REAL scanned code. Exclusivity
            // stays per code node (one Component per code node, never shared). Refuse
            // before the merge rewrites the default branch or the rebuild replaces the
            // branch graph.
            merge_strength_check(&wt_apg, name)?;

            // Backlog completion: a live project owns the backlog item whose id is its
            // name, in `doing` (`apg project start` claims it and refuses to cut a
            // worktree without one), so resolve that item before landing. A present
            // `doing` item becomes the completion; a missing item — or one moved out of
            // `doing` — is a refusal here, after the verify gate and merge-strength
            // validation (their failures report first) and before the default branch is
            // touched. Durable mode stages the rendered terminal markdown into the
            // squashed merge commit below; local mode writes it to the main working tree
            // after the post-rebuild guard succeeds, with no extra commit.
            let linked = super::backlog::find_linked(main_apg_root, name)?;
            let completion = match &linked {
                Some(id) => Some((
                    id.clone(),
                    super::backlog::terminal_markdown(main_apg_root, id)?,
                )),
                None => {
                    let path = super::backlog::item_path(main_apg_root, name);
                    match std::fs::read_to_string(&path) {
                        // Present in another state: `doing` is claim-only (it records
                        // the live project), so the fix is to abandon the project and
                        // start a fresh item for a fresh claim.
                        Ok(content) => {
                            let item = crate::backlog::BacklogItem::parse(&path, &content)
                                .with_context(|| {
                                    format!("parsing the backlog item `{}`", path.display())
                                })?;
                            anyhow::bail!(
                                "refused: project `{name}` has no linked backlog item in state doing — `apg/backlog/{name}.md` holds item `{name}` in state `{state}`, and only a `doing` item is claimed by a live project (`doing` is claim-only). Fix: abandon the project with `apg project delete {name}` (its linked `doing` item, if any, lands `done` with reason `dropped`, and `done` is terminal, so a fresh claim needs a fresh item), then add a fresh item (`apg backlog add <new-id> --kind <stem> --state now`) and claim it with `apg project start <new-id>`.",
                                state = item.state.as_str()
                            );
                        }
                        // Absent: the project's claim (and the item it lives on) has
                        // been lost; the project (which still holds the name `apg
                        // project start` refuses) must be abandoned before a fresh item
                        // can be claimed.
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            anyhow::bail!(
                                "refused: project `{name}` has no linked backlog item — `apg/backlog/{name}.md` is missing, and every live project holds the item whose id is its name in state doing (its claim). Fix: abandon the project with `apg project delete {name}` (its item, if any, lands `done` with reason `dropped`, and `done` is terminal, so a fresh claim needs a fresh item), then add a fresh item (`apg backlog add <new-id> --kind <stem> --state now`) and claim it with `apg project start <new-id>`."
                            )
                        }
                        // Unreadable for another reason: a named failure, never one of
                        // the two item-fault shapes.
                        Err(err) => {
                            return Err(anyhow::Error::new(err).context(format!(
                                "reading the backlog item `{}`",
                                path.display()
                            )));
                        }
                    }
                }
            };
            // Kind gate: the linked `doing` item's kind must resolve to a main-checkout
            // `apg/types/<kind>.md` definition whose `merge` is `true`. An absent or
            // undefined kind, or a `merge: false` kind (a spike), is refused here — after
            // the verify gate and merge-strength validation, before the default branch is
            // touched. The definition set is built from the main checkout's `apg/types/`
            // (a malformed definition's parse error propagates rather than being
            // skipped), so the gate fails closed.
            let type_root = &identity.main_root;
            let types_dir = crate::backlog::types::type_dir(type_root);
            let mut defined = std::collections::HashMap::new();
            for stem in crate::backlog::types::load_types(&types_dir)? {
                let definition = crate::backlog::types::load_type(type_root, &stem)?;
                defined.insert(stem, definition);
            }
            super::backlog::merging_kind(main_apg_root, name, &defined)?;
            let completion_tracked = completion.as_ref().is_some_and(|(id, _)| {
                !git::path_is_ignored(
                    &identity.main_root,
                    &super::backlog::item_path(main_apg_root, id),
                )
            });

            // Squash-land the project onto the default branch (git2, from the main
            // checkout): exactly one squashed commit whose single parent is the
            // pre-merge tip and whose tree is the merged tree. Never a fast-forward and
            // never a two-parent merge commit; a change-set already landed (its merged
            // tree equals the default branch's tree) is refused rather than landed as an
            // empty duplicate commit. Conflicts are a hard refusal with a manual fix line.
            let head_commit = repo.head()?.peel_to_commit()?;
            let pre_merge = head_commit.id();
            // The sync above may have rebased the project branch, moving
            // `refs/heads/<name>` after the reference was first looked up; git2
            // references are load-time snapshots, so re-resolve the tip here so the
            // landing takes the rebased branch's tree. A no-op sync leaves it unchanged.
            let their = repo
                .find_branch(name, git2::BranchType::Local)?
                .get()
                .peel_to_commit()?;
            if their.id() == head_commit.id() {
                anyhow::bail!(
                    "nothing to merge: project `{name}` has no commits beyond the default branch. Fix: work inside {} and commit changes first.",
                    wt_dir.display()
                );
            }
            let landed_completion: Option<(std::path::PathBuf, &str)> = if completion_tracked {
                completion
                    .as_ref()
                    .map(|(id, markdown)| (super::backlog::item_rel(id), markdown.as_str()))
            } else {
                None
            };
            // The change-set log: the branch worktree's in-flight stamp/feedback event
            // log, rendered JSONL, landed beside the completion. A missing store (or an
            // empty one) stages nothing, so no empty log file is ever committed. The log
            // is always tracked: it is appended to the staged set unconditionally, never
            // gated on `path_is_ignored` — that gate belongs to the backlog item's
            // durable/local mode alone. The store is opened only here, on the success
            // path past every refusal.
            let log_rel = PathBuf::from(specs::LAYOUT)
                .join("logs")
                .join(format!("{name}.log"));
            let log_text = match StampStore::open(&wt_apg)? {
                Some(store) => serialise_log(&store.events()?),
                None => String::new(),
            };
            let mut staged: Vec<(&Path, &str)> = landed_completion
                .as_ref()
                .map(|(path, markdown)| (path.as_path(), *markdown))
                .into_iter()
                .collect();
            if !log_text.is_empty() {
                staged.push((log_rel.as_path(), log_text.as_str()));
            }
            land_squashed_merge(&repo, &head_commit, &their, name, default, &wt_dir, &staged)?;
            Ok(MergeLanding {
                pre_merge,
                completion,
                completion_tracked,
            })
        },
    )?;

    // 3. Main rebuild span + 4. Post-rebuild validation span. The rebuild
    // guard takes main's `session.lock` and drains/closes main's live session
    // before the close-aware fence takes main's `specs.lock`; the fence's
    // ensure ping is skipped because the guard is held. `real_scan` ->
    // `cmd_scan --force` re-enters `RebuildGuard::acquire` for the same
    // canonical main root (a nested guard sharing the held `session.lock` fd,
    // no second blocking flock and no re-close) and its own fence likewise
    // skips the ping. The guard is dropped only after the fence has released
    // `specs.lock` (`session.lock` released last), never through an early `?`.
    let rebuilt_and_valid = (|| -> anyhow::Result<()> {
        let main_guard = crate::session::RebuildGuard::acquire(main_apg_root)?;
        let rebuilt = crate::session::with_session_before_spec_lock(main_apg_root, || {
            rebuild_catching_panic(&identity.main_root, rebuild)
        });
        drop(main_guard);
        rebuilt?;

        // 4. Post-rebuild validation span: re-ensure the branch session (a
        // ping on `wt_apg` while no lock is held — lazily starts a fresh branch
        // session if the branch session closed), then the close-aware fence on
        // main ensures a fresh main session lazily (`session.lock` free), takes
        // main's `specs.lock`, and validates the merged `implemented-by`
        // targets against main's rebuilt code universe plus the post-rebuild
        // guard (both sessions live; a direct refusal re-ensures the refusing
        // worktree's session named by the `LockOrderRefusal`).
        crate::session::request(&wt_apg, &ping)?;
        crate::session::with_session_before_spec_lock(main_apg_root, || {
            // Read the merged layer store and validate every `implemented-by`
            // target against the rebuilt code. Main carries no planned nodes,
            // so the planned universe is empty: an unresolved target is drift,
            // not a pending promise.
            let nodes = layers::read_existing_nodes(main_apg_root)?;
            let refs: Vec<&str> = nodes
                .iter()
                .flat_map(|n| n.out.iter())
                .filter(|e| e.kind == "implemented-by")
                .map(|e| e.target.as_str())
                .collect();
            let (scanned, _planned) = crate::artifacts::code_universes(main_apg_root)?;
            layers::validate_code_refs(&refs, &scanned, &BTreeSet::new())?;
            // The rebuild's own output is guarded last, still before any
            // rollback: main's graph must be fresh for the merged HEAD and must
            // still carry each `Language` root the branch graph carried.
            post_rebuild_guard(&wt_apg, main_apg_root)
        })
    })();
    if let Err(err) = rebuilt_and_valid {
        return Err(unland_merge(
            &repo,
            main_apg_root,
            landing.pre_merge,
            name,
            &err,
        ));
    }

    // 5. Success path: local mode's completed item is gitignored and never
    // entered the merge commit, so write it to the main working tree now that
    // the rebuild and its guard have proved the merge landed — no extra commit.
    // Durable mode already landed it inside the squashed merge commit above.
    if let Some((id, markdown)) = &landing.completion
        && !landing.completion_tracked
    {
        let path = super::backlog::item_path(main_apg_root, id);
        std::fs::write(&path, markdown)
            .with_context(|| format!("writing the completed backlog item `{}`", path.display()))?;
    }
    // Cleanup runs ONLY on the success path: close the branch worktree's live
    // session under a branch `RebuildGuard` (`session.lock` taken, session
    // drained/closed, guard dropped) before removing the worktree and deleting
    // the branch (safe: the merged branch is by definition merged into the
    // default branch; the default branch itself is hard-refused inside
    // delete_branch). The worktree is unregistered + removed and the project
    // branch deleted.
    let branch_guard = crate::session::RebuildGuard::acquire(&wt_apg)?;
    drop(branch_guard);
    git::remove_worktree(&identity.main_root, name)?;
    git::delete_branch(&identity.main_root, name)?;
    // The project is gone, so its registry row goes too — after the merge and
    // self-cleanup succeeded, never before. Best-effort by design: the merge has
    // landed and the worktree/branch are already removed, so a failure on this
    // disposable index must not turn a landed merge red. An absent row is a
    // no-op (`Registry::remove`); anything else gets one repair warning.
    let registry_path = crate::registry::registry_path(&identity.main_root);
    if let Err(err) =
        crate::registry::Registry::open(&registry_path).and_then(|registry| registry.remove(name))
    {
        eprintln!(
            "apg: warning: project `{name}` was merged but its registry row could not be removed from {} ({err:#}); run `apg project reconstruct` to rebuild the registry from the worktree list.",
            registry_path.display()
        );
    }
    Ok(())
}

/// The pre-landing span's outcome carried into the main-side spans: the
/// pre-merge default-branch tip used for the rollback, and the linked backlog
/// completion (rendered markdown and whether it was tracked into the squashed
/// commit).
struct MergeLanding {
    pre_merge: git2::Oid,
    completion: Option<(String, String)>,
    completion_tracked: bool,
}

/// Roll the default branch back to `pre_merge` after the post-merge rebuild or
/// its validation failed, discarding main's derived index where it is no longer
/// fresh for the restored HEAD. The merge landed but main's derived graph did
/// not follow it, so the reset unlands the merge; a stale index is discarded
/// under a fresh main `RebuildGuard` (`session.lock` taken, main's live session
/// drained and closed, discard, guard dropped) rather than under a live
/// session. The worktree and project branch stay, so the retry re-runs the
/// whole act.
fn unland_merge(
    repo: &git2::Repository,
    main_apg_root: &Path,
    pre_merge: git2::Oid,
    name: &str,
    err: &anyhow::Error,
) -> anyhow::Error {
    let rollback = repo
        .find_object(pre_merge, None)
        .and_then(|obj| repo.reset(&obj, git2::ResetType::Hard, None));
    let mut discard_err: Option<anyhow::Error> = None;
    if !git::is_fresh(main_apg_root) {
        match crate::session::RebuildGuard::acquire(main_apg_root) {
            Ok(guard) => {
                crate::session::discard_derived_index(&main_apg_root.join(specs::TRANS));
                drop(guard);
            }
            Err(close_err) => discard_err = Some(close_err),
        }
    }
    if let Err(reset_err) = rollback {
        return anyhow::anyhow!(
            "the post-merge rebuild or its spec validation failed after merging `{name}` and the default branch could not be rolled back to {pre_merge} ({reset_err}) — the merge is landed with a stale graph: {err}. Fix: run `apg scan` in the main checkout."
        );
    }
    if let Some(close_err) = discard_err {
        return anyhow::anyhow!(
            "the post-merge rebuild or its spec validation failed after merging `{name}` — the merge is unlanded: the default branch was reset to the pre-merge commit {pre_merge}, but main's no-longer-fresh derived graph could not be discarded because the main session could not be closed ({close_err}). Fix: run `apg scan` in the main checkout. Rebuild/validation error: {err}"
        );
    }
    anyhow::anyhow!(
        "the post-merge rebuild or its spec validation failed after merging `{name}` — the merge is unlanded: the default branch was reset to the pre-merge commit {pre_merge} and main's derived graph discarded where it no longer matched. Fix: re-run `apg project merge {name}`. Rebuild/validation error: {err}"
    )
}

/// Land the merged change-set on the default branch as exactly **one squashed
/// commit**: compute the merged tree with [`git2::Repository::merge_commits`]
/// (a conflict is a hard refusal), refuse when that tree equals the default
/// branch's tree (the change-set is already landed, so a commit would be an
/// empty duplicate), write each staged path's blob and index entry into the same
/// merged index, then commit the tree with the pre-merge tip (`head_commit`) as
/// its **single parent** and force the checkout to follow. Never moves the
/// branch ref as a fast-forward and never creates a two-parent commit, so every
/// change-set is one commit on the default branch — every staged path included.
fn land_squashed_merge(
    repo: &git2::Repository,
    head_commit: &git2::Commit<'_>,
    their: &git2::Commit<'_>,
    name: &str,
    default: &str,
    wt_dir: &Path,
    staged: &[(&Path, &str)],
) -> anyhow::Result<()> {
    let mut index = repo.merge_commits(head_commit, their, None)?;
    if index.has_conflicts() {
        anyhow::bail!(
            "refused: merging `{name}` into `{default}` conflicts. Fix: resolve the conflicts manually (`git status` shows them), commit the merge, then re-run `apg project merge {name}` (or rebase `{name}` onto `{default}` first)."
        );
    }
    // Tree equality is judged on the pure merged tree, before anything is
    // staged, so an already-landed change-set still refuses rather than landing
    // a commit that only marks the item done.
    if index.write_tree_to(repo)? == head_commit.tree_id() {
        anyhow::bail!(
            "nothing to merge: project `{name}`'s merged tree equals `{default}`'s tree — the change-set is already landed, so a squashed commit would be an empty duplicate. Fix: commit new changes inside {} (or abandon the project with `apg project delete {name}`), then re-run `apg project merge {name}`.",
            wt_dir.display()
        );
    }
    // Stage each path into the same merged index before the tree is written, so
    // it reaches the one squashed commit — never a second commit. The blob is
    // written into the repository and the merged (bare, in-memory) index gains
    // the entry; the index is not repository-attached, so the blob is written
    // explicitly rather than through `Index::add_frombuffer`.
    for (path, text) in staged {
        let entry = git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            file_size: text.len() as u32,
            id: repo.blob(text.as_bytes())?,
            flags: 0,
            flags_extended: 0,
            path: path.to_string_lossy().replace('\\', "/").into_bytes(),
        };
        index.add(&entry)?;
    }
    let tree_id = index.write_tree_to(repo)?;
    let tree = repo.find_tree(tree_id)?;
    let msg = format!("Squash project {name} (verify gate passed)");
    let sig = repo
        .signature()
        .or_else(|_| git2::Signature::now("apg", "apg@localhost"))?;
    repo.commit(Some("HEAD"), &sig, &sig, &msg, &tree, &[head_commit])?;
    repo.checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))?;
    Ok(())
}

/// Run the main rebuild, turning a panic into an `Err` so it takes the same
/// rollback path as a returned rebuild error. The default panic hook still
/// prints the panic; only the unwind is caught here.
pub(crate) fn rebuild_catching_panic(dir: &Path, rebuild: &ScanFn) -> anyhow::Result<()> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rebuild(dir))) {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_string());
            Err(anyhow::anyhow!("main rebuild panicked: {detail}"))
        }
    }
}

/// The merge-strength validation the merge act enforces (SPEC §8.2/§9.2): the
/// sole deferred obligation — a Component's `implemented-by` claim — becomes a
/// hard requirement, and every claim must name **real scanned** code.
///
/// Runs [`layers::validate_cardinalities`] over the whole durable branch model
/// with [`layers::Context::MergeStrength`] (presence + at-most-one), then
/// [`layers::validate_code_refs`] over every `implemented-by` target with an
/// EMPTY planned universe: a scanned FQN is `Real`, while a planned/pending
/// target — which `apg plan verify` tolerates — is drift at merge.
///
/// The scanned universe is read from the branch worktree's `apg/.trans/db.lbug`
/// via [`crate::artifacts::code_universes`]; the planned set it also returns is
/// deliberately discarded, because merge strength requires real scanned code,
/// not a promise. This runs inside the branch worktree's blocking lock the
/// merge takes before its verify read, and after the branch database has been
/// proven present. Pure read; refuses with every violation listed.
fn merge_strength_check(wt_apg: &Path, name: &str) -> anyhow::Result<()> {
    let nodes = layers::read_existing_nodes(wt_apg)?;
    let assembled: BTreeMap<String, &NodeFile> = nodes
        .iter()
        .map(|n| {
            (
                layers::fqn(layers::layer_of(&n.layer), &n.node_type, &n.name),
                n,
            )
        })
        .collect();
    let mut problems =
        layers::validate_cardinalities(&assembled, None, layers::Context::MergeStrength);

    let (scanned, _planned) = crate::artifacts::code_universes(wt_apg)?;
    let refs: Vec<&str> = nodes
        .iter()
        .flat_map(|n| n.out.iter())
        .filter(|e| e.kind == "implemented-by")
        .map(|e| e.target.as_str())
        .collect();
    // Realness only: passing no planned universe makes a pending (planned-only)
    // target drift — merge strength requires real scanned code, not a promise.
    if let Err(err) = layers::validate_code_refs(&refs, &scanned, &BTreeSet::new()) {
        problems.push(err.to_string());
    }
    if problems.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "refused: merge-strength validation failed for `{name}` — the whole model must be consistent before merge (SPEC §8.2), with every Component claiming at least one real scanned-code `implemented-by` target and no code node claimed by more than one Component (no shared claims): {}",
        problems.join("; ")
    )
}

/// The `Language` root FQNs in the database at `apg_root` — one per scanned
/// frontend stream (`go`, `rust`, `json`, …). Reads them over the handle-free
/// live session request (`crate::session::request` `query` operation) — no
/// `ArtifactDb::open_read_only` and no direct lbug handle of its own. The merge
/// guard compares a branch's set against main's.
pub fn language_roots(apg_root: &Path) -> anyhow::Result<BTreeSet<String>> {
    let request = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": "MATCH (l:Language) RETURN l.fqn AS fqn" }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    let responses = crate::session::request(apg_root, &request).context(format!(
        "reading the Language root set of {}",
        apg_root.display()
    ))?;
    let mut roots = BTreeSet::new();
    for response in responses {
        if response.status == "error" {
            anyhow::bail!(
                "reading the Language root set of {}: {}",
                apg_root.display(),
                response.error.unwrap_or_else(|| "query failed".to_string())
            );
        }
        for row in response.rows {
            let serde_json::Value::Object(object) = row else {
                anyhow::bail!("session query response row is not an object");
            };
            let fqn = object
                .get("fqn")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Language root row has no string fqn"))?;
            roots.insert(fqn.to_string());
        }
    }
    Ok(roots)
}

/// Guard the post-merge rebuild's own output: every `Language` root the merged
/// branch's graph carried must survive into main's rebuilt graph, and that
/// rebuilt graph must be fresh for the merged HEAD.
///
/// A rebuild that returns `Ok` without writing leaves main's index recorded
/// against the pre-merge commit, so [`git::is_fresh`] is false and the merge
/// unlands rather than landing a graph for a HEAD main no longer holds. A root
/// the branch carried that main's rebuilt graph dropped means the assembly
/// skipped a whole frontend stream; the merged tree still holds those sources,
/// so the index is incomplete and it unlands too. A root main only gains is
/// legitimate — the default branch carries sources the branch never had.
///
/// Both root sets are read over the handle-free live-session request (no handle
/// held), so this is safe under the branch worktree's held lock, and a missing
/// database is a returned error naming it, never a panic.
fn post_rebuild_guard(wt_apg: &Path, main_apg_root: &Path) -> anyhow::Result<()> {
    let branch_roots = language_roots(wt_apg)?;
    let main_roots = language_roots(main_apg_root)?;
    if !git::is_fresh(main_apg_root) {
        // `refusal_message` names the verdict's cause — the differing freshness
        // inputs, or the unreadable database — and is `None` only when there is
        // no scan or no git identity to compare, which the rebuild just left.
        let cause = git::refusal_message(main_apg_root).unwrap_or_else(|| {
            format!(
                "{} records no scan for the merged HEAD",
                main_apg_root.display()
            )
        });
        anyhow::bail!(
            "the post-merge rebuild reported success but main's derived graph is not fresh for the merged HEAD ({cause})"
        );
    }
    let dropped: Vec<&str> = branch_roots
        .difference(&main_roots)
        .map(String::as_str)
        .collect();
    if !dropped.is_empty() {
        anyhow::bail!(
            "the post-merge rebuild dropped Language root(s) the merged branch's graph carried: {} — the merged tree still holds those sources, so the rebuilt graph is incomplete",
            dropped.join(", ")
        );
    }
    Ok(())
}
