//! The `apg plan` status surface: the assertion/milestone commands
//! (`done`/`note`/`complete`) over the transient plan JSONL.

use std::path::Path;

use crate::artifacts::{self, parse_args};
use crate::schema::Record;

use super::{load_plan, project_apg_root, require_apg_root, write_through};

/// A deterministic content revision of the named phase's record state: its
/// `number`/`title`/`deliverable`/`status`, its `Satisfies`/`Gates` targets,
/// and each task's `title`, its `assigned-to`/`implements` names and its
/// plan-encoded operation edges (a renames/moves `target` destination
/// included). A task's `status` is deliberately NOT covered: it lives in
/// `progress.jsonl`, so a status transition moves no review hash while a
/// definition, edge or phase edit still does. Every field is length-prefixed
/// into a canonical stream and every set (edges, tasks, operations) is sorted,
/// so record/storage order never affects the result and an unrelated sibling
/// phase leaves this revision unchanged. Pure — no filesystem, database, git or
/// process — and stable across processes: it reuses the dependency-free 128-bit
/// FNV-1a [`crate::cache::digest_str`] rather than `DefaultHasher`, whose
/// algorithm is not guaranteed stable. The writer records it and the verify gate
/// recomputes it identically.
pub fn phase_review_revision(records: &[Record], phase_number: u32) -> String {
    // Length-prefix each field so a value containing the separator cannot
    // collide with a neighbouring field's bytes.
    let push = |buf: &mut String, field: &str| {
        buf.push_str(&field.len().to_string());
        buf.push(':');
        buf.push_str(field);
        buf.push('\n');
    };

    let phase_fqn = records.iter().find_map(|r| match r {
        Record::PlanPhase { fqn, number, .. } if *number == phase_number => Some(fqn.as_str()),
        _ => None,
    });

    let mut buf = String::new();
    push(&mut buf, "phase");
    push(&mut buf, &phase_number.to_string());
    let Some(phase_fqn) = phase_fqn else {
        // An absent phase still has a stable revision of its (empty) state.
        return crate::cache::digest_str(&buf);
    };
    push(&mut buf, phase_fqn);

    if let Some(Record::PlanPhase {
        number,
        title,
        deliverable,
        status,
        ..
    }) = records
        .iter()
        .find(|r| matches!(r, Record::PlanPhase { fqn, .. } if fqn.as_str() == phase_fqn))
    {
        push(&mut buf, &number.to_string());
        push(&mut buf, title);
        push(&mut buf, deliverable);
        push(&mut buf, status);
    }

    let mut satisfies: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Satisfies { from, to } if from.as_str() == phase_fqn => Some(to.as_str()),
            _ => None,
        })
        .collect();
    satisfies.sort_unstable();
    for to in satisfies {
        push(&mut buf, "satisfies");
        push(&mut buf, to);
    }

    let mut gates: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Gates { from, to } if from.as_str() == phase_fqn => Some(to.as_str()),
            _ => None,
        })
        .collect();
    gates.sort_unstable();
    for to in gates {
        push(&mut buf, "gates");
        push(&mut buf, to);
    }

    let mut tasks: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Contains { from, to, .. } if from.as_str() == phase_fqn => Some(to.as_str()),
            _ => None,
        })
        .filter(|t| {
            records
                .iter()
                .any(|r| matches!(r, Record::Task { fqn, .. } if fqn.as_str() == *t))
        })
        .collect();
    tasks.sort_unstable();

    // A task's operation edge as one canonical row; a `target` destination edge
    // is the same operation surface, so it joins the sorted set.
    let op_row = |r: &Record, task: &str| -> Option<String> {
        use Record::*;
        let (kind, verb, from, to): (&str, &str, &str, &str) = match r {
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
            Target { from, to } => ("", "target", from, to),
            AssignedTo { from, to } => ("", "assigned-to", from, to),
            Implements { from, to } => ("", "implements", from, to),
            _ => return None,
        };
        (from == task).then(|| format!("{kind}\t{verb}\t{to}"))
    };

    for task in tasks {
        push(&mut buf, "task");
        push(&mut buf, task);
        if let Some(Record::Task { title, .. }) = records
            .iter()
            .find(|r| matches!(r, Record::Task { fqn, .. } if fqn.as_str() == task))
        {
            push(&mut buf, title);
        }
        let mut ops: Vec<String> = records.iter().filter_map(|r| op_row(r, task)).collect();
        ops.sort_unstable();
        for op in ops {
            push(&mut buf, &op);
        }
    }

    crate::cache::digest_str(&buf)
}

/// Whether a task may move from status `from` to status `to` — the four-value
/// task-status matrix: `planned` may begin (`started`) or be abandoned
/// (`cancelled`), `started` may finish (`done`) or be abandoned (`cancelled`),
/// and every other move is refused, `done` and `cancelled` being terminal. Pure
/// — no filesystem, database, git or process — so the status write cores share
/// one definition of the legal transitions.
pub fn task_status_transition_allowed(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("planned", "started")
            | ("planned", "cancelled")
            | ("started", "done")
            | ("started", "cancelled")
    )
}

/// `apg plan done <project> <task-fqn>` — the implementer's
/// assertion. Marks a task done with NO promotion and NO code-graph
/// verification: the plan's planned nodes stay declared until the
/// apply act (PlanCompletion-SPEC.md), whose coherence gate verifies every
/// planned node is realized against the merged graph before applying.
pub(crate) fn plan_done(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(task_fqn)) = (p.positional.first(), p.positional.get(1)) else {
        anyhow::bail!("usage: apg plan done <project> <task-fqn>");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    plan_done_at(&apg_root, project, task_fqn)
}

/// Core of `plan_done`: flips a task's status from `started` to `done` in the
/// transient plan JSONL (assertion only — no promotion, no graph verification).
/// The move is admitted by [`task_status_transition_allowed`], so a task that
/// was never started is refused rather than silently marked done.
pub fn plan_done_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let mut found = false;
    for r in &mut records {
        match r {
            Record::Task { fqn, status, .. } if fqn == task_fqn => {
                if !task_status_transition_allowed(status, "done") {
                    anyhow::bail!(
                        "task `{task_fqn}` is `{status}` — only a `started` task may be done"
                    );
                }
                *status = "done".to_string();
                found = true;
            }
            _ => {}
        }
    }
    if !found {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    }
    write_through(apg_root, project, &records)?;
    println!("Task done (assertion): {task_fqn}");
    Ok(())
}

/// `apg plan start <project> <task-fqn>` — marks a task started. The status
/// write goes through [`plan_start_at`], which admits it from `planned` only.
pub(crate) fn plan_start(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(task_fqn)) = (p.positional.first(), p.positional.get(1)) else {
        anyhow::bail!("usage: apg plan start <project> <task-fqn>");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    plan_start_at(&apg_root, project, task_fqn)
}

/// Core of `plan_start`: flips a task's status to `started` in the transient
/// plan JSONL, but only from `planned` — the move is admitted by
/// [`task_status_transition_allowed`], so every other move is refused rather
/// than silently overwritten.
pub fn plan_start_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let mut found = false;
    for r in &mut records {
        match r {
            Record::Task { fqn, status, .. } if fqn == task_fqn => {
                if !task_status_transition_allowed(status, "started") {
                    anyhow::bail!(
                        "task `{task_fqn}` is `{status}` — only a `planned` task may start"
                    );
                }
                *status = "started".to_string();
                found = true;
            }
            _ => {}
        }
    }
    if !found {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    }
    write_through(apg_root, project, &records)?;
    println!("Task started: {task_fqn}");
    Ok(())
}

/// `apg plan cancel <project> <task-fqn>` — abandons a task. The status write
/// goes through [`plan_cancel_at`], which admits it from `planned` or
/// `started` only.
pub(crate) fn plan_cancel(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(task_fqn)) = (p.positional.first(), p.positional.get(1)) else {
        anyhow::bail!("usage: apg plan cancel <project> <task-fqn>");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    plan_cancel_at(&apg_root, project, task_fqn)
}

/// Core of `plan_cancel`: flips a task's status to `cancelled` in the transient
/// plan JSONL, but only from `planned` or `started` — the move is admitted by
/// [`task_status_transition_allowed`], so a `done` or already-`cancelled` task
/// is refused rather than silently overwritten.
pub fn plan_cancel_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let mut found = false;
    for r in &mut records {
        match r {
            Record::Task { fqn, status, .. } if fqn == task_fqn => {
                if !task_status_transition_allowed(status, "cancelled") {
                    anyhow::bail!(
                        "task `{task_fqn}` is `{status}` — only a `planned` or `started` task may be cancelled"
                    );
                }
                *status = "cancelled".to_string();
                found = true;
            }
            _ => {}
        }
    }
    if !found {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    }
    write_through(apg_root, project, &records)?;
    println!("Task cancelled: {task_fqn}");
    Ok(())
}

/// `apg plan note <project> <task-fqn> --body …` — refused: a task note has no
/// store home under the split plan store (see [`plan_note_at`]).
pub(crate) fn plan_note(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(task_fqn)) = (p.positional.first(), p.positional.get(1)) else {
        anyhow::bail!("usage: apg plan note <project> <task-fqn> --body …");
    };
    let Some(body) = p.get("body") else {
        anyhow::bail!("plan note requires --body");
    };
    let kind = p.get("kind").unwrap_or_else(|| "note".to_string());
    if kind != "note" {
        anyhow::bail!(
            "plan note kind must be `note` (task notes are implementation annotations) — got `{kind}`"
        );
    }
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    plan_note_at(&apg_root, project, task_fqn, &body, &kind)
}

/// Core of `plan_note`: always refuses. The split plan store holds no note
/// file — `bucket_records` drops `Note`/`Details` and `save_store` never
/// writes them — so persisting a note would report success while discarding
/// it. A deviation or decision belongs in the implementing agent's report to
/// the coordinator, never the plan. The refusal fires before the store is
/// resolved or locked, like every other guarded `apg plan` arm.
pub fn plan_note_at(
    _apg_root: &Path,
    project: &str,
    task_fqn: &str,
    _body: &str,
    _kind: &str,
) -> anyhow::Result<()> {
    anyhow::bail!(
        "plan note refused — a plan note has no store home: the split plan store holds no note file, so a note on `{project}` `{task_fqn}` is never persisted. Record the deviation or decision in the agent's report to the coordinator instead"
    )
}

/// `apg plan complete <project> <phase-n>` — a milestone only.
/// Requires every phase task `done` and no unresolved feedback on the phase or
/// its tasks; then marks the phase complete. NO `Implements` materialization
/// and NO plan retirement: the plan survives until the apply act
/// (PlanCompletion-SPEC.md), which materializes all delivery records in one act
/// (coherence gate → merge → rebuild). Non-code deliverables are recorded
/// consciously at apply time.
pub(crate) fn plan_complete(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(phase)) = (
        p.positional.first(),
        p.positional.get(1).and_then(|s| s.parse::<u32>().ok()),
    ) else {
        anyhow::bail!("usage: apg plan complete <project> <phase-n>");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    plan_complete_at(&apg_root, project, phase)
}

/// Core of `plan_complete` — milestone only. The gate (all tasks done + no
/// unresolved feedback) is enforced; then the phase's durable `status` flips
/// `pending → done` in the plan JSONL (the milestone record — distinguishable
/// from an uncompleted phase whose tasks are all done and feedback resolved).
/// NO `Implements` materialization and NO plan retirement.
pub fn plan_complete_at(apg_root: &Path, project: &str, phase: u32) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let phase_fqn = format!("{project}/plan.phase-{phase:02}");

    let tasks: Vec<String> = records
        .iter()
        .filter_map(|e| match e {
            Record::Contains { from, to, .. } if from == &phase_fqn => Some(to.clone()),
            _ => None,
        })
        .filter(|t| {
            records
                .iter()
                .any(|r| matches!(r, Record::Task { fqn, .. } if fqn == t))
        })
        .collect();

    let mut not_done = Vec::new();
    for t in &tasks {
        let status = records
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn == t => Some(status.clone()),
                _ => None,
            })
            .unwrap_or_default();
        if status != "done" {
            not_done.push(t.clone());
        }
    }
    if !not_done.is_empty() {
        anyhow::bail!(
            "phase {phase} is not complete: tasks not done: {} — every task must be `done` first",
            not_done.join(", ")
        );
    }

    // R27: no unresolved Feedback may review the phase or its tasks.
    let targets = std::iter::once(&phase_fqn).chain(tasks.iter());
    let unresolved: Vec<String> = records
        .iter()
        .filter_map(|e| match e {
            Record::Reviews { from, to } if targets.clone().any(|t| t == to) => Some(from.clone()),
            _ => None,
        })
        .filter(|f| {
            records.iter().any(|r| {
                matches!(r, Record::Feedback { fqn, status, .. } if fqn == f && status != "resolved")
            })
        })
        .collect();
    if !unresolved.is_empty() {
        anyhow::bail!(
            "phase {phase} has unresolved review feedback: {} — resolve every `Feedback` before completing (R27)",
            unresolved.join(", ")
        );
    }

    // Milestone-only: the phase's built code and Satisfies targets are not
    // materialized here. The plan (with the phase now complete) survives until
    // the apply act. The durable milestone IS recorded: the phase's `status`
    // flips to `done`.
    let mut marked = false;
    for r in &mut records {
        if let Record::PlanPhase {
            fqn: _,
            status,
            number: n,
            ..
        } = r
            && *n == phase
        {
            *status = "done".to_string();
            marked = true;
        }
    }
    debug_assert!(marked, "phase {phase} missing from plan `{project}`");
    write_through(apg_root, project, &records)?;
    println!("Completed phase {phase} of plan {project} (milestone — plan survives until apply)");
    Ok(())
}

/// `apg plan review <project> <phase-n>` — record a green review of the named
/// phase at its current content revision (see [`plan_review_at`]). The wrapper
/// prints the project, phase, green status and the recorded revision so the
/// caller carries it into the verify gate.
pub(crate) fn plan_review(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(phase)) = (
        p.positional.first(),
        p.positional.get(1).and_then(|s| s.parse::<u32>().ok()),
    ) else {
        anyhow::bail!("usage: apg plan review <project> <phase-n>");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    let revision = plan_review_at(&apg_root, project, phase)?;
    println!(
        "Recorded green review of phase {phase} of plan {project} (reviewed revision {revision})"
    );
    Ok(())
}

/// Core of `apg plan review`: records a green review of the named phase and the
/// exact content revision it reviewed. The revision comes from the pure
/// [`phase_review_revision`] helper — the same derivation the verify gate
/// recomputes — so a later change to the phase (title, deliverable, status,
/// Satisfies/Gates, or a task) makes the recorded revision stale and verify
/// refuses it. Returns the recorded revision for the CLI wrapper to print.
pub fn plan_review_at(apg_root: &Path, project: &str, phase: u32) -> anyhow::Result<String> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let revision = phase_review_revision(&records, phase);
    let mut marked = false;
    for r in &mut records {
        if let Record::PlanPhase {
            number: n,
            review_status,
            reviewed_revision,
            ..
        } = r
            && *n == phase
        {
            *review_status = Some("green".to_string());
            *reviewed_revision = Some(revision.clone());
            marked = true;
        }
    }
    if !marked {
        anyhow::bail!("phase {phase} not found in plan `{project}`");
    }
    write_through(apg_root, project, &records)?;
    Ok(revision)
}
