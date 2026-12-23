//! The `apg plan` authoring surface: the phase/task/planned
//! `add`/`update`/`rm` arms, the task verb/target validation, and the phase
//! `Gates` edge machinery.

use std::collections::BTreeSet;
use std::path::Path;

use crate::artifacts::{self, parse_args};
use crate::layers::NodeProperties;
use crate::schema::Record;
use crate::specs;

use super::{load_plan, plan_project, require_apg_root, store, write_through_with_durable};

/// `apg plan phase update <project> <n> [--title …] [--deliverable …]
/// [--prereq <n>]*` /
/// `apg plan task update <project> <phase> <k> [--title …]
/// [--assigned-to <agent-fqn>] --implements <component-fqn>
/// [--<kind>-<create|modify|delete|move|rename> <fqn>]… [--target …]`.
///
/// The plan itself is implicit — born with the worktree, one per branch — so
/// there is no plan-level record: a plan-level update (no group positional) is
/// a named refusal naming the two sub-entity forms (a phase's or task's own
/// title is edited there). A planned node is revised by removing and
/// re-declaring it, so the grouped surface advertises no planned-node update.
/// The wrapper resolves the named project's worktree root through
/// [`super::envelope::project_apg_root`], so the store read/write live in that
/// project's worktree rather than the cwd checkout's (the session's transient
/// write holds `specs.lock` across the critical section).
///
/// A missing flag leaves that dimension unchanged: the phase/task arms update in
/// place (every phase/task and every edge survives — except the phase's replaced
/// Gates set and the task's replaced assignment/operation edges). Every arm
/// refuses an absent target. On the task arm a supplied
/// `--assigned-to`/`--implements`/operation flag set replaces that edge
/// dimension (an omitted one leaves the existing edges untouched); a task
/// always names exactly one `implements` Component, so an update may neither
/// clear nor empty it. A renames/moves operation edge takes its destination
/// from `--target`.
/// `apg plan link` is retired: its bridge set-semantics live in
/// `apg plan phase update <project> <n> --prereq <n>`.
pub(crate) fn plan_update(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let Some(project) = p.positional.first() else {
        anyhow::bail!(
            "usage: apg plan phase update <project> <n> … | apg plan task update <project> <phase> <k> …"
        );
    };
    let Some(kind) = p.positional.get(1).map(|s| s.as_str()) else {
        // No second positional means "the plan itself" — which no longer exists.
        // Refuse before any project/store resolution so the message is the same
        // whatever the project's registration state.
        anyhow::bail!(
            "a plan is implicit — born with the worktree, one per branch — so it carries no plan-level title or strategy to merge. Update a plan entity with `apg plan phase update {project} <n> …` or `apg plan task update {project} <phase> <k> …`; a phase's or task's own title is edited there"
        );
    };
    let apg_root = super::envelope::project_apg_root(&require_apg_root()?, project)?;
    let mut records = load_plan(&apg_root, project)?;
    match kind {
        "phase" => {
            let Some(n) = p.positional.get(2).and_then(|s| s.parse::<u32>().ok()) else {
                anyhow::bail!(
                    "usage: apg plan phase update <project> <n> [--title …] [--deliverable …] [--prereq <n>]*"
                );
            };
            let prereqs = p.has("prereq").then(|| p.all("prereq"));
            plan_update_phase_at(
                project,
                &mut records,
                n,
                p.get("title").as_deref(),
                p.get("deliverable").as_deref(),
                prereqs.as_deref(),
            )?;
            write_through_with_durable(&apg_root, project, &records, durable)?;
            println!("Updated phase {n} of plan {project}");
        }
        "task" => {
            let (Some(phase), Some(k)) = (
                p.positional.get(2).and_then(|s| s.parse::<u32>().ok()),
                p.positional.get(3).and_then(|s| s.parse::<u32>().ok()),
            ) else {
                anyhow::bail!(
                    "usage: apg plan task update <project> <phase> <k> [--title …] [--assigned-to <agent-fqn>] --implements <component-fqn> [--<kind>-<create|modify|delete|move|rename> <fqn>]… [--target <destination-fqn>]"
                );
            };
            // An omitted dimension leaves its edge set untouched; a supplied
            // one replaces it (an empty operation set is a target-less
            // activity).
            let assigned = p.has("assigned-to").then(|| p.all("assigned-to"));
            let implements = p.all("implements");
            if implements.len() > 1 {
                anyhow::bail!(
                    "a task implements exactly one Component — pass --implements <component-fqn> once (got {})",
                    implements.len()
                );
            }
            let implements = implements.into_iter().next();
            let operations = task_operations_supplied(&p)
                .then(|| parse_task_operations(&p))
                .transpose()?;
            plan_update_task_at(
                &apg_root,
                project,
                &mut records,
                phase,
                k,
                p.get("title").as_deref(),
                assigned.as_deref(),
                implements.as_deref(),
                operations.as_deref(),
            )?;
            write_through_with_durable(&apg_root, project, &records, durable)?;
            println!("Updated task {k} in plan.phase-{phase} of {project}");
        }
        other => anyhow::bail!("unknown plan update kind `{other}` — phase|task"),
    }
    Ok(())
}

/// Core of the `phase update` arm: update a phase's title/deliverable IN PLACE
/// (the phase record + the plan `Contains` edge + every task `Contains` edge
/// survive) and fold `apg plan link`'s `Gates` set-semantics into the same
/// surface.
///
/// `prereqs` is `Option` so an omitted flag leaves the phase's outgoing `Gates`
/// set untouched while a passed set replaces it (via [`link_phase_edges`]). An
/// absent phase is refused, and so is any update of a phase carrying its stored
/// completion latch: a complete (terminal) phase keeps the title, deliverable
/// and prereqs it completed with. The guard is per target phase, so another,
/// unlatched phase still updates.
#[allow(clippy::too_many_arguments)]
pub fn plan_update_phase_at(
    project: &str,
    records: &mut Vec<Record>,
    n: u32,
    title: Option<&str>,
    deliverable: Option<&str>,
    prereqs: Option<&[String]>,
) -> anyhow::Result<()> {
    let fqn = format!("{project}/plan.phase-{n:02}");
    if !records
        .iter()
        .any(|r| matches!(r, Record::PlanPhase { fqn: pf, .. } if pf == &fqn))
    {
        anyhow::bail!(
            "update phase: `{fqn}` is not a phase of `{project}` (author it first with `apg plan phase add {project} {n} …`)"
        );
    }
    // A phase carrying its stored completion latch is frozen before any
    // mutation: its title, deliverable and prereqs are the ones it completed
    // with. The guard is per target phase, so another phase still updates.
    if records.iter().any(|r| {
        matches!(
            r,
            Record::PlanPhase {
                fqn: pf,
                completion: Some(true),
                ..
            } if pf == &fqn
        )
    }) {
        anyhow::bail!(
            "update phase {n} of `{project}` — `{fqn}` is complete (terminal): its stored completion latch is set, so its title, deliverable and prereqs may no longer be updated"
        );
    }
    // In-place title/deliverable update: no remove/re-add, so the phase record
    // and every task `Contains` edge survive.
    for r in records.iter_mut() {
        if let Record::PlanPhase {
            fqn: pf,
            title: t,
            deliverable: d,
            ..
        } = r
            && pf == &fqn
        {
            if let Some(t2) = title {
                *t = t2.to_string();
            }
            if let Some(d2) = deliverable {
                *d = d2.to_string();
            }
        }
    }
    // Gates replaced only when a set was passed: an omitted flag leaves the
    // phase's current outgoing edges untouched.
    if let Some(prs) = prereqs {
        link_phase_edges(&fqn, prs, records)?;
    }
    Ok(())
}

/// Pure decision core of the `task update` arm: update a task's fields IN
/// PLACE, preserving its `status` and every incident `Reviews` edge. A supplied
/// `assigned` or `implements` dimension replaces that edge set; a supplied
/// `operations` dimension replaces the task's whole operation edge set (an
/// empty slice is a target-less activity, an omitted slice leaves the edges
/// untouched). Every effective dimension is re-validated exactly as `add` does
/// — see [`validate_task_assignment`] and [`validate_task_operations`] — so an
/// update can never introduce a dangling assignment or an invalid operation,
/// and the effective `implements` Component must name exactly one solution
/// Component (a cleared or empty value is refused before any mutation). An
/// absent task is refused before any mutation, and so is any update of a task
/// whose target phase carries its stored completion latch (a complete/terminal
/// phase is frozen — title, assignment, implements and every operation edge
/// alike; the guard is per target phase, so a task of a different, unlatched
/// phase still updates).
///
/// `universes` = `(agents, components, scanned, planned)`: the branch graph's
/// Agent roster, the solution layer's Component FQNs, and the two task-verb
/// code-reference universes `validate_task_operations` classifies against.
/// Returns the updated record set; the input is left untouched on a refusal.
/// Pure — no I/O.
#[allow(clippy::too_many_arguments)]
pub fn plan_update_task_decision(
    project: &str,
    records: &[Record],
    phase: u32,
    k: u32,
    title: Option<&str>,
    assigned: Option<&[String]>,
    implements: Option<&str>,
    operations: Option<&[TaskOperation]>,
    universes: (
        BTreeSet<String>,
        BTreeSet<String>,
        BTreeSet<String>,
        BTreeSet<String>,
    ),
) -> anyhow::Result<Vec<Record>> {
    let fqn = format!("{project}/plan.phase-{phase:02}.task-{k}");
    if !records
        .iter()
        .any(|r| matches!(r, Record::Task { fqn: tf, .. } if tf == &fqn))
    {
        anyhow::bail!(
            "update task: `{fqn}` is not a task of `{project}` (author it first with `apg plan task add {project} {phase} {k} …`)"
        );
    }
    // A task of a terminal (latched) phase is frozen before any validation or
    // mutation; the guard is per target phase, so a task of a different,
    // unlatched phase still updates.
    let phase_fqn = format!("{project}/plan.phase-{phase:02}");
    if records.iter().any(|r| {
        matches!(
            r,
            Record::PlanPhase {
                fqn: pf,
                completion: Some(true),
                ..
            } if pf == &phase_fqn
        )
    }) {
        anyhow::bail!(
            "task {k} under phase {phase} of `{project}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so its title, assignment, implements and operation edges may no longer be updated"
        );
    }
    // Effective dimensions: each supplied value, else the stored edge set.
    let cur_assigned: Vec<String> = records
        .iter()
        .filter_map(|r| match r {
            Record::AssignedTo { from, to } if from == &fqn => Some(to.clone()),
            _ => None,
        })
        .collect();
    let cur_implements = records.iter().find_map(|r| match r {
        Record::Implements { from, to } if from == &fqn => Some(to.clone()),
        _ => None,
    });
    let cur_operations = task_operations_from_records(records, &fqn);
    let eff_assigned: &[String] = assigned.unwrap_or(&cur_assigned);
    let eff_implements = match implements {
        Some("") => None,
        Some(component) => Some(component.to_string()),
        None => cur_implements,
    };
    let eff_operations: &[TaskOperation] = operations.unwrap_or(&cur_operations);
    let (agents, components, scanned, planned) = universes;
    validate_task_assignment(
        eff_assigned,
        eff_implements.as_deref(),
        &agents,
        &components,
    )?;
    validate_task_operations(eff_operations, &scanned, &planned)?;
    // Rewrite only the dimensions the update supplies, leaving every other
    // incident edge — `status` and `Reviews` included — untouched.
    let mut updated = records.to_vec();
    if let Some(assigned) = assigned {
        updated.retain(|r| !matches!(r, Record::AssignedTo { from, .. } if from == &fqn));
        for agent in assigned {
            updated.push(Record::AssignedTo {
                from: fqn.clone(),
                to: agent.clone(),
            });
        }
    }
    if let Some(component) = implements {
        updated.retain(|r| !matches!(r, Record::Implements { from, .. } if from == &fqn));
        updated.push(Record::Implements {
            from: fqn.clone(),
            to: component.to_string(),
        });
    }
    if let Some(operations) = operations {
        updated.retain(|r| {
            !(task_operation_of(r).is_some_and(|(_, _, from, _)| from == fqn)
                || matches!(r, Record::Target { from, .. } if from == &fqn))
        });
        push_task_operations(&mut updated, &fqn, operations);
    }
    for r in updated.iter_mut() {
        if let Record::Task {
            fqn: tf, title: t, ..
        } = r
            && tf == &fqn
            && let Some(x) = title
        {
            *t = x.to_string();
        }
    }
    Ok(updated)
}

/// Core of the `task update` arm: gathers the assignment and task-verb
/// universes and applies [`plan_update_task_decision`].
#[allow(clippy::too_many_arguments)]
pub fn plan_update_task_at(
    apg_root: &Path,
    project: &str,
    records: &mut Vec<Record>,
    phase: u32,
    k: u32,
    title: Option<&str>,
    assigned: Option<&[String]>,
    implements: Option<&str>,
    operations: Option<&[TaskOperation]>,
) -> anyhow::Result<()> {
    let (agents, components) = task_assignment_universes(apg_root)?;
    let (scanned, planned) = task_verb_universes(apg_root, records)?;
    let updated = plan_update_task_decision(
        project,
        records,
        phase,
        k,
        title,
        assigned,
        implements,
        operations,
        (agents, components, scanned, planned),
    )?;
    *records = updated;
    Ok(())
}

/// Pure decision core of the retired planned-node update: update a planned
/// node's kind/name/parent IN PLACE, repointing the parent `Contains` edge
/// (set semantics: every `Contains` targeting the FQN is dropped, the new
/// parent pushed when non-empty) while preserving every other incident edge. It
/// is unreachable from the grouped surface — a planned node is revised by
/// removing and re-declaring it (`apg plan planned rm` then `apg plan planned
/// add`). Refuses an absent planned node, an invalid node kind, and a real code
/// FQN (a realized placeholder is no longer a plan), naming the injected code
/// label (defaulting to `code`).
///
/// `universes` = the two task-verb code-reference universes: `scanned` (every
/// real code FQN the last scan produced) and `planned` (the injected planned
/// universe); the plan records' own `Record::PlannedNode` FQNs are unioned
/// into `planned` here, matching `task_verb_universes`. The label closure is
/// called only on the Real refusal path. Pure — no I/O.
pub fn plan_update_planned_decision(
    records: &[Record],
    fqn: &str,
    node_kind: Option<&str>,
    name: Option<&str>,
    parent: Option<&str>,
    universes: (BTreeSet<String>, BTreeSet<String>),
    label: impl FnOnce() -> Option<String>,
) -> anyhow::Result<Vec<Record>> {
    let Some((cur_kind, cur_name, cur_parent)) = records.iter().find_map(|r| match r {
        Record::PlannedNode {
            fqn: pf,
            kind,
            name,
            parent,
        } if pf == fqn => Some((kind.clone(), name.clone(), parent.clone())),
        _ => None,
    }) else {
        anyhow::bail!(
            "update planned: `{fqn}` is not declared in this plan (declare it first with `apg plan planned add <project> <kind> {fqn}`)"
        );
    };
    let eff_kind = node_kind.unwrap_or(cur_kind.as_str());
    if !["module", "file", "struct", "function"].contains(&eff_kind) {
        anyhow::bail!("planned node kind must be module/file/struct/function, got `{eff_kind}`");
    }
    // A planned FQN that has since become real scanned code is no longer a
    // placeholder — the scanner-replace superseded the plan's claim on it.
    let (scanned, mut planned) = universes;
    planned.extend(records.iter().filter_map(|r| match r {
        Record::PlannedNode { fqn, .. } => Some(fqn.clone()),
        _ => None,
    }));
    if crate::layers::classify_code_ref(fqn, &scanned, &planned)
        == crate::layers::CodeRefStatus::Real
    {
        let label = label().unwrap_or_else(|| "code".to_string());
        anyhow::bail!(
            "planned node `{fqn}` already resolves to a `{label}` code node — a plan never plans existing code (plan the delta, not the present)"
        );
    }
    let eff_name = name.unwrap_or(cur_name.as_str());
    let eff_parent = parent.unwrap_or(cur_parent.as_str());
    let mut updated = records.to_vec();
    for r in updated.iter_mut() {
        if let Record::PlannedNode {
            fqn: pf,
            kind,
            name,
            parent,
        } = r
            && pf == fqn
        {
            *kind = eff_kind.to_string();
            *name = eff_name.to_string();
            *parent = eff_parent.to_string();
        }
    }
    // Repoint the parent `Contains` edge (set semantics): drop every Contains
    // edge targeting this planned node, then add the new parent when one is
    // set. No other incident edge is touched.
    updated.retain(|r| !matches!(r, Record::Contains { to, .. } if to == fqn));
    if !eff_parent.is_empty() {
        updated.push(Record::Contains {
            from: eff_parent.to_string(),
            to: fqn.to_string(),
            properties: NodeProperties::default(),
        });
    }
    Ok(updated)
}

/// Core of the retired planned-node update: gathers the task-verb code-reference
/// universes (`task_verb_universes`) and the Real-path Implementation label
/// (`session_impl_label`) and applies [`plan_update_planned_decision`].
pub fn plan_update_planned_at(
    apg_root: &Path,
    records: &mut Vec<Record>,
    fqn: &str,
    node_kind: Option<&str>,
    name: Option<&str>,
    parent: Option<&str>,
) -> anyhow::Result<()> {
    let updated = plan_update_planned_decision(
        records,
        fqn,
        node_kind,
        name,
        parent,
        task_verb_universes(apg_root, records)?,
        || session_impl_label(apg_root, fqn).ok().flatten(),
    )?;
    *records = updated;
    Ok(())
}

/// `apg plan phase|task|planned rm <project> … [--force]`
/// — the remove arm of the strict grouped add/update/rm plan surface. A plan is
/// implicit — born with the worktree, one per branch, dying with it at
/// `apg project merge` or `apg project delete` — so a missing second positional
/// has no plan-remove step: that arm keeps a defensive refusal naming the three
/// sub-entity forms (the dispatch refuses the same form first). `phase`/`task`/
/// `planned` remove one sub-entity. Without `--force` a remove refuses while the
/// entity still has dependents (a phase with tasks, a `done` or feedback-bearing
/// task, a `planned` node targeted by a `creates` task), naming the dependent and
/// the `--force` escape; `--force` cascades the entity and its dependents. A
/// non-existent entity is a hard error, never a silent no-op. Every arm rewrites
/// the whole-record JSONL exactly once (never a half-deleted plan) — the core
/// functions do the load → in-memory cascade → single write-through, so a
/// refusal or a mid-cascade failure leaves the store byte-identical.
///
/// The wrapper resolves the named project's worktree root through
/// [`super::envelope::project_apg_root`] before dispatching, so every arm
/// loads, cascades and writes that project's own store and takes the spec lock
/// in its worktree rather than the cwd checkout's.
pub(crate) fn plan_rm(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let Some(project) = p.positional.first() else {
        anyhow::bail!("usage: apg plan phase|task|planned rm <project> … [--force]");
    };
    let force = p.has("force");
    let Some(kind) = p.positional.get(1).map(|s| s.as_str()) else {
        anyhow::bail!(
            "a plan is implicit — born with the worktree, one per branch, dying with it at `apg project merge` or `apg project delete` — so a plan has no plan-remove step. Remove a plan entity with `apg plan phase rm {project} <n> …`, `apg plan task rm {project} <phase> <k> …`, or `apg plan planned rm {project} <fqn> …`"
        );
    };
    let apg_root = super::envelope::project_apg_root(&require_apg_root()?, project)?;
    match kind {
        "phase" => {
            let Some(n) = p.positional.get(2).and_then(|s| s.parse::<u32>().ok()) else {
                anyhow::bail!("usage: apg plan phase rm <project> <n> [--force]");
            };
            plan_rm_phase_at_with_durable(&apg_root, project, n, force, durable)
        }
        "task" => {
            let (Some(phase), Some(k)) = (
                p.positional.get(2).and_then(|s| s.parse::<u32>().ok()),
                p.positional.get(3).and_then(|s| s.parse::<u32>().ok()),
            ) else {
                anyhow::bail!("usage: apg plan task rm <project> <phase> <k> [--force]");
            };
            plan_rm_task_at_with_durable(&apg_root, project, phase, k, force, durable)
        }
        "planned" => {
            let Some(fqn) = p.positional.get(2) else {
                anyhow::bail!("usage: apg plan planned rm <project> <fqn> [--force]");
            };
            plan_rm_planned_at_with_durable(&apg_root, project, fqn, force, durable)
        }
        other => anyhow::bail!("unknown plan rm kind `{other}` — phase|task|planned"),
    }
}

/// Shared remove cascade: drop every node record at `fqns` plus every incident
/// edge ([`artifacts::remove_node`]), delete every `Feedback` record whose
/// `Reviews` edge names a removed FQN together with that edge — a Feedback dies
/// with its target (feedback-follows-its-target) — then garbage-collect any
/// `Note` record left with no remaining `Details` edge. Pure: the caller
/// rewrites the store exactly once ([`persist_rm`]), so all the cascade work is
/// in memory and any failure before that single write leaves the on-disk plan
/// untouched (plan-rm-atomic).
pub(crate) fn cascade_remove(records: &mut Vec<Record>, fqns: &[String]) {
    // Capture the reviewing Feedback FQNs before the strip removes the
    // `Reviews` edges that name their targets, then strip each one — its record
    // and every incident edge — in the same pass as its target.
    let removed: BTreeSet<&str> = fqns.iter().map(String::as_str).collect();
    let orphaned: BTreeSet<String> = records
        .iter()
        .filter_map(|r| match r {
            Record::Reviews { from, to } if removed.contains(to.as_str()) => Some(from.clone()),
            _ => None,
        })
        .collect();
    for fqn in fqns.iter().chain(orphaned.iter()) {
        artifacts::remove_node(records, fqn);
    }
    // A Note whose only attachment was a removed node is an orphan: its
    // Details edge is gone, so the record must go too.
    let detailed: BTreeSet<String> = records
        .iter()
        .filter_map(|r| match r {
            Record::Details { from, .. } => Some(from.clone()),
            _ => None,
        })
        .collect();
    records.retain(|r| !matches!(r, Record::Note { fqn, .. } if !detailed.contains(fqn.as_str())));
}

/// Commit one rm: a single whole-record write-through of `records`, the store's
/// one write. The cascade is in memory only, so any failure before that write
/// leaves the store byte-identical; `save_store` deletes an emptied bucket and
/// the store directory itself once no file is left, so an emptied plan leaves
/// nothing behind.
///
/// The pre-cascade baseline is the project's [`store::load_store`] record set —
/// the same set the cascade loaded from, an absent store reading as empty — and
/// never a raw single-file plan.
///
/// Feedback dies with its target (`feedback-follows-its-target`): before that
/// write, the pre-cascade set is diffed against `records` to derive the removed
/// plan-family FQNs, and every `Feedback` whose `Reviews` edge targets one of
/// them is dropped — with that edge — from each of the five non-plans tier
/// mirrors, rewriting through [`artifacts::write_jsonl_and_reingest`] only a
/// mirror that lost records. The store's own files and the plans-tier companion
/// are skipped: the write-through below owns them. The count removed (store +
/// mirrors) is reported here, the one point all four `rm` arms share.
fn persist_rm(
    apg_root: &Path,
    project: &str,
    records: &[Record],
    durable: bool,
) -> anyhow::Result<()> {
    let store_dir = specs::plan_store_dir(apg_root);
    let companion = specs::plan_jsonl_path(apg_root, project);
    fn plan_family(r: &Record) -> Option<&str> {
        match r {
            Record::PlanPhase { fqn, .. }
            | Record::Task { fqn, .. }
            | Record::PlannedNode { fqn, .. } => Some(fqn.as_str()),
            _ => None,
        }
    }
    fn feedback_fqn(r: &Record) -> Option<&str> {
        match r {
            Record::Feedback { fqn, .. } => Some(fqn.as_str()),
            _ => None,
        }
    }

    // Every caller holds the spec lock and the cascade is in memory only, so
    // the store still holds the pre-cascade records: the exact baseline the
    // write-through below replaces. Derive its removed plan-family FQNs and the
    // feedback the cascade deleted.
    let before = store::load_store(apg_root, project)?;
    let surviving_plan: BTreeSet<&str> = records.iter().filter_map(plan_family).collect();
    let removed: BTreeSet<&str> = before
        .iter()
        .filter_map(plan_family)
        .filter(|fqn| !surviving_plan.contains(fqn))
        .collect();
    let surviving_feedback: BTreeSet<&str> = records.iter().filter_map(feedback_fqn).collect();
    let mut deleted = before
        .iter()
        .filter_map(feedback_fqn)
        .filter(|fqn| !surviving_feedback.contains(fqn))
        .count();

    // Sweep the five non-plans tier mirrors (`project_transient_files` also
    // lists the store's own files and the plans-tier companion): a Feedback
    // whose Reviews target was removed dies with it, together with that edge.
    // Only a mirror that lost records is rewritten, and only through the
    // re-ingest funnel so the branch graph drops them too.
    for mirror in specs::project_transient_files(apg_root, project) {
        if mirror.starts_with(&store_dir) || mirror == companion || !mirror.exists() {
            continue;
        }
        let stored = specs::read_jsonl(&mirror)?;
        let orphaned: BTreeSet<String> = stored
            .iter()
            .filter_map(|r| match r {
                Record::Reviews { from, to } if removed.contains(to.as_str()) => Some(from.clone()),
                _ => None,
            })
            .collect();
        if orphaned.is_empty() {
            continue;
        }
        let lost = stored
            .iter()
            .filter(|r| matches!(r, Record::Feedback { fqn, .. } if orphaned.contains(fqn)))
            .count();
        let kept: Vec<Record> = stored
            .into_iter()
            .filter(|r| match r {
                Record::Feedback { fqn, .. } => !orphaned.contains(fqn),
                Record::Reviews { to, .. } => !removed.contains(to.as_str()),
                _ => true,
            })
            .collect();
        deleted += lost;
        artifacts::write_jsonl_and_reingest_with_durable(
            apg_root, &mirror, project, &kept, durable,
        )?;
    }

    println!("Deleted {deleted} feedback record(s) reviewing removed plan nodes");

    write_through_with_durable(apg_root, project, records, durable)?;
    Ok(())
}

/// Pure decision core of the `phase rm` arm: refuse an absent phase, refuse a
/// phase carrying its stored completion latch (a complete/terminal phase is
/// frozen — the removal is refused on both paths, `--force` included), then
/// refuse while the phase still has any task (naming the tasks and the
/// `--force` escape). BOTH paths cascade the phase plus every incident edge and
/// every Note orphaned by the removal, and delete each Feedback whose `Reviews`
/// target was removed together with that `Reviews` edge ([`cascade_remove`]);
/// the `--force` path also removes the phase's tasks. A phase whose only
/// dependents are Feedback/Note is removable WITHOUT `--force` (the guard counts
/// tasks only). `persist` receives the candidate record set; `records` is
/// replaced only once it returns `Ok`, so a persist error leaves the caller's
/// records unchanged. Pure — no I/O.
pub fn plan_rm_phase_decision(
    project: &str,
    records: &mut Vec<Record>,
    n: u32,
    force: bool,
    persist: impl FnOnce(&[Record]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let phase_fqn = format!("{project}/plan.phase-{n:02}");
    if !records
        .iter()
        .any(|r| matches!(r, Record::PlanPhase { fqn, .. } if fqn == &phase_fqn))
    {
        anyhow::bail!("no phase {n} in plan `{project}` — nothing to remove (`{phase_fqn}`)");
    }
    // A phase carrying its stored completion latch is terminal: the latch's
    // whole point is that the completed phase stays, so no cascade removes it.
    if records.iter().any(|r| {
        matches!(
            r,
            Record::PlanPhase {
                fqn,
                completion: Some(true),
                ..
            } if fqn == &phase_fqn
        )
    }) {
        anyhow::bail!(
            "phase {n} of `{project}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so it may no longer be removed"
        );
    }
    let task_prefix = format!("{phase_fqn}.task-");
    let tasks: Vec<String> = records
        .iter()
        .filter_map(|r| match r {
            Record::Task { fqn, .. } if fqn.starts_with(&task_prefix) => Some(fqn.clone()),
            _ => None,
        })
        .collect();
    if !tasks.is_empty() && !force {
        anyhow::bail!(
            "phase {n} of `{project}` still has dependent tasks: {} — pass --force to cascade the phase and its tasks (plus dependent feedback/notes)",
            tasks.join(", ")
        );
    }
    let mut remove = vec![phase_fqn];
    if force {
        remove.extend(tasks);
    }
    let mut candidate = records.clone();
    cascade_remove(&mut candidate, &remove);
    persist(&candidate)?;
    *records = candidate;
    Ok(())
}

/// Core of the `phase rm` arm: loads the plan and routes it through
/// [`plan_rm_phase_decision`], persisting through [`persist_rm`]. The session's
/// transient write holds `specs.lock` across the critical section, so the core
/// takes no lock of its own.
pub fn plan_rm_phase_at(apg_root: &Path, project: &str, n: u32, force: bool) -> anyhow::Result<()> {
    plan_rm_phase_at_with_durable(apg_root, project, n, force, false)
}

/// Like [`plan_rm_phase_at`], but forwards `durable` to [`persist_rm`] so a
/// durable caller waits behind every earlier pending write's durable step.
pub fn plan_rm_phase_at_with_durable(
    apg_root: &Path,
    project: &str,
    n: u32,
    force: bool,
    durable: bool,
) -> anyhow::Result<()> {
    let mut records = load_plan(apg_root, project)?;
    plan_rm_phase_decision(project, &mut records, n, force, |candidate| {
        persist_rm(apg_root, project, candidate, durable)
    })
}

/// Pure decision core of the `task rm` arm: refuse an absent task, refuse a
/// task whose target phase carries its stored completion latch (a
/// complete/terminal phase is frozen — the guard is per target phase, so a
/// task of a different, unlatched phase still removes), then refuse when the
/// task is `done` or has ANY incident Feedback (naming the status/Feedback and
/// the `--force` escape). The cascade removes the task, its Contains edge, and
/// any Note orphaned by the removal, then deletes each Feedback whose `Reviews`
/// target was the removed task, together with that `Reviews` edge
/// ([`cascade_remove`]); a task that is not done and has no incident Feedback
/// is removable WITHOUT `--force`. `persist` receives the candidate record
/// set; `records` is replaced only once it returns `Ok`, so a persist error
/// leaves the caller's records unchanged. Pure — no I/O.
pub fn plan_rm_task_decision(
    project: &str,
    records: &mut Vec<Record>,
    phase: u32,
    k: u32,
    force: bool,
    persist: impl FnOnce(&[Record]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let fqn = format!("{project}/plan.phase-{phase:02}.task-{k}");
    let Some(status) = records.iter().find_map(|r| match r {
        Record::Task {
            fqn: tf, status, ..
        } if tf == &fqn => Some(status.clone()),
        _ => None,
    }) else {
        anyhow::bail!("no task {k} in phase {phase} of `{project}` — nothing to remove (`{fqn}`)");
    };
    // A task of a terminal (latched) phase is frozen: the phase's completion
    // latch stays meaningful only while its task set does.
    let phase_fqn = format!("{project}/plan.phase-{phase:02}");
    if records.iter().any(|r| {
        matches!(
            r,
            Record::PlanPhase {
                fqn: pf,
                completion: Some(true),
                ..
            } if pf == &phase_fqn
        )
    }) {
        anyhow::bail!(
            "task {k} under phase {phase} of `{project}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so the task may no longer be removed"
        );
    }
    let feedback: Vec<String> = records
        .iter()
        .filter_map(|r| match r {
            Record::Reviews { from, to } if to == &fqn => Some(from.clone()),
            _ => None,
        })
        .collect();
    if !force {
        let mut reasons: Vec<String> = Vec::new();
        if status == "done" {
            reasons.push(format!("it is `{status}`"));
        }
        if !feedback.is_empty() {
            reasons.push(format!("it has incident feedback: {}", feedback.join(", ")));
        }
        if !reasons.is_empty() {
            anyhow::bail!(
                "task `{fqn}` cannot be removed — {}; pass --force to cascade the task and its incident feedback/notes",
                reasons.join("; ")
            );
        }
    }
    let mut candidate = records.clone();
    cascade_remove(&mut candidate, std::slice::from_ref(&fqn));
    persist(&candidate)?;
    *records = candidate;
    Ok(())
}

/// Core of the `task rm` arm: loads the plan and routes it through
/// [`plan_rm_task_decision`], persisting through [`persist_rm`]. The session's
/// transient write holds `specs.lock` across the critical section, so the core
/// takes no lock of its own.
pub fn plan_rm_task_at(
    apg_root: &Path,
    project: &str,
    phase: u32,
    k: u32,
    force: bool,
) -> anyhow::Result<()> {
    plan_rm_task_at_with_durable(apg_root, project, phase, k, force, false)
}

/// Like [`plan_rm_task_at`], but forwards `durable` to [`persist_rm`] so a
/// durable caller waits behind every earlier pending write's durable step.
pub fn plan_rm_task_at_with_durable(
    apg_root: &Path,
    project: &str,
    phase: u32,
    k: u32,
    force: bool,
    durable: bool,
) -> anyhow::Result<()> {
    let mut records = load_plan(apg_root, project)?;
    plan_rm_task_decision(project, &mut records, phase, k, force, |candidate| {
        persist_rm(apg_root, project, candidate, durable)
    })
}

/// Pure decision core of the `planned rm` arm: refuse an absent planned node,
/// refuse while a `creates` task still targets the FQN (naming the creating
/// tasks and the `--force` escape), then cascade the PlannedNode plus its
/// parent Contains edge and every other incident edge, the Feedback reviewing
/// it (with its `Reviews` edge) and any Note orphaned by the removal
/// ([`cascade_remove`]). A planned node with no creating task is removable
/// WITHOUT `--force`. `persist` receives the candidate record set; `records`
/// is replaced only once it returns `Ok`, so a persist error leaves the caller's
/// records unchanged. Pure — no I/O.
///
/// A creating task is recognised by the `{kind}_create` operation edge it
/// carries (SCHEMA.md task edges).
pub fn plan_rm_planned_decision(
    project: &str,
    records: &mut Vec<Record>,
    fqn: &str,
    force: bool,
    persist: impl FnOnce(&[Record]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !records
        .iter()
        .any(|r| matches!(r, Record::PlannedNode { fqn: pf, .. } if pf == fqn))
    {
        anyhow::bail!("no planned node `{fqn}` in plan `{project}` — nothing to remove");
    }
    let mut creators: Vec<String> = records
        .iter()
        .filter_map(|r| match r {
            Record::ModuleCreate { from, to }
            | Record::FileCreate { from, to }
            | Record::StructCreate { from, to }
            | Record::FunctionCreate { from, to }
                if to == fqn =>
            {
                Some(from.clone())
            }
            _ => None,
        })
        .collect();
    creators.sort();
    creators.dedup();
    if !creators.is_empty() && !force {
        anyhow::bail!(
            "planned node `{fqn}` is targeted by a creates task: {} — pass --force to remove the planned node and its parent Contains edge",
            creators.join(", ")
        );
    }
    let mut candidate = records.clone();
    cascade_remove(&mut candidate, &[fqn.to_string()]);
    persist(&candidate)?;
    *records = candidate;
    Ok(())
}

/// Core of the `planned rm` arm: loads the plan and routes it through
/// [`plan_rm_planned_decision`], persisting through [`persist_rm`]. The
/// session's transient write holds `specs.lock` across the critical section,
/// so the core takes no lock of its own.
pub fn plan_rm_planned_at(
    apg_root: &Path,
    project: &str,
    fqn: &str,
    force: bool,
) -> anyhow::Result<()> {
    plan_rm_planned_at_with_durable(apg_root, project, fqn, force, false)
}

/// Like [`plan_rm_planned_at`], but forwards `durable` to [`persist_rm`] so a
/// durable caller waits behind every earlier pending write's durable step.
pub fn plan_rm_planned_at_with_durable(
    apg_root: &Path,
    project: &str,
    fqn: &str,
    force: bool,
    durable: bool,
) -> anyhow::Result<()> {
    let mut records = load_plan(apg_root, project)?;
    plan_rm_planned_decision(project, &mut records, fqn, force, |candidate| {
        persist_rm(apg_root, project, candidate, durable)
    })
}

/// The per-kind operation-edge flags: `--<kind>-<verb> <fqn>` builds the
/// SCHEMA.md `<kind>_<verb>` edge (`--module-create` → `module_create`). A
/// renames/moves flag takes the live source FQN; `--target` supplies its
/// planned destination.
const TASK_OPERATION_FLAGS: [(&str, &str, &str); 20] = [
    ("module-create", "module", "creates"),
    ("module-modify", "module", "modifies"),
    ("module-delete", "module", "deletes"),
    ("module-move", "module", "moves"),
    ("module-rename", "module", "renames"),
    ("file-create", "file", "creates"),
    ("file-modify", "file", "modifies"),
    ("file-delete", "file", "deletes"),
    ("file-move", "file", "moves"),
    ("file-rename", "file", "renames"),
    ("struct-create", "struct", "creates"),
    ("struct-modify", "struct", "modifies"),
    ("struct-delete", "struct", "deletes"),
    ("struct-move", "struct", "moves"),
    ("struct-rename", "struct", "renames"),
    ("function-create", "function", "creates"),
    ("function-modify", "function", "modifies"),
    ("function-delete", "function", "deletes"),
    ("function-move", "function", "moves"),
    ("function-rename", "function", "renames"),
];

/// Read a task's per-kind operation edges from the CLI arguments. Every
/// operation flag contributes one edge; `--target` is the renames/moves
/// destination and is refused without one.
fn parse_task_operations(p: &artifacts::ParsedArgs) -> anyhow::Result<Vec<TaskOperation>> {
    let destination = p.get("target").unwrap_or_default();
    let mut operations = Vec::new();
    for (flag, kind, verb) in TASK_OPERATION_FLAGS {
        for target in p.all(flag) {
            operations.push(TaskOperation {
                kind: kind.to_string(),
                verb: verb.to_string(),
                target,
                new_fqn: if matches!(verb, "renames" | "moves") {
                    destination.clone()
                } else {
                    String::new()
                },
            });
        }
    }
    if !destination.is_empty()
        && !operations
            .iter()
            .any(|op| matches!(op.verb.as_str(), "renames" | "moves"))
    {
        anyhow::bail!(
            "--target <destination-fqn> is only valid for a renames/moves operation edge"
        );
    }
    Ok(operations)
}

/// Whether any operation-edge argument was supplied (so an update replaces the
/// stored edge set rather than leaving it untouched).
fn task_operations_supplied(p: &artifacts::ParsedArgs) -> bool {
    p.has("target") || TASK_OPERATION_FLAGS.iter().any(|(flag, _, _)| p.has(flag))
}

/// `apg plan phase add <project> <n> …` / `apg plan task add <project> <phase>
/// <k> …` / `apg plan planned add <project> <kind> <fqn> …` (R23).
///
/// The plan itself is implicit — born with the worktree, one per branch — so
/// a plan-level add (no kind positional) is a named
/// refusal naming the three sub-entity forms; there is no plan record to
/// create. The wrapper resolves the named project's worktree root through
/// [`super::envelope::project_apg_root`], so the assignment/operation
/// validation universes and the save all live in that project's worktree
/// rather than the cwd checkout's (the session's transient write holds
/// `specs.lock` across the critical section). The sub-entity arms read
/// the project's split store through [`super::store::load_store`], where an
/// empty store is the valid starting point (the first phase creates the plan),
/// and keep every existing refusal.
pub(crate) fn plan_add(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let Some(project) = p.positional.first() else {
        anyhow::bail!("usage: apg plan phase|task|planned add <project> …");
    };
    // The kind positional is required and a missing one is refused before any
    // project or store resolution, so the arm stays correct when called
    // directly (the dispatch refuses the same form first).
    let Some(kind) = p.positional.get(1).map(|s| s.as_str()) else {
        anyhow::bail!(
            "a plan is implicit — born with the worktree, one per branch — so there is no plan record to create. Add a plan entity with `apg plan phase add {project} <n> …`, `apg plan task add {project} <phase> <k> …`, or `apg plan planned add {project} <kind> <fqn> …`"
        );
    };
    let apg_root = super::envelope::project_apg_root(&require_apg_root()?, project)?;
    let mut records = super::store::load_store(&apg_root, project)?;
    let plan_fqn = format!("{project}/plan");
    match kind {
        "planned" => {
            let (Some(node_kind), Some(fqn)) =
                (p.positional.get(2).map(|s| s.as_str()), p.positional.get(3))
            else {
                anyhow::bail!(
                    "usage: apg plan planned add <project> <kind> <fqn> [--name <name>] [--parent <parent-fqn>]"
                );
            };
            plan_add_planned_at(
                &apg_root,
                &mut records,
                node_kind,
                fqn,
                &p.get("name").unwrap_or_default(),
                p.get("parent").as_deref(),
            )?;
            write_through_with_durable(&apg_root, project, &records, durable)?;
            println!("Added planned {node_kind} `{fqn}` to plan {project}");
        }
        "phase" => {
            let Some(n) = p.positional.get(2).and_then(|s| s.parse::<u32>().ok()) else {
                anyhow::bail!(
                    "usage: apg plan phase add <project> <n> --title … [--deliverable …] [--prereq <n>]*"
                );
            };
            let Some(title) = p.get("title") else {
                anyhow::bail!("phase requires --title");
            };
            let prereqs: Vec<u32> = p
                .all("prereq")
                .iter()
                .map(|g| {
                    g.parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("bad phase number `{g}`"))
                })
                .collect::<anyhow::Result<_>>()?;
            plan_add_phase_at(
                &apg_root,
                project,
                &mut records,
                &plan_fqn,
                n,
                &title,
                p.get("deliverable").unwrap_or_default().as_str(),
                &prereqs,
            )?;
            write_through_with_durable(&apg_root, project, &records, durable)?;
            println!("Added phase {n} to plan {project}");
        }
        "task" => {
            let (Some(phase), Some(k)) = (
                p.positional.get(2).and_then(|s| s.parse::<u32>().ok()),
                p.positional.get(3).and_then(|s| s.parse::<u32>().ok()),
            ) else {
                anyhow::bail!(
                    "usage: apg plan task add <project> <phase> <k> --title … --assigned-to <agent-fqn> --implements <component-fqn> [--<kind>-<create|modify|delete|move|rename> <fqn>]… [--target <destination-fqn>]"
                );
            };
            let Some(title) = p.get("title") else {
                anyhow::bail!("task requires --title");
            };
            let assigned = p.all("assigned-to");
            let implements = p.all("implements");
            if implements.len() > 1 {
                anyhow::bail!(
                    "a task implements exactly one Component — pass --implements <component-fqn> once (got {})",
                    implements.len()
                );
            }
            let implements = implements.into_iter().next();
            let operations = parse_task_operations(&p)?;
            plan_add_task_at(
                &apg_root,
                project,
                &mut records,
                phase,
                k,
                &title,
                &assigned,
                implements.as_deref(),
                &operations,
            )?;
            write_through_with_durable(&apg_root, project, &records, durable)?;
            println!("Added task {k} to plan.phase-{phase} of {project}");
        }
        other => anyhow::bail!("unknown plan add kind `{other}` — phase|task|planned"),
    }
    Ok(())
}

/// Pure decision core of the `phase` add arm: refuses an existing
/// phase (no implicit upsert — the strict surface is add/update/rm), then
/// returns the PlanPhase + Contains records and every prereq `Gates` edge —
/// each gated through the same cycle check `apg plan phase update` uses (a
/// self-gate or transitive Gates cycle is rejected before any write) against
/// the existing `records`. Pure — no I/O.
pub fn plan_add_phase_records(
    project: &str,
    records: &[Record],
    plan_fqn: &str,
    n: u32,
    title: &str,
    deliverable: &str,
    prereqs: &[u32],
) -> anyhow::Result<Vec<Record>> {
    let fqn = format!("{project}/plan.phase-{n:02}");
    crate::layers::refuse_if_present(
        records
            .iter()
            .any(|r| matches!(r, Record::PlanPhase { fqn: pf, .. } if pf == &fqn)),
        &fqn,
        &format!("apg plan phase update {project} {n}"),
        &format!("apg plan phase rm {project} {n}"),
    )?;
    let mut recs = vec![Record::PlanPhase {
        fqn: fqn.clone(),
        number: n,
        title: title.to_string(),
        deliverable: deliverable.to_string(),
        status: "pending".to_string(),
        completion: None,
    }];
    recs.push(Record::Contains {
        from: plan_fqn.to_string(),
        to: fqn.clone(),
        properties: NodeProperties::default(),
    });
    for g in prereqs {
        push_gate(&fqn, &format!("{project}/plan.phase-{g:02}"), records)?;
        recs.push(Record::Gates {
            from: fqn.clone(),
            to: format!("{project}/plan.phase-{g:02}"),
        });
    }
    Ok(recs)
}

/// Core of the `phase` add arm: builds the appended records through
/// [`plan_add_phase_records`], gates the phase-add boundary, and extends the
/// records.
#[allow(clippy::too_many_arguments)]
pub fn plan_add_phase_at(
    apg_root: &Path,
    project: &str,
    records: &mut Vec<Record>,
    plan_fqn: &str,
    n: u32,
    title: &str,
    deliverable: &str,
    prereqs: &[u32],
) -> anyhow::Result<()> {
    let recs = plan_add_phase_records(project, records, plan_fqn, n, title, deliverable, prereqs)?;
    // The phase-add boundary — after every existing refusal, so a refusal lands
    // no `phase-<n>.jsonl`.
    artifacts::stamp::gate::require_predecessor(
        apg_root,
        project,
        &artifacts::stamp::gate::predecessor_requirements(
            artifacts::stamp::gate::Stage::PhaseAdd,
            artifacts::stamp::gate::global_delta_touched(apg_root)?,
        ),
    )?;
    records.extend(recs);
    Ok(())
}

/// Pure decision core of the `task` add arm: verifies the target phase exists
/// (a task under a nonexistent `plan.phase-NN` is rejected before any write),
/// refuses a target phase carrying its stored completion latch (a
/// complete/terminal phase takes no new task — the guard is per target phase,
/// so a task under a different, unlatched phase still lands), refuses an
/// existing task (no implicit upsert), validates the task's assignment and its
/// operation edge set over the injected universes, and returns the Task +
/// `assigned-to`/`implements` + per-kind operation records + Contains records
/// to append. Pure — no I/O.
///
/// `universes` = `(agents, components, scanned, planned)`: the branch graph's
/// Agent roster, the solution layer's Component FQNs, and the two task-verb
/// code-reference universes `validate_task_operations` classifies against.
///
/// The Task record stores its title+status alone; the assignment and the
/// operation ride beside it as the SCHEMA.md task edges: exactly one
/// `assigned-to` Agent, exactly one `implements` Component, and one per-kind
/// operation edge per operation — `creates` → `{kind}_create` to the planned
/// destination, `modifies` → `{kind}_modify` to the target, which may be a
/// planned node licensed at verify by an earlier `creates` of the same FQN,
/// `deletes` → `{kind}_delete` to the live target only, `renames`/`moves` →
/// `{kind}_{rename,move}` to the live source plus a `target` edge to the
/// planned destination. An empty operation set is a target-less activity.
#[allow(clippy::too_many_arguments)]
pub fn plan_add_task_records(
    project: &str,
    records: &[Record],
    phase: u32,
    k: u32,
    title: &str,
    assigned: &[String],
    implements: Option<&str>,
    operations: &[TaskOperation],
    universes: (
        BTreeSet<String>,
        BTreeSet<String>,
        BTreeSet<String>,
        BTreeSet<String>,
    ),
) -> anyhow::Result<Vec<Record>> {
    let fqn = format!("{project}/plan.phase-{phase:02}.task-{k}");
    let phase_fqn = format!("{project}/plan.phase-{phase:02}");
    let Some(completion) = records.iter().find_map(|r| match r {
        Record::PlanPhase {
            fqn: pf,
            completion,
            ..
        } if pf == &phase_fqn => Some(*completion),
        _ => None,
    }) else {
        anyhow::bail!(
            "task under phase {phase} of `{project}` — no such phase: `{phase_fqn}` (author the phase first with `apg plan phase add {project} {phase} …`)"
        );
    };
    if completion == Some(true) {
        anyhow::bail!(
            "task under phase {phase} of `{project}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so no task may be added to it"
        );
    }
    crate::layers::refuse_if_present(
        records
            .iter()
            .any(|r| matches!(r, Record::Task { fqn: tf, .. } if tf == &fqn)),
        &fqn,
        &format!("apg plan task update {project} {phase} {k}"),
        &format!("apg plan task rm {project} {phase} {k}"),
    )?;
    let (agents, components, scanned, planned) = universes;
    validate_task_assignment(assigned, implements, &agents, &components)?;
    validate_task_operations(operations, &scanned, &planned)?;
    let mut recs = vec![Record::Task {
        fqn: fqn.clone(),
        title: title.to_string(),
        status: "planned".to_string(),
    }];
    for agent in assigned {
        recs.push(Record::AssignedTo {
            from: fqn.clone(),
            to: agent.clone(),
        });
    }
    if let Some(component) = implements {
        recs.push(Record::Implements {
            from: fqn.clone(),
            to: component.to_string(),
        });
    }
    push_task_operations(&mut recs, &fqn, operations);
    recs.push(Record::Contains {
        from: phase_fqn,
        to: fqn.clone(),
        properties: NodeProperties::default(),
    });
    Ok(recs)
}

/// Core of the `task` add arm: gathers the assignment and task-verb universes,
/// builds the appended records through [`plan_add_task_records`], gates the
/// first task into an otherwise empty phase on the plan-skeleton boundary, and
/// extends the records.
#[allow(clippy::too_many_arguments)]
pub fn plan_add_task_at(
    apg_root: &Path,
    project: &str,
    records: &mut Vec<Record>,
    phase: u32,
    k: u32,
    title: &str,
    assigned: &[String],
    implements: Option<&str>,
    operations: &[TaskOperation],
) -> anyhow::Result<()> {
    let phase_fqn = format!("{project}/plan.phase-{phase:02}");
    let (agents, components) = task_assignment_universes(apg_root)?;
    let (scanned, planned) = task_verb_universes(apg_root, records)?;
    let recs = plan_add_task_records(
        project,
        records,
        phase,
        k,
        title,
        assigned,
        implements,
        operations,
        (agents, components, scanned, planned),
    )?;
    // The plan-skeleton boundary — the first task into an empty phase alone, so
    // a refusal lands no `tasks-<n>.jsonl`.
    let phase_empty = !records.iter().any(|r| match r {
        Record::Task { fqn: tf, .. } => tf
            .strip_prefix(&phase_fqn)
            .is_some_and(|rest| rest.starts_with('.')),
        _ => false,
    });
    if phase_empty {
        artifacts::stamp::gate::require_predecessor(
            apg_root,
            project,
            &artifacts::stamp::gate::predecessor_requirements(
                artifacts::stamp::gate::Stage::FirstTaskAdd,
                artifacts::stamp::gate::global_delta_touched(apg_root)?,
            ),
        )?;
    }
    records.extend(recs);
    Ok(())
}

/// Pure decision core of the `planned` add arm: validates the node kind,
/// refuses a FQN that is **real scanned code** (naming the injected code label,
/// defaulting to `code`) and a FQN the plan already declares (no implicit
/// upsert — the strict surface is add/update/rm), then returns the
/// `Record::PlannedNode` + its parent `Contains` edge records to append (no
/// `Contains` without a parent).
///
/// `universes` = the two task-verb code-reference universes: `scanned` (every
/// real code FQN the last scan produced) and `planned` (the injected
/// planned-node universe — DB `status: planned` nodes); the plan records' own
/// `Record::PlannedNode` FQNs are unioned into `planned` here, matching
/// `task_verb_universes`. A `CodeRefStatus::Real` FQN is refused (a plan never
/// plans existing code); a `CodeRefStatus::Pending` FQN is already declared and
/// is refused too (a planned node is revised by removing and re-declaring it —
/// the grouped surface carries no planned-node update). An absent FQN is
/// `Drift` (a planned node may be declared before anything exists), and an
/// `UnresolvedTarget` at the FQN is never read (`code_universes` reads only the
/// four Implementation labels — an unresolved reference is not code). The label
/// closure is called only on the Real refusal path. Pure — no I/O.
pub fn plan_add_planned_decision(
    records: &[Record],
    node_kind: &str,
    fqn: &str,
    name: &str,
    parent: Option<&str>,
    universes: (BTreeSet<String>, BTreeSet<String>),
    label: impl FnOnce() -> Option<String>,
) -> anyhow::Result<Vec<Record>> {
    if !["module", "file", "struct", "function"].contains(&node_kind) {
        anyhow::bail!("planned node kind must be module/file/struct/function, got `{node_kind}`");
    }
    let (scanned, mut planned) = universes;
    planned.extend(records.iter().filter_map(|r| match r {
        Record::PlannedNode { fqn, .. } => Some(fqn.clone()),
        _ => None,
    }));
    // A plan never plans code that already exists: only a FQN that resolves
    // to REAL scanned code makes the planned placeholder incoherent (the
    // scanner-replace only ever supersedes, never the reverse).
    let status = crate::layers::classify_code_ref(fqn, &scanned, &planned);
    if status == crate::layers::CodeRefStatus::Real {
        let label = label().unwrap_or_else(|| "code".to_string());
        anyhow::bail!(
            "planned node `{fqn}` already resolves to a `{label}` code node — a plan never plans existing code (plan the delta, not the present)"
        );
    }
    // A planned node is revised by removing and re-declaring it: the grouped
    // surface carries no planned-node update, so the re-add refusal names the
    // retirement and the grouped removal.
    if status == crate::layers::CodeRefStatus::Pending {
        let project = plan_project(records);
        anyhow::bail!(
            "planned node `{fqn}` is already declared — updating a planned node is retired (remove it and re-declare it): `apg plan planned rm {project} {fqn}`"
        );
    }
    let mut added = vec![Record::PlannedNode {
        fqn: fqn.to_string(),
        kind: node_kind.to_string(),
        name: name.to_string(),
        parent: parent.unwrap_or_default().to_string(),
    }];
    if let Some(parent) = parent {
        added.push(Record::Contains {
            from: parent.to_string(),
            to: fqn.to_string(),
            properties: NodeProperties::default(),
        });
    }
    Ok(added)
}

/// Core of the `planned` add arm: gathers the two task-verb code-reference
/// universes (`task_verb_universes`) and the Real-path Implementation label
/// (`session_impl_label`), delegates the decision to
/// [`plan_add_planned_decision`], and appends its records.
pub fn plan_add_planned_at(
    apg_root: &Path,
    records: &mut Vec<Record>,
    node_kind: &str,
    fqn: &str,
    name: &str,
    parent: Option<&str>,
) -> anyhow::Result<()> {
    let added = plan_add_planned_decision(
        records,
        node_kind,
        fqn,
        name,
        parent,
        task_verb_universes(apg_root, records)?,
        || session_impl_label(apg_root, fqn).ok().flatten(),
    )?;
    records.extend(added);
    Ok(())
}

/// The **Implementation** label of `fqn` over the live session — the first of
/// `Function`, `Struct`, `File`, `Module` with a node at the FQN, or `None`.
/// Read as one `query` request through the handle-free session, so the refusal
/// label opens no database handle of its own.
fn session_impl_label(apg_root: &Path, fqn: &str) -> anyhow::Result<Option<String>> {
    let request = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({
            "cypher": format!(
                "MATCH (n:Function|Struct|File|Module {{fqn: {}}}) RETURN label(n) AS label",
                artifacts::db::lit(fqn)
            )
        }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    let mut labels = BTreeSet::new();
    for response in crate::session::request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response.error.unwrap_or_else(|| "query failed".to_string())
            );
        }
        for row in response.rows {
            let serde_json::Value::Object(object) = row else {
                anyhow::bail!("session query response row is not an object");
            };
            if let Some(label) = object.get("label").and_then(|v| v.as_str()) {
                labels.insert(label.to_string());
            }
        }
    }
    Ok(["Function", "Struct", "File", "Module"]
        .into_iter()
        .find(|label| labels.contains(*label))
        .map(str::to_string))
}

/// One per-kind operation edge a task carries: `<kind>_<verb>` from the task to
/// `target` — the planned destination of a `creates`, the live-or-planned target
/// of a `modifies` (a planned target requires an earlier `creates` of the same
/// FQN, licensed at verify), the live target of a `deletes`, the live source of
/// a `renames`/`moves` — plus the renames/moves `target` edge destination in
/// `new_fqn`. An empty operation set is a target-less activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskOperation {
    pub kind: String,
    pub verb: String,
    pub target: String,
    pub new_fqn: String,
}

/// Validate a task's assignment: exactly one `assigned-to` Agent (any Agent is
/// assignable to any task — the roster is not partitioned by role), that Agent
/// present in the branch graph's Agent roster (the assigned-to drift universe),
/// and exactly one `implements` Component drawn from the solution layer.
pub(crate) fn validate_task_assignment(
    assigned: &[String],
    implements: Option<&str>,
    agents: &BTreeSet<String>,
    components: &BTreeSet<String>,
) -> anyhow::Result<()> {
    if assigned.len() != 1 {
        anyhow::bail!(
            "a task assigns exactly one Agent (got {}) — pass --assigned-to <agent-fqn> once",
            assigned.len()
        );
    }
    let agent = &assigned[0];
    if agent.is_empty() {
        anyhow::bail!("assigned-to requires an Agent FQN (`agent.<file-stem>`)");
    }
    if !agents.contains(agent) {
        anyhow::bail!(
            "assigned Agent `{agent}` is drift — it is absent from the branch graph's Agent roster (route the task to the agent-builder)"
        );
    }
    let Some(component) = implements.filter(|c| !c.is_empty()) else {
        anyhow::bail!(
            "a task implements exactly one Component — pass --implements <component-fqn>"
        );
    };
    if !components.contains(component) {
        anyhow::bail!("implements target `{component}` is not a Component of the solution layer");
    }
    Ok(())
}

/// The Task→Implementation verbs (SPEC §5): how a task's operation edge
/// touches the Implementation tier. Further verbs may reveal themselves
/// through dogfooding.
const TASK_VERBS: [&str; 5] = ["creates", "modifies", "deletes", "renames", "moves"];

/// Validate a task's per-kind operation edge set against the two code-reference
/// universes: `scanned` = every real code FQN in the live graph, `planned` = the
/// planned-node universe (a `status: planned` DB node or a
/// `Record::PlannedNode` in `.trans/plans`). An empty set is a valid target-less
/// activity. Each operation's rules:
///
/// - `creates` — the target must NOT resolve in the scanned graph (it may be a
///   planned node or still absent); creating over existing real code is refused.
/// - `modifies` — the target must resolve in the scanned graph, or be a planned
///   node (a planned-target `modifies` is licensed at verify by an earlier
///   `creates`); an absent FQN is refused.
/// - `deletes` — the target must resolve in the scanned graph as real code; an
///   absent or still-planned FQN is refused.
/// - `renames` / `moves` — the source must resolve in the scanned graph and the
///   destination FQN must not collide with existing real code.
///
/// An operation edge with an empty target is refused (a target-less edge is not
/// a valid operation). Pure — no I/O; the caller supplies both universes.
pub(crate) fn validate_task_operations(
    operations: &[TaskOperation],
    scanned: &BTreeSet<String>,
    planned: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for op in operations {
        if !["module", "file", "struct", "function"].contains(&op.kind.as_str()) {
            anyhow::bail!(
                "invalid operation kind `{}` — one of module/file/struct/function",
                op.kind
            );
        }
        if !TASK_VERBS.contains(&op.verb.as_str()) {
            anyhow::bail!(
                "invalid task verb `{}` — one of creates/modifies/deletes/renames/moves",
                op.verb
            );
        }
        if op.target.is_empty() {
            anyhow::bail!(
                "{} {} operation edge requires a target FQN",
                op.kind,
                op.verb
            );
        }
        if !seen.insert((op.kind.as_str(), op.verb.as_str())) {
            anyhow::bail!(
                "duplicate {} {} operation edge — a task carries at most one per kind and verb",
                op.kind,
                op.verb
            );
        }
        if !op.new_fqn.is_empty() && !matches!(op.verb.as_str(), "renames" | "moves") {
            anyhow::bail!(
                "--target <destination-fqn> is only valid for renames/moves tasks (got `{}`)",
                op.verb
            );
        }
        let status = crate::layers::classify_code_ref(&op.target, scanned, planned);
        match op.verb.as_str() {
            "creates" => {
                if status == crate::layers::CodeRefStatus::Real {
                    anyhow::bail!(
                        "creates target `{}` already resolves to scanned code — a creates builds a planned node; plan the delta, not the present",
                        op.target
                    );
                }
            }
            "modifies" => match status {
                crate::layers::CodeRefStatus::Real | crate::layers::CodeRefStatus::Pending => {}
                crate::layers::CodeRefStatus::Drift => anyhow::bail!(
                    "{} target `{}` does not resolve in the scanned graph — {} changes existing code (a creates would plan it)",
                    op.verb,
                    op.target,
                    op.verb
                ),
            },
            "deletes" => match status {
                crate::layers::CodeRefStatus::Real => {}
                crate::layers::CodeRefStatus::Pending => anyhow::bail!(
                    "{} target `{}` is a planned node, not scanned code — only a creates builds a planned node",
                    op.verb,
                    op.target
                ),
                crate::layers::CodeRefStatus::Drift => anyhow::bail!(
                    "{} target `{}` does not resolve in the scanned graph — {} changes existing code (a creates would plan it)",
                    op.verb,
                    op.target,
                    op.verb
                ),
            },
            "renames" | "moves" => {
                if op.new_fqn.is_empty() {
                    anyhow::bail!(
                        "{} {} operation edge requires --target <destination-fqn>",
                        op.kind,
                        op.verb
                    );
                }
                if status != crate::layers::CodeRefStatus::Real {
                    anyhow::bail!(
                        "{} source `{}` does not resolve in the scanned graph — {} changes an existing FQN",
                        op.verb,
                        op.target,
                        op.verb
                    );
                }
                if crate::layers::classify_code_ref(&op.new_fqn, scanned, planned)
                    == crate::layers::CodeRefStatus::Real
                {
                    anyhow::bail!(
                        "{} target `{}` already resolves to scanned code — the new FQN must not collide with existing code",
                        op.verb,
                        op.new_fqn
                    );
                }
            }
            _ => unreachable!("validated against TASK_VERBS"),
        }
    }
    Ok(())
}

/// The SCHEMA.md per-kind operation edge record for `op`, sourced at `from`;
/// `None` when the kind/verb pair is not a declared task edge.
fn task_operation_record(from: &str, op: &TaskOperation) -> Option<Record> {
    use Record::*;
    let (from, to) = (from.to_string(), op.target.clone());
    Some(match (op.kind.as_str(), op.verb.as_str()) {
        ("module", "creates") => ModuleCreate { from, to },
        ("module", "modifies") => ModuleModify { from, to },
        ("module", "deletes") => ModuleDelete { from, to },
        ("module", "moves") => ModuleMove { from, to },
        ("module", "renames") => ModuleRename { from, to },
        ("file", "creates") => FileCreate { from, to },
        ("file", "modifies") => FileModify { from, to },
        ("file", "deletes") => FileDelete { from, to },
        ("file", "moves") => FileMove { from, to },
        ("file", "renames") => FileRename { from, to },
        ("struct", "creates") => StructCreate { from, to },
        ("struct", "modifies") => StructModify { from, to },
        ("struct", "deletes") => StructDelete { from, to },
        ("struct", "moves") => StructMove { from, to },
        ("struct", "renames") => StructRename { from, to },
        ("function", "creates") => FunctionCreate { from, to },
        ("function", "modifies") => FunctionModify { from, to },
        ("function", "deletes") => FunctionDelete { from, to },
        ("function", "moves") => FunctionMove { from, to },
        ("function", "renames") => FunctionRename { from, to },
        _ => return None,
    })
}

/// A task operation record as `(kind, verb, from, to)`; `None` for every other
/// record (the `target` destination edge included).
fn task_operation_of(r: &Record) -> Option<(&'static str, &'static str, &str, &str)> {
    use Record::*;
    Some(match r {
        ModuleCreate { from, to } => ("module", "creates", from, to),
        ModuleModify { from, to } => ("module", "modifies", from, to),
        ModuleDelete { from, to } => ("module", "deletes", from, to),
        ModuleMove { from, to } => ("module", "moves", from, to),
        ModuleRename { from, to } => ("module", "renames", from, to),
        FileCreate { from, to } => ("file", "creates", from, to),
        FileModify { from, to } => ("file", "modifies", from, to),
        FileDelete { from, to } => ("file", "deletes", from, to),
        FileMove { from, to } => ("file", "moves", from, to),
        FileRename { from, to } => ("file", "renames", from, to),
        StructCreate { from, to } => ("struct", "creates", from, to),
        StructModify { from, to } => ("struct", "modifies", from, to),
        StructDelete { from, to } => ("struct", "deletes", from, to),
        StructMove { from, to } => ("struct", "moves", from, to),
        StructRename { from, to } => ("struct", "renames", from, to),
        FunctionCreate { from, to } => ("function", "creates", from, to),
        FunctionModify { from, to } => ("function", "modifies", from, to),
        FunctionDelete { from, to } => ("function", "deletes", from, to),
        FunctionMove { from, to } => ("function", "moves", from, to),
        FunctionRename { from, to } => ("function", "renames", from, to),
        _ => return None,
    })
}

/// Append a task's operation edge records — plus one `target` destination edge
/// per distinct renames/moves destination — to `records`.
fn push_task_operations(records: &mut Vec<Record>, fqn: &str, operations: &[TaskOperation]) {
    let mut destinations: BTreeSet<&str> = BTreeSet::new();
    for op in operations {
        if let Some(rec) = task_operation_record(fqn, op) {
            records.push(rec);
        }
        if matches!(op.verb.as_str(), "renames" | "moves") && destinations.insert(&op.new_fqn) {
            records.push(Record::Target {
                from: fqn.to_string(),
                to: op.new_fqn.clone(),
            });
        }
    }
}

/// Read a task's stored operation edge set back into [`TaskOperation`]s; the
/// task's `target` destination edge fills a renames/moves `new_fqn`.
fn task_operations_from_records(records: &[Record], fqn: &str) -> Vec<TaskOperation> {
    let destination = records
        .iter()
        .find_map(|r| match r {
            Record::Target { from, to } if from == fqn => Some(to.clone()),
            _ => None,
        })
        .unwrap_or_default();
    records
        .iter()
        .filter_map(|r| {
            let (kind, verb, from, to) = task_operation_of(r)?;
            (from == fqn).then(|| TaskOperation {
                kind: kind.to_string(),
                verb: verb.to_string(),
                target: to.to_string(),
                new_fqn: if matches!(verb, "renames" | "moves") {
                    destination.clone()
                } else {
                    String::new()
                },
            })
        })
        .collect()
}

/// The two assignment universes: `agents` = the branch graph's Agent roster
/// (`agent.<file-stem>` nodes; a missing DB is an empty roster, so every
/// assignment is drift), `components` = the solution layer's Component FQNs.
fn task_assignment_universes(
    apg_root: &Path,
) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
    let mut agents = BTreeSet::new();
    if apg_root.join(specs::TRANS).join("db.lbug").exists() {
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({
                "cypher": "MATCH (n:Agent) RETURN n.fqn AS fqn"
            }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        for response in crate::session::request(apg_root, &request)? {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response.error.unwrap_or_else(|| "query failed".to_string())
                );
            }
            for row in response.rows {
                let serde_json::Value::Object(object) = row else {
                    anyhow::bail!("session query response row is not an object");
                };
                if let Some(fqn) = object.get("fqn").and_then(|v| v.as_str())
                    && !fqn.is_empty()
                {
                    agents.insert(fqn.to_string());
                }
            }
        }
    }
    let components = crate::layers::read_existing_nodes(apg_root)?
        .into_iter()
        .filter(|n| n.layer == "solution" && n.node_type == "component")
        .map(|n| crate::layers::fqn(crate::layers::Layer::Solution, &n.node_type, &n.name))
        .collect();
    Ok((agents, components))
}

/// The two universes `validate_task_operations` classifies a task's target
/// against: `scanned` = every real code FQN the last scan produced (a missing DB
/// counts as no scanned graph — every target is absent), `planned` = the
/// planned-node universe: the DB's `status: planned` Implementation nodes
/// UNION the `Record::PlannedNode` FQNs declared in the plan records
/// themselves (a planned node just authored in `.trans/plans` is a planned
/// target even before its re-ingest).
fn task_verb_universes(
    apg_root: &Path,
    records: &[Record],
) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
    let (scanned, mut planned) = if apg_root.join(specs::TRANS).join("db.lbug").exists() {
        artifacts::code_universes(apg_root)?
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };
    planned.extend(records.iter().filter_map(|r| match r {
        Record::PlannedNode { fqn, .. } => Some(fqn.clone()),
        _ => None,
    }));
    Ok((scanned, planned))
}

// `apg plan link` is retired: its `Gates` set-semantics live in
// `plan_update_phase_at` (`apg plan phase update <project> <n> --prereq …`),
// which reuses `link_phase_edges`.

/// Set semantics for a phase's `Gates` edges: replaces the phase's own outgoing
/// gates once, then adds every target. The removal is scoped to outgoing edges
/// only (never incident — an incoming Gates from a later phase on an earlier
/// one would be severed) and hoisted out of the loop (in-loop removal would drop
/// every edge added by an earlier iteration, keeping only the last). `prereqs`
/// are the gated phase numbers.
pub(crate) fn link_phase_edges(
    phase_fqn: &str,
    prereqs: &[String],
    records: &mut Vec<Record>,
) -> anyhow::Result<()> {
    let project = phase_fqn
        .split('/')
        .next()
        .ok_or_else(|| anyhow::anyhow!("bad phase fqn `{phase_fqn}`"))?;
    records.retain(|r| !matches!(r, Record::Gates { from, .. } if from.as_str() == phase_fqn));
    for g in prereqs {
        let g = g
            .parse::<u32>()
            .map_err(|_| anyhow::anyhow!("bad phase number `{g}`"))?;
        let target = format!("{project}/plan.phase-{g:02}");
        push_gate(phase_fqn, &target, records)?;
        records.push(Record::Gates {
            from: phase_fqn.to_string(),
            to: target,
        });
    }
    Ok(())
}

/// Validates one `Gates` edge `from → to` against the plan's current records:
/// rejects a self-gate and any transitive Gates cycle (the same
/// `cycle_closing_path` machinery `apg spec add phase` / `apg plan phase
/// update` use) before the edge is ever accumulated into the records — so the
/// JSONL/DB write-through never runs on a cycle. `records` must already have
/// the phase's stale outgoing gates removed (the phase add/update callers do
/// this).
pub(crate) fn push_gate(from: &str, to: &str, records: &[Record]) -> anyhow::Result<()> {
    let project = from
        .split('/')
        .next()
        .ok_or_else(|| anyhow::anyhow!("bad phase fqn `{from}`"))?;
    if let Some(path) = artifacts::cycle_closing_path(records, from, to, |r| match r {
        Record::Gates { from, to } => Some((from.as_str(), to.as_str())),
        _ => None,
    }) {
        let short: Vec<String> = path
            .iter()
            .map(|f| {
                f.strip_prefix(&format!("{project}/plan.phase-"))
                    .unwrap_or(f)
                    .to_string()
            })
            .collect();
        let to_short = to
            .strip_prefix(&format!("{project}/plan.phase-"))
            .unwrap_or(to)
            .to_string();
        anyhow::bail!(
            "adding gate {} → {} would create a cycle: {}",
            from.strip_prefix(&format!("{project}/plan.phase-"))
                .unwrap_or(from),
            to_short,
            short.join(" → ")
        );
    }
    Ok(())
}
