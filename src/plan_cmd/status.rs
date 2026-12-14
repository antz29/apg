//! The `apg plan` status surface: the assertion/milestone commands
//! (`done`/`note`/`complete`) over the transient plan JSONL.

use std::collections::BTreeSet;
use std::path::Path;

use crate::artifacts::{self, parse_args};
use crate::schema::Record;

use super::{load_plan, project_apg_root, require_apg_root, write_through};

/// A deterministic content revision of the named phase's record state: its
/// `number`/`title`/`deliverable`/`status`, its `Gates` targets,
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

/// The completion verdict for one phase, pure — no filesystem,
/// database, git or process: `Ok(())` when every condition holds, otherwise
/// every blocking reason, so a caller can name all of them at once.
///
/// A phase carrying its stored completion latch (`completion: Some(true)`) is
/// complete unconditionally — the latch is returned before any condition is
/// re-derived, so a phase that once held stays terminal after the evidence that
/// completed it has gone. An unlatched phase (`None`) is completed when it owns
/// at least one task, every task is terminal
/// (`done` or `cancelled` — each status read through
/// [`crate::plan_cmd::store::task_status_or_planned`], so an unfolded
/// definition record reads `planned`), its recorded review is green at the
/// revision [`phase_review_revision`] recomputes now, and no item of the
/// caller's `blocking` set reviews the phase or one of its tasks. The phase's
/// task set is the `Contains` edges from its FQN that a [`Record::Task`] names —
/// never an FQN prefix — and a zero-task phase is *not* complete.
///
/// `blocking` is the caller's set of blocking feedback items — the transient
/// mirror's unresolved statuses, or `plan verify`'s sha-aware verdict — and
/// only those naming this phase or one of its tasks count. The records are
/// expected with their task statuses folded already (`progress.jsonl`
/// last-wins), so this predicate never re-implements the store's fold.
pub fn phase_completion(
    records: &[Record],
    blocking: &BTreeSet<String>,
    phase: u32,
) -> Result<(), Vec<String>> {
    let Some((phase_fqn, completion)) = records.iter().find_map(|r| match r {
        Record::PlanPhase {
            fqn,
            number,
            completion,
            ..
        } if *number == phase => Some((fqn.as_str(), *completion)),
        _ => None,
    }) else {
        return Err(vec![format!("phase {phase} is not in the plan")]);
    };

    if completion == Some(true) {
        return Ok(());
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
    tasks.dedup();

    let mut reasons: Vec<String> = Vec::new();
    if tasks.is_empty() {
        reasons.push(format!(
            "phase {phase} has no tasks — a phase whose task set is empty is never complete"
        ));
    }
    for task in &tasks {
        let status = records
            .iter()
            .find_map(|r| match r {
                Record::Task { fqn, status, .. } if fqn.as_str() == *task => Some(status.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        let status = crate::plan_cmd::store::task_status_or_planned(status);
        if !matches!(status, "done" | "cancelled") {
            reasons.push(format!(
                "task `{task}` is `{status}` — every task must be `done` or `cancelled`"
            ));
        }
    }

    let current_revision = phase_review_revision(records, phase);
    let reviewed = records.iter().any(|r| match r {
        Record::PlanPhase {
            fqn,
            review_status,
            reviewed_revision,
            ..
        } if fqn.as_str() == phase_fqn => {
            review_status.as_deref() == Some("green")
                && reviewed_revision.as_deref() == Some(current_revision.as_str())
        }
        _ => false,
    });
    if !reviewed {
        reasons.push(format!(
            "phase {phase} has no green review at its current revision"
        ));
    }

    let mut items: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Reviews { from, to }
                if blocking.contains(from.as_str())
                    && (to.as_str() == phase_fqn || tasks.contains(&to.as_str())) =>
            {
                Some(from.as_str())
            }
            _ => None,
        })
        .collect();
    items.sort_unstable();
    items.dedup();
    for item in items {
        reasons.push(format!("feedback `{item}` blocks phase {phase}"));
    }

    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons)
    }
}

/// The blocking feedback set for [`phase_completion`]: every `Feedback` in
/// `records` whose status is anything but `resolved`. This is the transient
/// mirror's unresolved set — the predicate itself narrows it to the items whose
/// `Reviews` edge names the phase or one of its tasks. Pure — no filesystem,
/// database, git or process.
pub(crate) fn plan_blocking_feedback(records: &[Record]) -> BTreeSet<String> {
    records
        .iter()
        .filter_map(|r| match r {
            Record::Feedback { fqn, status, .. } if status != "resolved" => Some(fqn.clone()),
            _ => None,
        })
        .collect()
}

/// Folds the stored completion latch into a record set for the store's one
/// write: every phase whose [`phase_completion`] verdict holds right now gains
/// `completion: Some(true)`, and a phase already carrying the latch keeps it.
///
/// The verdict derives over [`plan_blocking_feedback`] — the transient mirror's
/// unresolved set that the scan projection and `apg plan complete` derive over —
/// never `plan verify`'s sha-aware set. The latch is one-way: this helper only
/// ever writes `Some(true)`, so a save can never clear a latch or reset it to
/// `None`, and a phase that once held stays terminal. Pure — no filesystem,
/// database, git or process.
pub(crate) fn latch_completed_phases(records: &[Record]) -> Vec<Record> {
    let blocking = plan_blocking_feedback(records);
    let mut latched: BTreeSet<u32> = BTreeSet::new();
    for record in records {
        if let Record::PlanPhase { number, .. } = record
            && phase_completion(records, &blocking, *number).is_ok()
        {
            latched.insert(*number);
        }
    }
    records
        .iter()
        .map(|record| {
            let mut record = record.clone();
            if let Record::PlanPhase {
                number, completion, ..
            } = &mut record
                && latched.contains(number)
            {
                *completion = Some(true);
            }
            record
        })
        .collect()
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

/// Refuse a status move of a task whose target phase carries its stored
/// completion latch: a complete (terminal) phase's tasks are frozen, whatever
/// their own status. The guard is per target phase, so a task of a different,
/// unlatched phase still moves. Pure — the phase FQN is the task FQN minus its
/// `.task-<k>` suffix, so `task_fqn` naming no phase (or a phase FQN passed
/// where a task FQN belongs) falls through to the caller's own not-found
/// refusal.
fn refuse_latched_task_phase(
    records: &[Record],
    task_fqn: &str,
    action: &str,
) -> anyhow::Result<()> {
    let Some((phase_fqn, _)) = task_fqn.rsplit_once(".task-") else {
        return Ok(());
    };
    if records.iter().any(|r| {
        matches!(
            r,
            Record::PlanPhase {
                fqn: pf,
                completion: Some(true),
                ..
            } if pf == phase_fqn
        )
    }) {
        anyhow::bail!(
            "task `{task_fqn}` — its phase `{phase_fqn}` is complete (terminal): its stored completion latch is set, so the task may no longer be {action}"
        );
    }
    Ok(())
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
/// was never started is refused rather than silently marked done. A task whose
/// target phase carries its stored completion latch is refused before the
/// transition is considered — see [`refuse_latched_task_phase`].
pub fn plan_done_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    refuse_latched_task_phase(&records, task_fqn, "done")?;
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
/// than silently overwritten. A task whose target phase carries its stored
/// completion latch is refused before the transition is considered — see
/// [`refuse_latched_task_phase`].
pub fn plan_start_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    refuse_latched_task_phase(&records, task_fqn, "started")?;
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
/// is refused rather than silently overwritten. A task whose target phase
/// carries its stored completion latch is refused before the transition is
/// considered — see [`refuse_latched_task_phase`].
pub fn plan_cancel_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    refuse_latched_task_phase(&records, task_fqn, "cancelled")?;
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

/// `apg plan complete <project> <phase-n>` — a milestone only. Validates and
/// reports the derived [`phase_completion`] verdict — every phase task `done`
/// or `cancelled`, a green review at the phase's current revision, and no
/// unresolved feedback reviewing the phase or its tasks — naming every failing
/// condition; it writes no `status`. NO `Implements` materialization and NO
/// plan retirement: the plan survives until the apply act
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

/// Core of `plan_complete` — milestone only. Loads the plan records and
/// validates the derived [`phase_completion`] verdict over
/// [`plan_blocking_feedback`], naming every blocking reason in the error.
/// Completion is never written back as a `status` — it is derived from the
/// phase's tasks, its review and its feedback. NO `Implements`
/// materialization and NO plan retirement.
pub fn plan_complete_at(apg_root: &Path, project: &str, phase: u32) -> anyhow::Result<()> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let records = load_plan(apg_root, project)?;
    if let Err(reasons) = phase_completion(&records, &plan_blocking_feedback(&records), phase) {
        anyhow::bail!("phase {phase} is not complete: {}", reasons.join("; "));
    }
    println!(
        "Phase {phase} of plan {project} is complete (derived — no status written; plan survives until apply)"
    );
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
/// Gates, or a task) makes the recorded revision stale and verify
/// refuses it. Returns the recorded revision for the CLI wrapper to print. A
/// phase carrying its stored completion latch is complete (terminal) and keeps
/// the review it completed with, so a re-review is refused; an unlatched phase
/// still records one.
pub fn plan_review_at(apg_root: &Path, project: &str, phase: u32) -> anyhow::Result<String> {
    let _lock = artifacts::acquire_spec_lock(apg_root)?;
    let mut records = load_plan(apg_root, project)?;
    if let Some(phase_fqn) = records.iter().find_map(|r| match r {
        Record::PlanPhase {
            fqn,
            number,
            completion: Some(true),
            ..
        } if *number == phase => Some(fqn.as_str()),
        _ => None,
    }) {
        anyhow::bail!(
            "review phase {phase} of `{project}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so its review may no longer be recorded"
        );
    }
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
