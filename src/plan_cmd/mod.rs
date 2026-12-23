//! `apg plan` — the phased execution plan that bridges the spec to present
//! code (the execution + apply model). The plan is implicit and transient by
//! design (R22): one per project worktree, born with the worktree and dying
//! with its branch at `apg project merge` or `apg project delete`, so there is
//! no plan-create, plan-remove or plan-metadata verb. It lives in the
//! worktree's gitignored store at `apg/.trans/plan/` — `phase-<n>.jsonl` phase
//! metadata, `tasks-<n>.jsonl` that phase's task definitions, `planned.jsonl`
//! the plan-wide planned Implementation nodes and `progress.jsonl` the task
//! statuses; `.trans/plans/<project>.jsonl` is only the plans-tier feedback
//! companion, never the plan. The mutating surface is grouped by entity —
//! `apg plan phase|task|planned add|update|rm <project> …` (the planned group
//! narrowed to `add|rm`), the `apg plan task status <project> <task-fqn>
//! <planned|started|done|cancelled>` leaf, and `apg plan stamp <project>
//! <name>`, beside the `apg plan verify|render <project>` reads. The
//! plan-writer authors the tier-4 additions as **planned Implementation
//! nodes** (`apg plan planned add <project> <kind> <fqn>` —
//! Module/File/Struct/Function marked `status: planned` at the FQN where the
//! code will land, GraphModel-SPEC.md); a task declares how it touches the
//! Implementation tier through its **verb**
//! (`creates`/`modifies`/`deletes`/`renames`/`moves`, SPEC §5) with the target
//! FQN(s) recorded on the task itself. A task-status move is an assertion
//! only — `done` writes no promotion, and nothing advances automatically; a
//! branch scan **replaces realized planned nodes**. The plan lives for the
//! branch's single apply act, whose coherence gate
//! (every planned node realized, all feedback resolved, and the change-set
//! durable-spec delta covered — SPEC §5, requirement
//! `plan-coverage-scoped-to-change-set-delta`: scoped to the branch's
//! merge-base delta against the repo's default branch, so every
//! `implemented-by` claim the delta adds, re-points, or removes is touched by a
//! plan task; an unchanged pre-existing claim is exempt, and a solution
//! node with no `implemented-by` edge is a warning, never a blocker) precedes
//! the merge + rebuild of `main`'s graph (PlanCompletion-SPEC.md).
//!
//! The cohesive groups live in submodules — the per-worktree plan store
//! ([`store`]), the plan envelope ([`envelope`]), the add/update/rm authoring
//! surface ([`authoring`]), the status/milestone commands ([`status`]), the
//! coherence gate ([`verify`]), and the markdown renderer ([`render`]) — all
//! re-exported here so `crate::plan_cmd::<name>` keeps resolving.

pub mod authoring;
pub mod envelope;
pub mod render;
pub mod status;
pub mod store;
pub mod verify;

pub use authoring::*;
pub use envelope::*;
pub use status::*;
pub use verify::*;

// The crate-internal CLI wrappers and cross-module helpers cannot travel
// through a `pub use …::*` glob (their visibility is narrower than `pub`);
// re-export them explicitly so `cmd_plan` and the unit tests reach
// them through `crate::plan_cmd::<name>` / `super::*`.
pub(crate) use authoring::{plan_add, plan_rm, plan_update};
pub(crate) use envelope::{plan_project, require_apg_root};
pub(crate) use render::plan_render;
pub(crate) use verify::plan_verify;

#[cfg(test)]
pub(crate) use authoring::{cascade_remove, link_phase_edges, push_gate, validate_task_assignment};
#[cfg(test)]
pub(crate) use render::render_phase_tasks;
#[cfg(test)]
pub(crate) use verify::realization_candidates;

// The unit/int tests reach the schema/collections names through
// `use super::*`; keep them reachable in test builds only, so a non-test build
// carries no unused import.
#[cfg(test)]
use crate::schema::Record;
#[cfg(test)]
use std::collections::BTreeSet;

/// Maps a `apg plan task status` state token onto the accepted transition
/// target. `planned` is refused as an unreachable target — no core moves a task
/// back to `planned` — and any other unknown token names the accepted states.
pub fn task_status_leaf(token: &str) -> anyhow::Result<&'static str> {
    match token {
        "started" => Ok("started"),
        "done" => Ok("done"),
        "cancelled" => Ok("cancelled"),
        "planned" => anyhow::bail!(
            "`planned` is not a reachable task-status target — no plan transition moves a task back to `planned`; the accepted target states are `started`, `done` and `cancelled`"
        ),
        other => anyhow::bail!(
            "unknown task status `{other}` — the accepted states are planned|started|done|cancelled"
        ),
    }
}

pub fn cmd_plan(args: &[String]) -> anyhow::Result<()> {
    let Some(sub) = args.first().map(|s| s.as_str()) else {
        anyhow::bail!(
            "usage: apg plan <phase|task> <add|update|rm> <project> … | apg plan planned <add|rm> <project> … | apg plan task status <project> <task-fqn> <planned|started|done|cancelled> [--durable] | apg plan stamp <project> <name> | apg plan <render|verify> <project>"
        );
    };
    match sub {
        // The mutating verbs are grouped by entity — `phase`/`task` take
        // `add`/`update`/`rm`, `planned` takes `add`/`rm`, and `task` also
        // takes the `status` leaf. Every one is a project-context act (R3): the guard runs BEFORE
        // dispatch, so no verb core resolves a project, a registry row or the
        // worktree's plan store first — an absent context refuses as such,
        // never as `no plan for project …`, a registry refusal or a store read.
        "phase" | "task" | "planned" => {
            let apg_root = require_apg_root()?;
            crate::git::require_project_context(&apg_root)?;
            let group = sub;
            let Some(verb) = args.get(1).map(String::as_str) else {
                let verbs = if group == "planned" {
                    "add|rm"
                } else {
                    "add|update|rm"
                };
                anyhow::bail!("usage: apg plan {group} <{verbs}> <project> …");
            };
            // A planned node is declared once and removed once; the grouped
            // surface advertises no `planned update`, so it is refused by name.
            if (group, verb) == ("planned", "update") {
                anyhow::bail!(
                    "`apg plan planned update` is retired — a planned Implementation node is revised by removing and re-declaring it: `apg plan planned rm <project> <fqn>`, then `apg plan planned add <project> <kind> <fqn> …`"
                );
            }
            let Some(project) = args.get(2) else {
                anyhow::bail!("usage: apg plan {group} {verb} <project> …");
            };
            // The status leaf maps a state token onto the existing transition
            // cores, whose matrix keeps `done` and `cancelled` terminal.
            if (group, verb) == ("task", "status") {
                let (Some(task_fqn), Some(state)) = (args.get(3), args.get(4)) else {
                    anyhow::bail!(
                        "usage: apg plan task status <project> <task-fqn> <planned|started|done|cancelled> [--durable]"
                    );
                };
                let flags = crate::artifacts::parse_args(&args[5..]);
                let durable = match flags.get("durable") {
                    Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
                    None => flags.has("durable"),
                };
                let apg_root = project_apg_root(&apg_root, project)?;
                return match task_status_leaf(state)? {
                    "started" => plan_start_at_with_durable(&apg_root, project, task_fqn, durable),
                    "done" => plan_done_at_with_durable(&apg_root, project, task_fqn, durable),
                    "cancelled" => {
                        plan_cancel_at_with_durable(&apg_root, project, task_fqn, durable)
                    }
                    other => unreachable!("task_status_leaf returned `{other}`"),
                };
            }
            // The authoring cores parse `<project> <phase|task|planned> …`; the
            // grouped surface supplies `<group> <verb> <project> …`, so forward
            // the project and group ahead of the remaining coordinates.
            let mut forwarded = Vec::with_capacity(args.len() - 1);
            forwarded.push(project.clone());
            forwarded.push(group.to_string());
            forwarded.extend_from_slice(&args[3..]);
            match verb {
                "add" => plan_add(&forwarded),
                "update" => plan_update(&forwarded),
                "rm" => plan_rm(&forwarded),
                other => {
                    let verbs = if group == "planned" {
                        "`add` or `rm`"
                    } else {
                        "`add`, `update` or `rm`"
                    };
                    anyhow::bail!("unknown `apg plan {group}` subcommand: {other} — use {verbs}")
                }
            }
        }
        // A plan is implicit — born with the worktree, one per branch, dying with
        // it — so the plan-level verbs are retired: each names the grouped surface.
        "add" | "update" | "rm" | "start" | "cancel" | "done" | "note" | "review" => {
            anyhow::bail!(
                "`apg plan {sub}` is retired — a plan is implicit, born with the worktree and dying with it, so author and edit its entities through the grouped surface: `apg plan phase add|update|rm <project> …`, `apg plan task add|update|rm <project> …`, `apg plan task status <project> <task-fqn> <planned|started|done|cancelled>`, `apg plan planned add|rm <project> …`, `apg plan stamp <project> <name>`, or `apg plan verify|render <project>`"
            );
        }
        // The stamp issuer is a plan leaf; it carries its own project-context
        // guard inside `cmd_stamp`.
        "stamp" => crate::stamp_cmd::cmd_stamp(&args[1..]),
        // Reads and the gate stay legal on main: `render` reads the NAMED
        // project's worktree store, and `verify` takes its own
        // `require_membership` inside `plan_verify_at` (the gate is scoped to
        // the project's branch).
        "render" => plan_render(&args[1..]),
        "verify" => plan_verify(&args[1..]),
        // R5: `apg plan apply` was renamed `verify` — the binary applies
        // nothing; verify is the pre-merge coherence gate.
        "apply" => anyhow::bail!(
            "`apg plan apply` was renamed `verify` (R5) — the binary applies nothing; run `apg plan verify <project>` (the merge act is `apg project merge <project>`)"
        ),
        other => anyhow::bail!("unknown apg plan subcommand: {other}"),
    }
}

#[cfg(test)]
mod tests;
