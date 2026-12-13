//! The `apg plan verify` coherence gate: planned-node realization, resolved
//! feedback, and change-set durable-spec delta coverage (the merge-base
//! `implemented-by` delta plus the requirement-Satisfies gate).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::artifacts::stamp::fold::fold_events;
use crate::artifacts::stamp::identity::WorktreeContent;
use crate::artifacts::stamp::relevant_set::{branch_code_paths, feedback_target_sha};
use crate::artifacts::stamp::store::StampStore;
use crate::artifacts::{self, parse_args};
use crate::git::{RepoStatusSource, StatusSource};
use crate::schema::Record;
use crate::specs;

use super::{load_plan, project_apg_root, require_apg_root};

/// `apg plan verify <project>` (R5 — renamed from `apply`): the pre-merge
/// coherence gate (PlanCompletion-SPEC.md). Runs against the branch's graph:
///
/// - every planned Implementation node is realized in the code graph (a
///   planned node with no real code at its FQN blocks verify);
/// - every phase carries a green review whose recorded revision equals the
///   phase's current content revision (a never-reviewed phase, or one edited
///   after its review, blocks verify — [`green_review_gate`]);
/// - every phase and the whole-plan review are green (all `Feedback` resolved);
/// - change-set durable-spec delta coverage holds (SPEC §5, requirement
///   `plan-coverage-scoped-to-change-set-delta`): scoped to the branch's
///   merge-base delta against the repo's default branch, every `implemented-by`
///   claim the delta adds, re-points, or removes has its code FQN touched by a
///   plan task, every requirement the delta adds or changes is
///   `Satisfies`'d by a plan phase, and a plan task's `deletes` of code a
///   SURVIVING `implemented-by` claim still names reconciles or repoints that
///   claim in the same change-set (requirement
///   `claimed-code-is-reconciled-before-removal`) ([`coverage_check`]);
/// - the human gate has passed (the navigator's summary; outside the CLI).
///
/// The gate is all this command checks — it performs NO merge and NO graph
/// mutation. Guarded (R5): the verdict is only meaningful against the
/// project's branch graph — outside the project context, or against a stale
/// branch DB, verify refuses. The named project's worktree root is resolved
/// through [`project_apg_root`], so a run from the default checkout opens that
/// worktree's branch DB and reads its split store; `plan_verify_at`'s own
/// gate is unchanged for the in-worktree call from `apg project merge`. On
/// green it prints the merge handoff; the merge act itself is
/// `apg project merge <project>` (git2-operated from the main checkout).
///
/// Invariants are deliberately NOT evaluated here (wont-fix, REVIEW.md): an
/// invariant's body is free prose, so a mechanical pass could not check it,
/// and Invariants-SPEC's "Correctness never depends on them" makes a
/// gate-blocking invariant incoherent with the emergent model — the navigator
/// verifies the GuardedBy set (`apg invariants`) as part of the human gate.
pub(crate) fn plan_verify(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(project) = p.positional.first() else {
        anyhow::bail!("usage: apg plan verify <project>");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    plan_verify_at(&apg_root, project)
}

/// The FQN candidates whose realization satisfies the planned-node gate: the
/// authored `fqn` itself, its language-agnostic identity, and every
/// `<root>.<identity>` variant. Pure — the caller checks each against the
/// branch DB, so a planned node named bare (`apg.cache`) is realized by rooted
/// scanned code (`rust.apg.cache`) and vice versa; the rooted variant covers a
/// separate non-root cargo crate too, whose declaration renders crate-prefixed
/// (`rust.agentfrontend.<fn>`), so a planned node authored bare
/// (`agentfrontend.collect_definitions`) is satisfied by it. Only the identity
/// strip and the known roots are applied — no crate-prefix or suffix guessing.
/// An `UnresolvedTarget` at a candidate is never real: the caller's `impl_label`
/// check admits only the four Implementation labels.
pub(crate) fn realization_candidates(fqn: &str) -> Vec<String> {
    let identity = crate::layers::code_identity(fqn);
    let mut out = vec![fqn.to_string(), identity.to_string()];
    for root in crate::layers::LANGUAGE_ROOTS {
        out.push(format!("{root}.{identity}"));
    }
    out.sort();
    out.dedup();
    out
}

/// Licensing gaps for a `modifies` of a planned Implementation node. Pure — no
/// I/O: the caller supplies the transient plan records (requirement
/// `planned-node-modifies-is-licensed-by-an-earlier-creates`).
///
/// A `modifies` may name a still-planned node only when another task `creates`
/// the same FQN in a strictly earlier plan phase: the modifying task builds on
/// code an earlier phase already introduces. A `modifies` whose target is not a
/// declared planned node is left to the ordinary operation gates and ignored
/// here. Each gap names the planned target and both phases; the output is
/// sorted and deduplicated so the verdict is stable.
pub(crate) fn planned_modify_licensing_gaps(records: &[Record]) -> Vec<String> {
    // The plan's own numbering: phase FQN → phase number.
    let phase_numbers: BTreeMap<&str, u32> = records
        .iter()
        .filter_map(|r| match r {
            Record::PlanPhase { fqn, number, .. } => Some((fqn.as_str(), *number)),
            _ => None,
        })
        .collect();
    // Each declared task's phase, from its `<project>/plan.phase-<n>.task-<k>`
    // FQN: the phase FQN is the prefix before `.task-`, numbered above.
    let task_phase: BTreeMap<&str, u32> = records
        .iter()
        .filter_map(|r| match r {
            Record::Task { fqn, .. } => fqn
                .rsplit_once(".task-")
                .and_then(|(phase_fqn, _)| phase_numbers.get(phase_fqn).copied())
                .map(|n| (fqn.as_str(), n)),
            _ => None,
        })
        .collect();

    // The earliest phase creating each target FQN.
    let mut creates: BTreeMap<&str, u32> = BTreeMap::new();
    for r in records {
        let (from, to) = match r {
            Record::ModuleCreate { from, to }
            | Record::FileCreate { from, to }
            | Record::StructCreate { from, to }
            | Record::FunctionCreate { from, to } => (from, to),
            _ => continue,
        };
        let Some(&phase) = task_phase.get(from.as_str()) else {
            continue;
        };
        creates
            .entry(to.as_str())
            .and_modify(|earliest| *earliest = (*earliest).min(phase))
            .or_insert(phase);
    }

    let planned: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::PlannedNode { fqn, .. } => Some(fqn.as_str()),
            _ => None,
        })
        .collect();

    let mut gaps: Vec<String> = Vec::new();
    for r in records {
        let (from, to) = match r {
            Record::ModuleModify { from, to }
            | Record::FileModify { from, to }
            | Record::StructModify { from, to }
            | Record::FunctionModify { from, to } => (from, to),
            _ => continue,
        };
        if !planned.contains(to.as_str()) {
            continue;
        }
        let Some(&modify_phase) = task_phase.get(from.as_str()) else {
            continue;
        };
        match creates.get(to.as_str()) {
            None => gaps.push(format!(
                "planned node `{to}` is `modifies`d by `{from}` (phase {modify_phase}) but no plan task `creates` it"
            )),
            Some(&create_phase) if create_phase >= modify_phase => gaps.push(format!(
                "planned node `{to}` is `modifies`d by `{from}` (phase {modify_phase}) but its earliest `creates` is in phase {create_phase} — the creator must be in a strictly earlier phase"
            )),
            Some(_) => {}
        }
    }
    gaps.sort();
    gaps.dedup();
    gaps
}

/// The green-review gate's verdict over the transient plan records, pure — no
/// I/O: `(unreviewed, stale)` phase numbers, each sorted and deduplicated.
///
/// Every `Record::PlanPhase` must carry `review_status == Some("green")` whose
/// recorded `reviewed_revision` equals the revision recomputed now by the same
/// pure [`crate::plan_cmd::status::phase_review_revision`] helper `apg plan
/// review` records with — so a phase never reviewed is `unreviewed`, and a
/// phase mutated after its review (its title/deliverable/status, its
/// Satisfies/Gates edges, or one of its tasks) is `stale`. The caller names
/// every blocked phase.
pub(crate) fn green_review_gate(records: &[Record]) -> (Vec<u32>, Vec<u32>) {
    let mut unreviewed: Vec<u32> = Vec::new();
    let mut stale: Vec<u32> = Vec::new();
    for r in records {
        let Record::PlanPhase {
            number,
            review_status,
            reviewed_revision,
            ..
        } = r
        else {
            continue;
        };
        if review_status.as_deref() != Some("green") {
            unreviewed.push(*number);
        } else if reviewed_revision.as_deref()
            != Some(crate::plan_cmd::status::phase_review_revision(records, *number).as_str())
        {
            stale.push(*number);
        }
    }
    unreviewed.sort_unstable();
    unreviewed.dedup();
    stale.sort_unstable();
    stale.dedup();
    (unreviewed, stale)
}

/// The sha-aware feedback verdict over the project's feedback items, pure — no
/// database, event log or git: the caller supplies the folded and mirror
/// statuses plus each judged item's recomputed target sha. Returns the blocking
/// item FQNs, sorted and deduplicated.
///
/// `folded` is [`fold_events`]'s per-item `(derived status, trusted resolve
/// sha)`; only an item with a `feedback-opened` event appears in it. `mirror`
/// is each item's transient mirror status, the fallback authority for an item
/// the log never opened. `target_sha` is the reviewed target's recomputed
/// content sha (through
/// [`feedback_target_sha`](crate::artifacts::stamp::relevant_set::feedback_target_sha))
/// for each resolved item carrying a trusted sha.
///
/// Rules:
///
/// - an `open` or `actioned` item blocks (named in the returned set);
/// - a `resolved` item blocks when its trusted resolve sha differs from the
///   target's recomputed sha — the content moved after it was resolved — and a
///   matching sha passes; a trusted sha with no recomputed sha blocks
///   fail-closed;
/// - an item absent from `folded` (no `feedback-opened` event) falls back to its
///   `mirror` status: `open`/`actioned` blocks, while a mirror `resolved` item
///   has no trusted sha and is never sha-blocked — it predates the event log.
pub(crate) fn feedback_gate(
    folded: &BTreeMap<String, (String, Option<String>)>,
    mirror: &BTreeMap<String, String>,
    target_sha: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut blocked: Vec<String> = Vec::new();
    for (item, (status, trusted)) in folded {
        match status.as_str() {
            "resolved" => {
                if let Some(trusted) = trusted {
                    match target_sha.get(item) {
                        Some(current) if current == trusted => {}
                        _ => blocked.push(item.clone()),
                    }
                }
            }
            // `open`, `actioned`, and any other non-terminal folded status.
            _ => blocked.push(item.clone()),
        }
    }
    for (item, status) in mirror {
        // A folded item is decided by the log above; only an event-less item
        // falls back to its transient mirror status.
        if !folded.contains_key(item) && status != "resolved" {
            blocked.push(item.clone());
        }
    }
    blocked.sort();
    blocked.dedup();
    blocked
}

/// Core of `plan verify` — the coherence gate. Returns the merge handoff
/// message on green, or errors listing every blocker (unreviewed or stale phase
/// reviews, unrealized planned nodes, unresolved feedback, missing or stale
/// required stamps, unlicensed planned-node modifies, and the change-set
/// delta's coverage gaps — uncovered `implemented-by` claims and
/// `Satisfies`-less added-or-changed requirements).
/// Guarded: refuses outside
/// the project context and, from one freshness snapshot, against a stale branch
/// DB (a verdict is only meaningful against the branch's graph — R5) or a
/// branch-database read failure: a retried transient lock/busy read is named
/// contention with its waited/budget pair, a terminal first read names the
/// database and cause with no contention claim, and neither is the stale-graph
/// case, so a stale-graph `apg scan` is not the fix.
/// The coherence handle is opened in the read-only class — a verdict never takes
/// the exclusive read-write class a concurrent reader or writer needs.
pub fn plan_verify_at(apg_root: &Path, project: &str) -> anyhow::Result<()> {
    crate::git::require_membership(apg_root, project)?;
    // Take the extended lock BEFORE judging staleness: `apg scan` holds the same
    // blocking flock for its whole rebuild, so a verify overlapping a scan waits
    // for it and judges the finished branch database instead of a transient one.
    // Readers never take this flock.
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    // One snapshot decides the gate and names every differing input: a `Stale`
    // verdict always carries a non-empty `differing`, a database read failure is
    // contention only when a transient lock/busy read retried (named with its
    // waited/budget pair), while a terminal first read names the database and
    // cause with no contention claim. Neither is staleness — a stale-graph `apg
    // scan` is not the fix — and `Fresh`/`NotApplicable` (no DB or no git repo)
    // proceed as before.
    match crate::git::freshness_snapshot(apg_root) {
        crate::git::FreshnessSnapshot::Stale { differing, .. } => {
            anyhow::bail!(
                "cannot verify `{project}`: the branch graph is stale (differing: {}) — run `apg scan` inside the project worktree first (a verdict is only meaningful against a fresh branch graph)",
                differing.join(", ")
            );
        }
        crate::git::FreshnessSnapshot::Contended {
            database,
            waited,
            budget,
            cause,
            ..
        } => {
            // A terminal first read never retried, so a wait/budget contention claim would misstate it.
            if waited.is_zero() {
                anyhow::bail!(
                    "cannot verify `{project}`: the branch database at `{}` is unreadable: {cause}",
                    database.display()
                );
            }
            anyhow::bail!(
                "cannot verify `{project}`: the branch database at `{}` is unreadable — waited {waited:?} of a {budget:?} budget for the contention to clear; retry once the other process finishes (a stale-graph `apg scan` is not the fix)",
                database.display()
            );
        }
        crate::git::FreshnessSnapshot::Fresh { .. }
        | crate::git::FreshnessSnapshot::NotApplicable { .. } => {}
    }
    let records = load_plan(apg_root, project)?;

    // 0. Every phase carries a green review at its CURRENT content revision.
    // `apg plan review` records the revision from the pure
    // `phase_review_revision` helper; recomputing it here with the same helper
    // catches a phase edited after its review (its recorded revision no longer
    // matches) and a phase never reviewed blocks outright. Early: it needs only
    // the transient plan records, so a blocked plan never opens the branch DB.
    // Every blocked phase is named.
    let (unreviewed, stale) = green_review_gate(&records);
    if !unreviewed.is_empty() || !stale.is_empty() {
        let list = |ns: &[u32]| ns.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
        let mut parts: Vec<String> = Vec::new();
        if !unreviewed.is_empty() {
            parts.push(if unreviewed.len() == 1 {
                format!("phase {} has no green review", unreviewed[0])
            } else {
                format!("phases {} have no green review", list(&unreviewed))
            });
        }
        if !stale.is_empty() {
            parts.push(if stale.len() == 1 {
                format!("phase {}'s review is stale", stale[0])
            } else {
                format!("phases {} have stale reviews", list(&stale))
            });
        }
        anyhow::bail!("phase review gate: {}", parts.join("; "));
    }

    let db = artifacts::ArtifactDb::open_read_only(apg_root)?;

    // 1. Every planned Implementation node in the branch is realized: a scan
    // found real (present) code at its FQN and replaced the placeholder. A
    // planned node still marked `planned`, or with no node at all, blocks
    // verify (PlanCompletion-SPEC.md — the planned-node realization gate).
    // Realization means one of the four Implementation labels — an
    // `UnresolvedTarget` at the FQN is NOT real code (REVIEW: the gate used to
    // accept any node label).
    let mut blocked: Vec<String> = Vec::new();
    let planned: Vec<(&str, &str)> = records
        .iter()
        .filter_map(|r| match r {
            Record::PlannedNode { fqn, kind, .. } => Some((fqn.as_str(), kind.as_str())),
            _ => None,
        })
        .collect();
    for (fqn, kind) in planned {
        // Language-root tolerant (mirrors `classify_code_ref`): realize on ANY
        // `<root>.` variant of the planned node's identity, so the parent
        // (scanned bare) and the child (scanned rooted) agree on the same target.
        let real = |name: &str| db.impl_label(name).is_some() && !db.is_planned(name);
        let realized = realization_candidates(fqn).iter().any(|c| real(c));
        if !realized {
            blocked.push(format!(
                "planned {kind} node `{fqn}` is not realized — a scan must find real code at its FQN before verify (missing or dangling code blocks verify)"
            ));
        }
    }

    // 2. All feedback resolved — every scope. Feedback lives in the project's
    // six transient files: the plan store plus the five tier mirrors (SPEC
    // §5). Feedback attached to a durable layer node or a code node never
    // lands in the plan store, so the gate reads every file itself — skipping
    // absent mirrors (`specs::read_jsonl` errors on a missing path).
    //
    // The sha-aware judgment is [`feedback_gate`]: the event log, not the
    // mirror, is the authority for an item it opened. An `open`/`actioned` item
    // blocks; a `resolved` item whose trusted resolve sha trails its reviewed
    // target's recomputed content sha blocks and is named (the content moved
    // after the resolve); a matching sha passes. An item the log never opened
    // falls back to its transient mirror status — `open`/`actioned` blocks, and
    // a mirror `resolved` with no resolve event has no trusted sha and is not
    // sha-blocked (a pre-change item). The log is opened read-only and the
    // sha recomputation is read-only, so this arm issues no stamp, resolves no
    // Feedback, appends no event and takes no write lock.
    let mut feedback_records: Vec<Record> = Vec::new();
    for f in specs::project_transient_files(apg_root, project) {
        if f.exists() {
            feedback_records.extend(specs::read_jsonl(&f)?);
        }
    }
    let mirror: BTreeMap<String, String> = feedback_records
        .iter()
        .filter_map(|r| match r {
            Record::Feedback { fqn, status, .. } => Some((fqn.clone(), status.clone())),
            _ => None,
        })
        .collect();
    let items: Vec<String> = mirror.keys().cloned().collect();
    // The log is opened read-only, never created: an absent log leaves every
    // item to its mirror fallback.
    let folded = match StampStore::open(apg_root)? {
        Some(store) => fold_events(&store.events()?, &items).feedback,
        None => BTreeMap::new(),
    };
    // Recompute a reviewed target's current sha only for a resolved item the
    // log gave a trusted sha: an open/actioned item blocks without a
    // comparison, and a pre-change (event-less) item has nothing to compare.
    let judged: Vec<(String, String)> = folded
        .iter()
        .filter(|(_, (status, trusted))| status == "resolved" && trusted.is_some())
        .map(|(item, _)| {
            let target = feedback_records
                .iter()
                .find_map(|r| match r {
                    Record::Reviews { from, to } if from == item => Some(to.clone()),
                    _ => None,
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "feedback `{item}` carries no Reviews edge naming its reviewed target — there is no target to sha"
                    )
                })?;
            Ok((item.clone(), target))
        })
        .collect::<anyhow::Result<_>>()?;
    let mut target_sha: BTreeMap<String, String> = BTreeMap::new();
    if !judged.is_empty() {
        let repo = git2::Repository::discover(apg_root).map_err(|e| {
            anyhow::anyhow!(
                "plan verify: discovering the repository for `{}`: {e}",
                apg_root.display()
            )
        })?;
        let captured = RepoStatusSource::scan(&repo).capture().ok_or_else(|| {
            anyhow::anyhow!(
                "plan verify: capturing the worktree status for `{}` failed",
                apg_root.display()
            )
        })?;
        let content = WorktreeContent {
            repo: &repo,
            status: &captured,
        };
        // A durable layer node is its own node file; scanned code and a plan
        // target's touched-file set read the branch database's FQN→path map.
        let code_paths = if judged
            .iter()
            .all(|(_, target)| crate::layers::parse_fqn(target).is_ok())
        {
            BTreeMap::new()
        } else {
            branch_code_paths(&db)?
        };
        for (item, target) in &judged {
            target_sha.insert(
                item.clone(),
                feedback_target_sha(target, apg_root, project, &content, &code_paths)?,
            );
        }
    }
    let unresolved = feedback_gate(&folded, &mirror, &target_sha);

    // Report ALL blocker classes together: every unrealized planned node,
    // every unresolved feedback, and every coverage gap, in one gate refusal.
    let mut problems: Vec<String> = Vec::new();
    problems.extend(blocked);
    if !unresolved.is_empty() {
        problems.push(format!(
            "unresolved review feedback: {} — resolve every `Feedback` before verify",
            unresolved.join(", ")
        ));
    }

    // 2b. Every required stamp name holds a present, current stamp: the stamp
    // gate compares each name's effective `stamp-issued` against a fresh
    // recomputation of the same content sha
    // ([`crate::artifacts::stamp::gate::gate_refusal`]) and names every missing
    // and every stale required name, each already sorted. Read-only — the gate
    // opens the log read-only, so it issues no stamp, resolves no Feedback,
    // appends no event and takes no write lock. Folded into the one refusal
    // beside the open-Feedback arm.
    let stamp_gate = crate::artifacts::stamp::gate::gate_refusal(apg_root, project, &records, &db)?;
    if !stamp_gate.missing.is_empty() || !stamp_gate.stale.is_empty() {
        let mut evidence: Vec<String> = Vec::new();
        if !stamp_gate.missing.is_empty() {
            evidence.push(format!("missing: {}", stamp_gate.missing.join(", ")));
        }
        if !stamp_gate.stale.is_empty() {
            evidence.push(format!(
                "stale (the content changed since the stamp was issued): {}",
                stamp_gate.stale.join(", ")
            ));
        }
        problems.push(format!(
            "required stamp evidence is incomplete — {} — issue each required stamp with `apg stamp {project} <name>` (a stale stamp must be re-issued)",
            evidence.join("; ")
        ));
    }

    // 2c. A `modifies` of a still-planned Implementation node is licensed only
    // by another task's `creates` of the same FQN in a strictly earlier phase
    // (requirement `planned-node-modifies-is-licensed-by-an-earlier-creates`):
    // name every unlicensed planned-node modify.
    let licensing = planned_modify_licensing_gaps(&records);
    if !licensing.is_empty() {
        problems.push(format!(
            "unlicensed planned-node modifies: {} — a `modifies` of a planned FQN requires another task's `creates` of the same FQN in an earlier phase",
            licensing.join("; ")
        ));
    }

    // 3. Change-set durable-spec delta coverage (SPEC §5, requirement
    // plan-coverage-scoped-to-change-set-delta): the MERGE-BASE delta against
    // the default branch scopes the coverage decision. Every `implemented-by`
    // claim the delta adds, re-points, or removes must be touched by a plan
    // task, every requirement the delta adds or changes must be `Satisfies`'d
    // by a plan phase, and a `deletes` of code a SURVIVING `implemented-by`
    // claim still names must reconcile or repoint that claim (requirement
    // `claimed-code-is-reconciled-before-removal`) ([`coverage_check`]). The
    // delta is the one impure read (the merge-base git diff); the coverage
    // decision itself is pure — a pre-existing unchanged claim is exempt, and
    // the Requirement ←driven-by— Service ←realises— Component
    // —implemented-by→ code spine is never walked. Task targets
    // come from the transient plan records — the DB's Task table is static, the plan
    // JSONL is the source of truth. The suggestion names the
    // verb the uncovered FQN's status calls for: a `modifies` over code that
    // already resolves, a `creates` over a planned or still-absent FQN.
    let delta = change_set_spec_delta(apg_root)?;
    let coverage = coverage_check(&records, &delta);
    if !coverage.gaps.is_empty()
        || !coverage.requirement_gaps.is_empty()
        || !coverage.unreconciled_deletes.is_empty()
    {
        let mut lines: Vec<String> = Vec::new();
        if !coverage.gaps.is_empty() {
            let (scanned, planned) = artifacts::code_universes(apg_root)?;
            lines.extend(coverage.gaps.iter().map(|g| {
                let verb = match crate::layers::classify_code_ref(&g.fqn, &scanned, &planned) {
                    crate::layers::CodeRefStatus::Real => "modifies",
                    _ => "creates",
                };
                format!(
                    "solution node `{}` implemented-by `{}` is touched by no plan task (add one with `--verb {verb} --fqn {}`)",
                    g.solution, g.fqn, g.fqn
                )
            }));
        }
        for req in &coverage.requirement_gaps {
            lines.push(format!(
                "requirement `{req}` (added or changed by this change-set) is `Satisfies`'d by no plan phase (add `--satisfies {req}` to a phase)"
            ));
        }
        for d in &coverage.unreconciled_deletes {
            lines.push(format!(
                "solution node `{}` still claims code `{}` that a plan task `deletes` — reconcile or repoint the `implemented-by` claim in the same change-set (remove the edge or point it at the replacement code) so the branch spec stays equal to its code",
                d.solution, d.fqn
            ));
        }
        if !coverage.no_claims.is_empty() {
            lines.push(format!(
                "solution nodes with no implemented-by edge (exempt — nothing to touch, but no code claims them): {}",
                coverage.no_claims.join(", ")
            ));
        }
        problems.push(format!("coverage incomplete: {}", lines.join("; ")));
    }
    if !problems.is_empty() {
        anyhow::bail!("verify coherence gate blocked: {}", problems.join("; "));
    }
    if !coverage.no_claims.is_empty() {
        eprintln!(
            "apg: warning: solution nodes with no implemented-by edge (exempt from coverage — nothing to touch, but no code claims them): {}",
            coverage.no_claims.join(", ")
        );
    }
    println!(
        "Verify gate passed for {project}: every planned node is realized, all feedback resolved, solution coverage holds."
    );
    println!(
        "Merge: `apg project merge {project}` from the main checkout (verify gate → merge → main rebuild; push/tag remain human-approved acts)."
    );
    Ok(())
}

/// One uncovered `implemented-by` code FQN with the solution node that claims
/// it (SPEC §5 derived coverage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageGap {
    /// The owning solution node FQN (`solution.system.<name>` /
    /// `solution.container.<name>` / `solution.component.<name>`).
    pub solution: String,
    /// The `implemented-by` code FQN no plan task touches.
    pub fqn: String,
}

/// The change-set delta coverage verdict (SPEC §5): the delta's uncovered
/// `implemented-by` claims, its claim-less solution-node warning, its
/// added-or-changed requirements no plan phase `Satisfies`, and the surviving
/// claims a plan task's `deletes` leaves unreconciled (requirement
/// `claimed-code-is-reconciled-before-removal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageReport {
    /// The uncovered `implemented-by` FQNs with their owning solution node —
    /// non-empty iff coverage does NOT hold (the coherence gate refuses).
    pub gaps: Vec<CoverageGap>,
    /// In-scope solution nodes declaring NO `implemented-by` edge — exempt
    /// from the coverage rule (with no FQN there is nothing to touch),
    /// surfaced as a warning so the bridge gap ("no code claims this node")
    /// stays visible.
    pub no_claims: Vec<String>,
    /// Deleted code a SURVIVING `implemented-by` claim still names — the
    /// deletion-drift arm (requirement
    /// `claimed-code-is-reconciled-before-removal`): non-empty iff a `deletes`
    /// task removes code the branch spec still claims. The coherence gate
    /// refuses, naming the owning solution node and the deleted code FQN.
    pub unreconciled_deletes: Vec<CoverageGap>,
    /// The delta's ADDED-or-CHANGED requirement FQNs
    /// (`requirements.requirement.<name>`) that NO plan phase `Satisfies` —
    /// non-empty iff the requirement-Satisfies gate fails (the coherence gate
    /// refuses, naming each uncovered requirement FQN).
    pub requirement_gaps: Vec<String>,
}

/// The merge-base durable-spec delta the pure coverage decision consumes: the
/// branch's `apg/layers/**` against the merge-base with the repo's default
/// branch. It is the obligation set [`coverage_check`] reads behind
/// `apg plan verify` (ordinary lint excludes the delta gates, SPEC §9.3).
/// Pure data — the impure git diff stays in the caller (`change_set_spec_delta`)
/// so the coverage decision itself stays a pure fn.
///
/// The law: `requirements.requirement.plan-coverage-scoped-to-change-set-delta`
/// (clauses 2-3, 6 and 7) and `domain.entity.plan-coverage`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpecDelta {
    /// The delta's ADDED or RE-POINTED `implemented-by` claims, each an
    /// `(owning solution node FQN, code FQN)` pair (law clause 2): every added
    /// or changed edge obliges its code FQN to be touched by a plan task
    /// (verb- and status-agnostic, compared by language-agnostic code identity
    /// so `rust.apg.x` ≡ `apg.x`).
    pub added_claims: Vec<(String, String)>,
    /// The delta's REMOVED `implemented-by` claims, each an
    /// `(owning solution node FQN, code FQN)` pair (law clause 3): a removed
    /// edge — or a removed solution node carrying one — obliges a
    /// `deletes`/`modifies` task over its code FQN. Kept distinct from
    /// [`Self::added_claims`] so a RE-POINTED edge keeps BOTH the old and the
    /// new code FQN in scope.
    pub removed_claims: Vec<(String, String)>,
    /// The branch spec's SURVIVING `implemented-by` claims — every
    /// `(owning solution node FQN, code FQN)` claim still declared at the
    /// branch tip (requirement `claimed-code-is-reconciled-before-removal`).
    /// A plan task's `deletes` of one of these code FQNs is drift unless the
    /// same change-set reconciles or repoints the claim, so a surviving claim
    /// naming deleted code blocks verify.
    pub surviving_claims: Vec<(String, String)>,
    /// The in-scope solution node FQNs (`solution.system.<name>` /
    /// `solution.container.<name>` / `solution.component.<name>`) declaring NO
    /// `implemented-by` edge — the `no_claims` warning (law clause 6), never a
    /// blocker: with no claim there is no FQN to touch.
    pub no_claims: Vec<String>,
    /// The delta's ADDED-or-CHANGED requirement FQNs
    /// (`requirements.requirement.<name>`) the requirement-Satisfies gate
    /// checks against the phase `Satisfies` set (law clause 7): a requirement
    /// the delta adds or changes must be `Satisfies`'d by at least one plan
    /// phase, the refusal naming the requirement FQN.
    pub changed_requirements: Vec<String>,
}

/// Compute the **merge-base durable-spec delta** the coverage decision scopes
/// itself to: the branch's `apg/layers/**` node files against the merge-base
/// of the branch tip with the repo's default branch
/// (`requirements.requirement.plan-coverage-scoped-to-change-set-delta`
/// clauses 2-3/5/6, `domain.entity.plan-coverage`). This is the impure half of
/// the coverage rule — it opens the repo's object database and reads the base
/// tree — yielding the pure-data [`SpecDelta`] the pure [`coverage_check`]
/// consumes behind `apg plan verify`.
///
/// The delta carries:
///
/// - [`SpecDelta::added_claims`] — the `implemented-by` targets a solution node
///   gains (an added or re-pointed edge), each an
///   `(owning solution FQN, code FQN)` pair (clause 2);
/// - [`SpecDelta::removed_claims`] — the targets it loses (a removed edge, a
///   re-pointed edge's OLD target, or every target of a solution node removed
///   on the branch) (clause 3). A re-pointed edge therefore keeps BOTH the old
///   and the new code FQN in scope;
/// - [`SpecDelta::surviving_claims`] — every `implemented-by` claim still
///   declared at the branch tip: the input to the deletion-drift arm, so a
///   plan task's `deletes` of code a surviving claim names blocks verify
///   unless the change-set reconciles or repoints the claim (requirement
///   `claimed-code-is-reconciled-before-removal`);
/// - [`SpecDelta::no_claims`] — solution nodes the delta adds or changes that
///   declare NO `implemented-by` edge (clause 6); and
/// - [`SpecDelta::changed_requirements`] — requirement FQNs the delta adds or
///   changes (clause 7's requirement-Satisfies gate input).
///
/// **Degenerate fail-safe (clause 5):** when no default branch resolves, the
/// default ref or the branch tip is unavailable, or the merge-base tree
/// carries no parseable durable spec (`<layout>/layers/**/*.json` is absent or
/// empty), the WHOLE branch spec is the delta — every branch claim is added,
/// every branch requirement changed, every claim-less branch solution node a
/// `no_claims` entry. It never returns a silently-empty delta, which would
/// silently pass coverage: an empty base collapses to the same code path as a
/// branch diffed against nothing. Every vector is sorted (claims by
/// `(solution, code)`; `no_claims`/`changed_requirements` plain), so the
/// verdict and tests are deterministic.
pub fn change_set_spec_delta(apg_root: &Path) -> anyhow::Result<SpecDelta> {
    let identity = crate::git::repo_identity(apg_root)?;
    let branch_nodes = crate::layers::read_existing_nodes(apg_root)?;

    // The merge-base tree's durable node files. `None` ⇒ the base is absent
    // (no default branch, no ref, no merge-base, or no parseable spec there),
    // which collapses to the whole-branch delta below.
    let base_nodes: Option<Vec<crate::layers::NodeFile>> = (|| {
        let default = identity.default_branch.as_deref()?;
        // Refs are shared across linked worktrees, so the main-root repo
        // resolves both the default and the project branch by name.
        let repo = git2::Repository::open(&identity.main_root).ok()?;
        let default_commit = repo
            .find_reference(&format!("refs/heads/{default}"))
            .or_else(|_| repo.find_reference(&format!("refs/remotes/origin/{default}")))
            .ok()?
            .peel_to_commit()
            .ok()?;
        let checkout_repo = git2::Repository::open(&identity.checkout_root).ok();
        let branch_commit = match identity.branch.as_deref() {
            Some(branch) => repo
                .find_reference(&format!("refs/heads/{branch}"))
                .ok()?
                .peel_to_commit()
                .ok()?,
            None => checkout_repo.as_ref()?.head().ok()?.peel_to_commit().ok()?,
        };
        let base_oid = repo
            .merge_base(branch_commit.id(), default_commit.id())
            .ok()?;
        let base_tree = repo.find_commit(base_oid).ok()?.tree().ok()?;

        // The repo-relative layout dir (`apg`) — exactly how the node files
        // are addressed inside the base tree.
        let layout = std::fs::canonicalize(apg_root)
            .ok()
            .and_then(|p| {
                p.strip_prefix(&identity.checkout_root)
                    .ok()
                    .map(Path::to_path_buf)
            })
            .unwrap_or_else(|| PathBuf::from(specs::LAYOUT));
        let prefix = format!("{}/{}/", layout.display(), crate::layers::LAYERS_DIR);

        let mut out: Vec<crate::layers::NodeFile> = Vec::new();
        base_tree
            .walk(git2::TreeWalkMode::PreOrder, |root, entry| {
                if entry.kind() != Some(git2::ObjectType::Blob) {
                    return 0;
                }
                let name = entry.name().unwrap_or_default();
                let path = format!("{root}{name}");
                if !name.ends_with(".json") || !path.starts_with(&prefix) {
                    return 0;
                }
                if let Ok(blob) = repo.find_blob(entry.id())
                    && let Ok(node) =
                        serde_json::from_slice::<crate::layers::NodeFile>(blob.content())
                {
                    out.push(node);
                }
                0
            })
            .ok()?;
        if out.is_empty() { None } else { Some(out) }
    })();

    // Solution nodes = the three C4 kinds; a claim is an `implemented-by` out
    // edge whose target is the code FQN.
    let is_solution = |n: &crate::layers::NodeFile| {
        n.layer == "solution"
            && matches!(n.node_type.as_str(), "system" | "container" | "component")
    };
    let is_requirement =
        |n: &crate::layers::NodeFile| n.layer == "requirements" && n.node_type == "requirement";
    let claims = |n: &crate::layers::NodeFile| -> BTreeSet<String> {
        n.out
            .iter()
            .filter(|e| e.kind == "implemented-by")
            .map(|e| e.target.clone())
            .collect()
    };

    let base = base_nodes.as_deref().unwrap_or(&[]);
    let mut base_solutions: BTreeMap<String, &crate::layers::NodeFile> = BTreeMap::new();
    let mut base_requirements: BTreeMap<String, &crate::layers::NodeFile> = BTreeMap::new();
    for n in base {
        if is_solution(n) {
            base_solutions.insert(
                crate::layers::fqn(crate::layers::Layer::Solution, &n.node_type, &n.name),
                n,
            );
        }
        if is_requirement(n) {
            base_requirements.insert(
                crate::layers::fqn(crate::layers::Layer::Requirements, &n.node_type, &n.name),
                n,
            );
        }
    }
    let mut branch_solutions: BTreeMap<String, &crate::layers::NodeFile> = BTreeMap::new();
    let mut branch_requirements: BTreeMap<String, &crate::layers::NodeFile> = BTreeMap::new();
    for n in &branch_nodes {
        if is_solution(n) {
            branch_solutions.insert(
                crate::layers::fqn(crate::layers::Layer::Solution, &n.node_type, &n.name),
                n,
            );
        }
        if is_requirement(n) {
            branch_requirements.insert(
                crate::layers::fqn(crate::layers::Layer::Requirements, &n.node_type, &n.name),
                n,
            );
        }
    }

    let mut added_claims: BTreeSet<(String, String)> = BTreeSet::new();
    let mut removed_claims: BTreeSet<(String, String)> = BTreeSet::new();
    let mut no_claims: BTreeSet<String> = BTreeSet::new();
    let mut changed_requirements: BTreeSet<String> = BTreeSet::new();

    // Set-difference each solution node's claims across the base. An empty
    // base (the degenerate case) makes every branch target an added claim and
    // every branch requirement changed — the whole-branch delta.
    let all_solutions: BTreeSet<&String> = base_solutions
        .keys()
        .chain(branch_solutions.keys())
        .collect();
    for solution in all_solutions {
        let base_targets = base_solutions
            .get(solution)
            .copied()
            .map(claims)
            .unwrap_or_default();
        let branch_targets = branch_solutions
            .get(solution)
            .copied()
            .map(claims)
            .unwrap_or_default();
        for code in branch_targets.difference(&base_targets) {
            added_claims.insert((solution.clone(), code.clone()));
        }
        for code in base_targets.difference(&branch_targets) {
            removed_claims.insert((solution.clone(), code.clone()));
        }
    }

    // No-claim warning (clause 6): only solution nodes the delta ADDED or
    // CHANGED, declaring no `implemented-by` edge.
    for (solution, node) in &branch_solutions {
        let changed = base_solutions
            .get(solution)
            .copied()
            .is_none_or(|b| b != *node);
        if changed && claims(node).is_empty() {
            no_claims.insert(solution.clone());
        }
    }

    // Requirement-Satisfies gate input (clause 7): requirements the delta added
    // or changed (their node file differs at — or is absent from — the base).
    for (requirement, node) in &branch_requirements {
        let changed = base_requirements
            .get(requirement)
            .copied()
            .is_none_or(|b| b != *node);
        if changed {
            changed_requirements.insert(requirement.clone());
        }
    }

    // The branch spec's SURVIVING claims (the deletion-drift arm's input): every
    // `implemented-by` target still declared at the branch tip. A plan task's
    // `deletes` of one of these is drift unless the same change-set reconciles
    // or repoints the claim.
    let mut surviving_claims: BTreeSet<(String, String)> = BTreeSet::new();
    for (solution, node) in &branch_solutions {
        for code in claims(node) {
            surviving_claims.insert((solution.clone(), code));
        }
    }

    Ok(SpecDelta {
        added_claims: added_claims.into_iter().collect(),
        removed_claims: removed_claims.into_iter().collect(),
        surviving_claims: surviving_claims.into_iter().collect(),
        no_claims: no_claims.into_iter().collect(),
        changed_requirements: changed_requirements.into_iter().collect(),
    })
}

/// Change-set delta coverage (SPEC §5, requirement
/// plan-coverage-scoped-to-change-set-delta). Pure — no I/O: the caller
/// supplies the transient plan records (the
/// `.trans/plans/<project>.jsonl`, not the DB's static Task table, is the task
/// source of truth) and the merge-base durable-spec [`SpecDelta`].
///
/// Two obligations, both scoped to the delta:
///
/// 1. **Implemented-by claims** — every `implemented-by` claim the delta adds,
///    re-points, or removes (a removed edge, or a removed solution node
///    carrying one) obliges its code FQN to be touched by at least one plan
///    task. A task touches its per-kind operation edges' targets (plus the
///    companion destination of a renames/moves); a target-less task (no
///    operation edge) touches nothing.
///    Coverage is verb-agnostic and status-agnostic: a
///    `creates` over a still-planned FQN counts exactly like a `modifies` over
///    real code, and a renames/moves destination counts. FQNs are compared by
///    language-agnostic identity, so `rust.apg.x` ≡ `apg.x`. This walk never
///    follows the Requirement ←driven-by— Service ←realises— Component
///    —implemented-by→ code spine — ONLY the merge-base delta's claims widen
///    scope; an unchanged pre-existing claim is exempt.
///
/// 2. **Requirement-Satisfies gate** — every requirement the delta adds or
///    changes must be `Satisfies`'d by at least one plan phase (the phase
///    `Satisfies` set is read from the plan records' `Record::Satisfies -> to`
///    edges). An uncovered requirement is a
///    [`CoverageReport::requirement_gaps`] entry, named by its FQN.
///
/// 3. **Deletion drift** (requirement
///    `claimed-code-is-reconciled-before-removal`) — a plan task's `deletes`
///    of a code FQN that a SURVIVING `implemented-by` claim still names (the
///    branch spec claims code the change-set removes) must reconcile or repoint
///    that claim in the same change-set. Any surviving claim on a deleted FQN
///    is a [`CoverageReport::unreconciled_deletes`] entry, named by the owning
///    solution node and the deleted code FQN. A claim the change-set removes or
///    repoints is no longer surviving, so a deletion that also reconciles is
///    clean.
///
/// A delta solution node declaring NO `implemented-by` edge is exempt — with
/// no FQN there is nothing to touch — but is reported in
/// [`CoverageReport::no_claims`] (a warning, never a blocker).
pub fn coverage_check(records: &[Record], delta: &SpecDelta) -> CoverageReport {
    // Language-agnostic identity (commit 7a6ed03e + `code_identity`): the durable
    // plan may name a rooted FQN (`rust.apg.cache`) while the solution node's
    // `implemented-by` target is bare (`apg.cache`), or vice versa — compare
    // IDENTITIES, not raw strings, so coverage is root-agnostic.
    let mut touched: BTreeSet<&str> = BTreeSet::new();
    for r in records {
        if let Record::Task { fqn, .. } = r {
            // Coverage comes from the task's per-kind operation edges only —
            // every `<kind>_<verb>` edge's target plus every renames/moves
            // `Record::Target` destination edge; a target-less task (no
            // operation edge) touches nothing.
            for e in records {
                let (from, to) = match e {
                    Record::ModuleCreate { from, to }
                    | Record::FileCreate { from, to }
                    | Record::StructCreate { from, to }
                    | Record::FunctionCreate { from, to }
                    | Record::ModuleModify { from, to }
                    | Record::FileModify { from, to }
                    | Record::StructModify { from, to }
                    | Record::FunctionModify { from, to }
                    | Record::ModuleDelete { from, to }
                    | Record::FileDelete { from, to }
                    | Record::StructDelete { from, to }
                    | Record::FunctionDelete { from, to }
                    | Record::ModuleRename { from, to }
                    | Record::FileRename { from, to }
                    | Record::StructRename { from, to }
                    | Record::FunctionRename { from, to }
                    | Record::ModuleMove { from, to }
                    | Record::FileMove { from, to }
                    | Record::StructMove { from, to }
                    | Record::FunctionMove { from, to }
                    | Record::Target { from, to } => (from, to),
                    _ => continue,
                };
                if from == fqn && !to.is_empty() {
                    touched.insert(crate::layers::code_identity(to));
                }
            }
        }
    }

    // The requirement-Satisfies gate set: every requirement a phase
    // `Satisfies` (`Record::Satisfies -> to`).
    let satisfied: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Satisfies { to, .. } => Some(to.as_str()),
            _ => None,
        })
        .collect();

    // Arm (a): every changed/new/removed implemented-by claim's code FQN must
    // be touched by a plan task. A re-pointed edge contributes BOTH its old
    // (removed_claims) and new (added_claims) FQN.
    let mut gaps: Vec<CoverageGap> = Vec::new();
    for (solution, fqn) in delta.added_claims.iter().chain(delta.removed_claims.iter()) {
        if !touched.contains(crate::layers::code_identity(fqn)) {
            gaps.push(CoverageGap {
                solution: solution.clone(),
                fqn: fqn.clone(),
            });
        }
    }
    // Deterministic order for the verdict and the tests.
    gaps.sort_by(|a, b| (&a.solution, &a.fqn).cmp(&(&b.solution, &b.fqn)));
    gaps.dedup();

    // Arm (b): every delta-added-or-changed requirement must be Satisfies'd by
    // a phase; the refusal names the uncovered requirement FQN.
    let mut requirement_gaps: Vec<String> = delta
        .changed_requirements
        .iter()
        .filter(|req| !satisfied.contains(req.as_str()))
        .cloned()
        .collect();
    requirement_gaps.sort();
    requirement_gaps.dedup();

    // Arm (c): deletion drift (requirement
    // `claimed-code-is-reconciled-before-removal`). Collect every code FQN a
    // plan task `deletes` (by language-agnostic identity), then flag each
    // SURVIVING implemented-by claim that still names one: the change-set
    // removes the code but leaves the branch spec claiming it. A claim the
    // change-set removed or repointed is absent from `surviving_claims`, so a
    // deletion that reconciles is clean.
    let deleted: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::ModuleDelete { to, .. }
            | Record::FileDelete { to, .. }
            | Record::StructDelete { to, .. }
            | Record::FunctionDelete { to, .. } => Some(crate::layers::code_identity(to)),
            _ => None,
        })
        .collect();
    let mut unreconciled_deletes: Vec<CoverageGap> = delta
        .surviving_claims
        .iter()
        .filter(|(_, fqn)| deleted.contains(crate::layers::code_identity(fqn)))
        .map(|(solution, fqn)| CoverageGap {
            solution: solution.clone(),
            fqn: fqn.clone(),
        })
        .collect();
    unreconciled_deletes.sort_by(|a, b| (&a.solution, &a.fqn).cmp(&(&b.solution, &b.fqn)));
    unreconciled_deletes.dedup();

    let mut no_claims = delta.no_claims.clone();
    no_claims.sort();
    no_claims.dedup();

    CoverageReport {
        gaps,
        no_claims,
        requirement_gaps,
        unreconciled_deletes,
    }
}

/// Whether the layers store has a requirement with this FQN
/// (`requirements.requirement.<name>` — one node file per requirement under
/// `apg/layers/requirements/requirement/`, no project prefix; the legacy spec
/// JSONL is gone).
pub(crate) fn spec_has_requirement(
    apg_root: &Path,
    _project: &str,
    req_fqn: &str,
) -> anyhow::Result<bool> {
    Ok(crate::layers::read_existing_nodes(apg_root)?
        .iter()
        .any(|n| {
            n.layer == "requirements"
                && n.node_type == "requirement"
                && crate::layers::fqn(crate::layers::Layer::Requirements, &n.node_type, &n.name)
                    == req_fqn
        }))
}
