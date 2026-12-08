//! The `apg plan` status surface: the assertion/milestone commands
//! (`done`/`undone`/`note`/`complete`) over the transient plan JSONL.

use std::path::Path;

use crate::artifacts::{self, parse_args};
use crate::layers::NodeProperties;
use crate::schema::Record;

use super::{load_plan, require_apg_root, write_through};

/// A deterministic content revision of the named phase's record state: its
/// `number`/`title`/`deliverable`/`status`, its `Satisfies`/`Gates` targets,
/// and its tasks' `title`/`status` plus their plan-encoded operation edges (a
/// renames/moves `target` destination included). Every field is length-prefixed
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
            _ => return None,
        };
        (from == task).then(|| format!("{kind}\t{verb}\t{to}"))
    };

    for task in tasks {
        push(&mut buf, "task");
        push(&mut buf, task);
        if let Some(Record::Task { title, status, .. }) = records
            .iter()
            .find(|r| matches!(r, Record::Task { fqn, .. } if fqn.as_str() == task))
        {
            push(&mut buf, title);
            push(&mut buf, status);
        }
        let mut ops: Vec<String> = records.iter().filter_map(|r| op_row(r, task)).collect();
        ops.sort_unstable();
        for op in ops {
            push(&mut buf, &op);
        }
    }

    crate::cache::digest_str(&buf)
}

/// `apg plan done <project> <task-fqn>` — the implementer's
/// assertion. Marks a task done with NO promotion and NO code-graph
/// verification: the plan's planned nodes stay declared until the
/// apply act (PlanCompletion-SPEC.md), whose coherence gate verifies every
/// planned node is realized against the merged graph before applying.
/// `apg plan undone` remains the reversal.
pub(crate) fn plan_done(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(task_fqn)) = (p.positional.first(), p.positional.get(1)) else {
        anyhow::bail!("usage: apg plan done <project> <task-fqn>");
    };
    let apg_root = require_apg_root()?;
    plan_done_at(&apg_root, project, task_fqn)
}

/// Core of `plan_done`: flips a task's status to `done` in the transient plan
/// JSONL (assertion only — no promotion, no graph verification).
pub fn plan_done_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let mut found = false;
    for r in &mut records {
        match r {
            Record::Task { fqn, status, .. } if fqn == task_fqn => {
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

/// `apg plan undone <project> <task-fqn>` — a checklist correction; does not
/// recreate retired planned nodes (the code is already in the present).
pub(crate) fn plan_undone(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let (Some(project), Some(task_fqn)) = (p.positional.first(), p.positional.get(1)) else {
        anyhow::bail!("usage: apg plan undone <project> <task-fqn>");
    };
    let apg_root = require_apg_root()?;
    plan_undone_at(&apg_root, project, task_fqn)
}

/// Core of `plan_undone`: flips a task's status back to `pending`.
pub fn plan_undone_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    let mut found = false;
    for r in &mut records {
        match r {
            Record::Task { fqn, status, .. } if fqn == task_fqn => {
                *status = "pending".to_string();
                found = true;
            }
            _ => {}
        }
    }
    if !found {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    }
    write_through(apg_root, project, &records)?;
    println!("Task undone: {task_fqn}");
    Ok(())
}

/// `apg plan note <project> <task-fqn> --body … [--kind …]` — an
/// implementer attaches a note to a task for a concern or deviation that arose
/// during execution (PlanExecution-SPEC.md). `Task` is an allowable `Details`
/// target. The note serializes into the transient plan JSONL (branch-local,
/// survives until apply), not the durable spec JSONL — task notes are
/// execution context, surfaced to the human at the apply gate.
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
    let apg_root = require_apg_root()?;
    plan_note_at(&apg_root, project, task_fqn, &body, &kind)
}

/// Core of `plan_note`: appends a `Note` + `Details` edge to the transient plan
/// JSONL (branch-local). A task note documents a concern/deivation during
/// implementation; it survives with the plan until apply.
pub fn plan_note_at(
    apg_root: &Path,
    project: &str,
    task_fqn: &str,
    body: &str,
    kind: &str,
) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    if !records
        .iter()
        .any(|r| matches!(r, Record::Task { fqn, .. } if fqn == task_fqn))
    {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    }
    let n = records
        .iter()
        .filter_map(|r| match r {
            Record::Note { fqn, .. } if fqn.starts_with(&format!("{project}/plan.note-")) => fqn
                .rsplit_once("-")
                .and_then(|(_, s)| s.parse::<u64>().ok()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        + 1;
    let fqn = format!("{project}/plan.note-{n}");
    records.push(Record::Note {
        fqn: fqn.clone(),
        body: body.to_string(),
        kind: kind.to_string(),
        properties: NodeProperties::default(),
    });
    records.push(Record::Details {
        from: fqn.clone(),
        to: task_fqn.to_string(),
        properties: NodeProperties::default(),
    });
    write_through(apg_root, project, &records)?;
    println!("Added task note `{fqn}` on `{task_fqn}`");
    Ok(())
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
    let apg_root = require_apg_root()?;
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
    let apg_root = require_apg_root()?;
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
