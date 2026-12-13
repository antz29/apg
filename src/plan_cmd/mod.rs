//! `apg plan` — the phased execution plan that bridges the spec to present
//! code (the execution + apply model). The plan is implicit and transient by
//! design (R22): one per project worktree, born with the worktree and dying
//! with its branch at `apg project merge` or `apg project delete`, so there is
//! no plan-create, plan-remove or plan-metadata verb. It lives in the
//! worktree's gitignored store at `apg/.trans/plan/` — `phase-<n>.jsonl` phase
//! metadata, `tasks-<n>.jsonl` that phase's task definitions, `planned.jsonl`
//! the plan-wide planned Implementation nodes and `progress.jsonl` the task
//! statuses; `.trans/plans/<project>.jsonl` is only the plans-tier feedback
//! companion, never the plan. The plan-writer authors the tier-4 additions as
//! **planned Implementation nodes** (`apg plan add <project> planned <kind>
//! <fqn>` — Module/File/Struct/Function marked `status: planned` at the FQN
//! where the code will land, GraphModel-SPEC.md); a task declares how it
//! touches the Implementation tier through its **verb**
//! (`creates`/`modifies`/`deletes`/`renames`/`moves`, SPEC §5) with the target
//! FQN(s) recorded on the task itself. Nothing advances automatically with
//! `plan done`/`plan complete` — those are assertion + milestone only; a branch
//! scan **replaces realized planned nodes**. The plan lives for the branch's
//! single apply act, whose coherence gate
//! (every planned node realized, all feedback resolved, and the change-set
//! durable-spec delta covered — SPEC §5, requirement
//! `plan-coverage-scoped-to-change-set-delta`: scoped to the branch's
//! merge-base delta against the repo's default branch, so every
//! `implemented-by` claim the delta adds, re-points, or removes is touched by a
//! plan task and every requirement the delta adds or changes is `Satisfies`'d
//! by a plan phase; an unchanged pre-existing claim is exempt, and a solution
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
pub(crate) use status::{plan_complete, plan_done, plan_note, plan_review, plan_undone};
pub(crate) use verify::{plan_verify, spec_has_requirement};

#[cfg(test)]
pub(crate) use authoring::{cascade_remove, link_phase_edges, push_gate, validate_task_assignment};
#[cfg(test)]
pub(crate) use render::render_phase_tasks;
// Reached by the phase-1 `spec_lint_refusal_text` unit test.
#[cfg(test)]
pub(crate) use verify::{realization_candidates, spec_lint_refusal_text};

// The unit/int tests reach the schema/collections names through
// `use super::*`; keep them reachable in test builds only, so a non-test build
// carries no unused import.
#[cfg(test)]
use crate::schema::Record;
#[cfg(test)]
use std::collections::BTreeSet;

pub fn cmd_plan(args: &[String]) -> anyhow::Result<()> {
    let Some(sub) = args.first().map(|s| s.as_str()) else {
        anyhow::bail!(
            "usage: apg plan <add|update|rm> <project> <phase|task|planned> … | apg plan <done|undone|note|complete|review> … | apg plan <render|verify> <project>"
        );
    };
    match sub {
        // Every mutating verb is a project-context act (R3). The guard runs
        // BEFORE dispatch, so no verb core resolves a project, a registry row
        // or the worktree's plan store first — an absent context refuses as
        // such, never as `no plan for project …`, a registry refusal or a
        // store read.
        "add" | "update" | "rm" | "done" | "undone" | "note" | "complete" | "review" => {
            let apg_root = require_apg_root()?;
            crate::git::require_project_context(&apg_root)?;
            // The plan is implicit — born with the worktree, one per branch,
            // dying with it — so `add`/`update`/`rm` take only a sub-entity.
            // Refuse the bare plan-level form here, before any project or
            // store resolution.
            if matches!(sub, "add" | "update" | "rm") {
                let p = crate::artifacts::parse_args(&args[1..]);
                if let (Some(project), None) = (p.positional.first(), p.positional.get(1)) {
                    anyhow::bail!(
                        "a plan is implicit — born with the worktree, one per branch, dying with it at `apg project merge` or `apg project delete` — so `apg plan {sub} {project}` has no plan-create, plan-remove or plan-metadata step. Author and edit a plan entity with `apg plan add {project} phase <n> …`, `apg plan add {project} task <phase> <k> …`, `apg plan add {project} planned <kind> <fqn> …`, or the matching `apg plan update` / `apg plan rm` sub-entity forms"
                    );
                }
            }
            match sub {
                "add" => plan_add(&args[1..]),
                "update" => plan_update(&args[1..]),
                "rm" => plan_rm(&args[1..]),
                "done" => plan_done(&args[1..]),
                "undone" => plan_undone(&args[1..]),
                "note" => plan_note(&args[1..]),
                "review" => plan_review(&args[1..]),
                _ => plan_complete(&args[1..]),
            }
        }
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
