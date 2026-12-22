//! `apg plan stamp` — issue a signed stamp of a named relevant set.
//!
//! One verb: `apg plan stamp <project> <name>`. It is a project-context act
//! (R3): the worktree/branch guard runs before the named project is resolved,
//! then the project is resolved to its own worktree `apg/` root through the plan
//! envelope's one project seam. From there [`cmd_stamp`] carries the whole
//! issuance refusal surface — a malformed `<kind>:<scope>` name, an
//! undeterminable signer, a name outside the signer's granted role, and a name
//! whose reviewed artifact does not exist — and, for a `review:plan-phase-<n>`,
//! the plan boundary the phase sits behind — delegating the name parse, the
//! signer and the grant table to [`relevant_set`] and [`grant`], the predecessor
//! evidence to [`gate`], and the append itself to [`issue`]. On success the
//! content sha the event recorded is printed.

use crate::artifacts::parse_args;
use crate::artifacts::stamp::relevant_set::StampName;
use crate::artifacts::stamp::{gate, grant, issue, relevant_set};
use crate::schema::Record;

/// Issues a stamp of `name`'s reviewed set in `project` as the signing agent
/// `APG_CALLER_AGENT` names, printing the content sha it recorded.
///
/// A `review:plan-phase-<n>` additionally needs a current `review:plan-skeleton`
/// and a phase `n` declaring at least one task — its member set,
/// [`phase_members`](crate::plan_cmd::status::phase_members) — checked after the
/// name/grant/artifact refusals and before the event is appended, so a refusal
/// appends no event.
///
/// A `review:plan-holistic` needs a current `review:plan-phase-<n>` for every
/// phase not yet latched complete (`completion: Some(true)`, the plan-write
/// latch — never a re-derived completion verdict). The phases are walked in
/// ascending number and the walk stops at the first offender, so the refusal
/// names the earliest unlatched phase without a current review.
///
/// A `review:implementation-phase-<n>` needs every member of phase `n`'s task
/// set — [`phase_members`](crate::plan_cmd::status::phase_members), the same
/// `Contains`-derived set the completion latch and the start gate use — to read
/// `done` or `cancelled` through
/// [`task_status_or_planned`](crate::plan_cmd::store::task_status_or_planned).
/// The members are walked in ascending FQN order and the first non-terminal one
/// is named, so the order is lexicographic on the task FQN, never numeric task
/// number. A phase with no members refuses outright: it can never latch and has
/// nothing terminal to review.
///
/// A `review:phase-pre-start-<n>` needs phase `n - 1` to carry its stored
/// `completion: Some(true)` latch (the plan-write latch — never a re-derived
/// completion verdict), then a current `review:plan-phase-<n>` and a current
/// `review:plan-holistic`, checked in that order before the event is appended.
/// Phase 1 refuses outright: it has no predecessor phase whose completion the
/// pre-start review could require, the holistic plan review covering it.
pub fn cmd_stamp(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let (Some(project), Some(name)) = (
        p.positional.first().map(String::as_str),
        p.positional.get(1).map(String::as_str),
    ) else {
        anyhow::bail!(
            "usage: apg plan stamp <project> <name> — issue a signed stamp of `<name>`'s reviewed set in `<project>`"
        );
    };

    // R3: a stamp is a project-context act. The guard runs before the named
    // project is resolved, so an absent context refuses as such rather than as
    // an unregistered project.
    let apg_root_hint = crate::plan_cmd::envelope::require_apg_root()?;
    crate::git::require_project_context(&apg_root_hint)?;
    let apg_root = crate::plan_cmd::envelope::project_apg_root(&apg_root_hint, project)?;

    // The name's parse yields the set selector and the kind; the raw string
    // `name` is the exact `<kind>:<scope>` the parse accepted, recorded verbatim
    // as the event's `name`.
    let (stamp, _kind) = relevant_set::parse_name(name)?;
    let signer = grant::signer_from_env()?;
    if !grant::check_grant(&signer, name) {
        anyhow::bail!(
            "refused: `{signer}` is not granted the stamp name `{name}`. Fix: issue it as a reviewer the grant table covers that name for (`requirements-reviewer` ahead of `review:requirements`, `domain-reviewer` ahead of `review:domain`, `solution-reviewer` ahead of `review:solution`, `agent.constraints-reviewer` as `review:global`'s sole holder and holder of no lint scope, `plan-review` for the plan bounds, `implementation-phase-reviewer` for an implementation phase), or pick a name `{signer}` holds."
        );
    }
    if !relevant_set::artifact_exists(stamp, &apg_root, project)? {
        anyhow::bail!(
            "refused: stamp name `{name}` has no reviewed artifact in project `{project}` — the `apg/layers/` files or plan phase it covers do not exist. Fix: author the artifact this name reviews, then re-run `apg plan stamp {project} {name}`."
        );
    }

    // The plan boundary a phase review sits behind: a current plan skeleton and
    // a phase that declares a task. The skeleton is a plan name, so
    // `require_predecessor` opens the branch database and hashes the plan store
    // exactly as the issuer does; the phase's task set is the shared
    // `Contains`-derived member set the completion latch and the start gate use,
    // never the `tasks-<n>.jsonl` bucket and never an FQN prefix.
    if let StampName::PlanPhase(number) = stamp {
        gate::require_predecessor(&apg_root, project, &[StampName::PlanSkeleton])?;
        let records = crate::plan_cmd::store::load_store(&apg_root, project)?;
        let holds_a_task = records
            .iter()
            .find_map(|record| match record {
                Record::PlanPhase { fqn, number: n, .. } if *n == number => Some(fqn.as_str()),
                _ => None,
            })
            .is_some_and(|phase_fqn| {
                !crate::plan_cmd::status::phase_members(&records, phase_fqn).is_empty()
            });
        if !holds_a_task {
            anyhow::bail!(
                "refused: stamp name `{name}` reviews plan phase {number}, which declares no task — `review:plan-phase-{number}` requires a current `review:plan-skeleton` and at least one task in phase {number}. Fix: add a task to phase {number} (`apg plan task add {project} {number} …`), re-issue `review:plan-skeleton`, then re-run `apg plan stamp {project} {name}`."
            );
        }
    }

    // The holistic arm: every phase not yet latched complete must show a current
    // `review:plan-phase-<n>`. The walk runs in ascending phase number and stops
    // at the first refusal, so the earliest unlatched phase without a current
    // review is the one named. A latched phase (`completion: Some(true)`) is
    // passed over: the stored latch is the evidence, never a re-derived verdict,
    // so a phase whose tasks happen to look terminal is still gated while
    // unlatched. Phases come from the store's own `PlanPhase` records; no
    // `tasks-<n>.jsonl` bucket and no FQN prefix is consulted.
    if let StampName::PlanHolistic = stamp {
        let records = crate::plan_cmd::store::load_store(&apg_root, project)?;
        let mut phases: Vec<(u32, Option<bool>)> = records
            .iter()
            .filter_map(|record| match record {
                Record::PlanPhase {
                    number, completion, ..
                } => Some((*number, *completion)),
                _ => None,
            })
            .collect();
        phases.sort_unstable_by_key(|(number, _)| *number);
        for (number, completion) in phases {
            if completion == Some(true) {
                continue;
            }
            gate::require_predecessor(&apg_root, project, &[StampName::PlanPhase(number)])?;
        }
    }

    // The implementation-phase arm: every member of the phase's member set must
    // be terminal (`done` or `cancelled`). The set is the shared
    // `Contains`-derived one the completion latch and the start gate use — never
    // the `tasks-<n>.jsonl` bucket and never an FQN prefix — with the records'
    // statuses already folded through `progress.jsonl`. The walk runs in the
    // set's ascending FQN order, so the offender named is lexicographically
    // first on the task FQN rather than numerically first. A phase with no
    // members refuses outright: it can never latch and has nothing terminal to
    // review.
    if let StampName::ImplementationPhase(number) = stamp {
        let records = crate::plan_cmd::store::load_store(&apg_root, project)?;
        let phase_fqn = records.iter().find_map(|record| match record {
            Record::PlanPhase { fqn, number: n, .. } if *n == number => Some(fqn.as_str()),
            _ => None,
        });
        let members = phase_fqn
            .map(|phase_fqn| crate::plan_cmd::status::phase_members(&records, phase_fqn))
            .unwrap_or_default();
        if members.is_empty() {
            anyhow::bail!(
                "refused: stamp name `{name}` reviews implementation phase {number}, which declares no task — a phase with no members can never complete and has nothing terminal to review. Fix: add a task to phase {number} (`apg plan task add {project} {number} …`), then re-run `apg plan stamp {project} {name}`."
            );
        }
        for task in members {
            let status = records
                .iter()
                .find_map(|record| match record {
                    Record::Task { fqn, status, .. } if fqn.as_str() == task => {
                        Some(status.as_str())
                    }
                    _ => None,
                })
                .unwrap_or_default();
            let status = crate::plan_cmd::store::task_status_or_planned(status);
            if !matches!(status, "done" | "cancelled") {
                anyhow::bail!(
                    "refused: stamp name `{name}` reviews implementation phase {number}, but task `{task}` is `{status}` — `review:implementation-phase-{number}` requires every task of phase {number} to be `done` or `cancelled`. Fix: finish or cancel `{task}` (`apg plan task status {project} {task} done`), then re-run `apg plan stamp {project} {name}`."
                );
            }
        }
    }

    // The phase pre-start arm: a later phase revalidates its plan against the
    // live code and spec before it begins, so it demands the phase it follows
    // already complete — phase `n - 1` carrying its stored `completion:
    // Some(true)` latch, the plan-write latch, never a re-derived completion
    // verdict (an undeclared phase `n - 1` refuses identically) — and then the
    // plan reviews its revalidation re-issues on drift: the phase's own
    // `review:plan-phase-<n>` first, then the holistic `review:plan-holistic`.
    // The order is the ladder: each rung's refusal names only its own missing
    // predecessor. Phase 1 has no predecessor phase whose completion the
    // pre-start review could require — the holistic plan review covers it.
    if let StampName::PhasePreStart(number) = stamp {
        if number <= 1 {
            anyhow::bail!(
                "refused: stamp name `{name}` reviews the pre-start of plan phase {number}, which has no predecessor phase whose completion the pre-start review could require — the holistic plan review covers phase 1. Fix: no pre-start stamp is issued for phase {number}; issue the plan's holistic review instead, and reserve `review:phase-pre-start-<n>` for a phase above 1."
            );
        }
        let previous = number - 1;
        let records = crate::plan_cmd::store::load_store(&apg_root, project)?;
        let latched = records.iter().any(|record| {
            matches!(
                record,
                Record::PlanPhase { number, completion, .. }
                    if *number == previous && *completion == Some(true)
            )
        });
        if !latched {
            anyhow::bail!(
                "refused: stamp name `{name}` reviews the pre-start of plan phase {number} — the plan declares no completed phase {previous} carrying its stored completion latch (`completion: true`), the predecessor this pre-start review requires. Fix: complete phase {previous} first (a non-empty task set, every task `done` or `cancelled`, its valid `review:implementation-phase-{previous}` stamp and zero open Feedback on the phase or its tasks), then re-run `apg plan stamp {project} {name}`."
            );
        }
        gate::require_predecessor(&apg_root, project, &[StampName::PlanPhase(number)])?;
        gate::require_predecessor(&apg_root, project, &[StampName::PlanHolistic])?;
    }

    let sha = issue::issue_stamp_with_durable(stamp, name, &apg_root, project, &signer, durable)?;
    // A completing `review:implementation-phase-<n>` moves the tree's derived
    // authored identity, so publish the new `PlanPhase.completion` verdict in
    // the branch graph — exactly the funnel's write-less half — or the next
    // plan-store write reads the graph stale. A missing database stays a no-op
    // (the funnel's own rule); a present one's failure is surfaced.
    if apg_root.join(crate::specs::TRANS).join("db.lbug").exists() {
        let records = crate::artifacts::project::assembled_records(&apg_root, project, None)?;
        if durable {
            crate::artifacts::db::reproject_plan_completion_with_durable(
                &apg_root, &records, true,
            )?;
        } else {
            crate::artifacts::db::reproject_plan_completion(&apg_root, &records)?;
        }
    }
    // After the cell is republished (when a DB exists), persist the latch the
    // completion-cell verdict now grants through the store's one write. The
    // latch does not depend on the derived DB being present.
    if let StampName::ImplementationPhase(_) = stamp {
        crate::plan_cmd::status::persist_completion_latch(&apg_root, project, durable)?;
    }
    println!("{sha}");
    Ok(())
}
