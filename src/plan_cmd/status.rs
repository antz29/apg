//! The `apg plan` status surface: the task-status transition cores behind the
//! grouped `task status` leaf, plus the derived completion verdict, over the
//! transient plan JSONL.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::artifacts::stamp::gate;
use crate::artifacts::stamp::relevant_set::StampName;
use crate::schema::Record;

use super::{load_plan, write_through_with_durable};

/// The task FQNs one phase holds: the `Contains` edges whose `from` is the phase
/// FQN and whose `to` a [`Record::Task`] names, sorted and deduplicated — the
/// one membership derivation [`phase_completion`] and the first-start boundary
/// share, so the completion latch and the start gate cannot disagree about what
/// a phase holds.
///
/// A [`Record::Task`] filed under the phase's `tasks-<n>.jsonl` bucket is no
/// evidence of membership on its own — `bucket_records` files a task by its
/// [`task_phase`](crate::plan_cmd::store::task_phase) identity and keeps a
/// `Contains` only when one is supplied — and an FQN prefix is never evidence
/// either. Pure — no filesystem, database, git or process.
pub(crate) fn phase_members<'a>(records: &'a [Record], phase_fqn: &str) -> Vec<&'a str> {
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
    tasks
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
/// definition record reads `planned`), `stamps` carries this phase's valid
/// `review:implementation-phase-<n>` review, and no item of the caller's
/// `blocking` set reviews the phase or one of its tasks. The phase's
/// task set is the [`phase_members`] set — the `Contains` edges from its FQN
/// that a [`Record::Task`] names, never an FQN prefix — and a zero-task phase
/// is *not* complete.
///
/// `stamps` is the valid implementation-phase stamp evidence —
/// [`crate::artifacts::stamp::gate::implementation_phase_stamps`]'s phase
/// number → sha map, holding only a `review:implementation-phase-<n>` stamp
/// whose recorded sha still equals a fresh recomputation of that name's content
/// sha. A recorded-but-stale stamp is absent from the map, so this verdict never
/// trusts a recorded claim; an absent or empty map stamps no phase complete.
///
/// `blocking` is the caller's set of blocking feedback items — the transient
/// mirror's unresolved statuses, or `plan verify`'s derived-status verdict — and
/// only those naming this phase or one of its tasks count. The records are
/// expected with their task statuses folded already (`progress.jsonl`
/// last-wins), so this predicate never re-implements the store's fold.
pub fn phase_completion(
    records: &[Record],
    blocking: &BTreeSet<String>,
    stamps: &BTreeMap<u32, String>,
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

    let tasks = phase_members(records, phase_fqn);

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

    if !stamps.contains_key(&phase) {
        reasons.push(format!(
            "phase {phase} has no `review:implementation-phase-{phase}` stamp"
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
/// unresolved set that the scan projection and the completion milestone derive
/// over — never `plan verify`'s derived-status set — and over the caller's valid
/// implementation-phase stamp evidence (`stamps`, see [`phase_completion`]) —
/// never the retired recorded review, so a save latches a phase exactly while
/// the phase owns a non-empty task set, every task is `done` or `cancelled`,
/// its `review:implementation-phase-<n>` stamp is present and current, and zero
/// open Feedback reviews the phase or its tasks. The latch
/// is one-way: this helper only ever writes `Some(true)`, so a save can never
/// clear a latch or reset it to `None`, and a phase that once held stays
/// terminal. Pure — no filesystem, database, git or process.
pub(crate) fn latch_completed_phases(
    records: &[Record],
    stamps: &BTreeMap<u32, String>,
) -> Vec<Record> {
    let blocking = plan_blocking_feedback(records);
    let mut latched: BTreeSet<u32> = BTreeSet::new();
    for record in records {
        if let Record::PlanPhase { number, .. } = record
            && phase_completion(records, &blocking, stamps, *number).is_ok()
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

/// Persists the one-way completion latch after a completing stamp is issued:
/// loads the named project's plan and writes it back through the store's one
/// write ([`write_through_with_durable`] → [`save_store`](crate::plan_cmd::store::save_store)),
/// which folds the current implementation-phase stamp evidence through
/// [`latch_completed_phases`] and re-ingests, so a phase with a non-empty task
/// set, every task `done` or `cancelled`, zero open Feedback and the
/// `review:implementation-phase-<n>` stamp that just landed is stored with
/// `completion: Some(true)` in the same invocation — no intervening plan write.
/// Only a bucket whose bytes differ is written, so a stamp that latches nothing
/// leaves the store untouched. The session's transient write holds
/// `specs.lock` across the critical section, so the core takes no lock of its
/// own.
pub fn persist_completion_latch(
    apg_root: &Path,
    project: &str,
    durable: bool,
) -> anyhow::Result<()> {
    let records = load_plan(apg_root, project)?;
    write_through_with_durable(apg_root, project, &records, durable)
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

/// The pure decision core of a task-status move over in-memory plan records —
/// no filesystem, database, git or process: validate the target word, refuse a
/// task whose target phase carries its stored completion latch (see
/// [`refuse_latched_task_phase`]), refuse an absent task naming the task and
/// project, admit only a move [`task_status_transition_allowed`] allows —
/// refusing every other move with the target's own wording — then write
/// `target` onto the task's status in place.
///
/// `target` is one of `started`, `done` or `cancelled`; any other word is
/// refused before the records are read.
pub fn task_status_decision(
    project: &str,
    records: &mut [Record],
    task_fqn: &str,
    target: &str,
) -> anyhow::Result<()> {
    let refusal = match target {
        "started" => "only a `planned` task may start",
        "done" => "only a `started` task may be done",
        "cancelled" => "only a `planned` or `started` task may be cancelled",
        other => anyhow::bail!(
            "unknown task status `{other}` — the target must be `started`, `done` or `cancelled`"
        ),
    };
    refuse_latched_task_phase(records, task_fqn, target)?;
    let Some(status) = records.iter_mut().find_map(|r| match r {
        Record::Task { fqn, status, .. } if fqn == task_fqn => Some(status),
        _ => None,
    }) else {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    };
    if !task_status_transition_allowed(status, target) {
        anyhow::bail!("task `{task_fqn}` is `{status}` — {refusal}");
    }
    *status = target.to_string();
    Ok(())
}

/// Flips a task's status from `started` to `done` in the transient plan JSONL
/// (assertion only — no promotion, no graph verification), reached by the
/// grouped `apg plan task status <project> <task-fqn> done` leaf. The move is
/// admitted by [`task_status_transition_allowed`], so a task that was never
/// started is refused rather than silently marked done. A task whose target
/// phase carries its stored completion latch is refused before the transition
/// is considered — see [`refuse_latched_task_phase`].
pub fn plan_done_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    plan_done_at_with_durable(apg_root, project, task_fqn, false)
}

/// The durable-aware core of [`plan_done_at`]: identical done semantics,
/// with `durable` forwarded to [`write_through_with_durable`].
pub fn plan_done_at_with_durable(
    apg_root: &Path,
    project: &str,
    task_fqn: &str,
    durable: bool,
) -> anyhow::Result<()> {
    let mut records = load_plan(apg_root, project)?;
    task_status_decision(project, &mut records, task_fqn, "done")?;
    write_through_with_durable(apg_root, project, &records, durable)?;
    println!("Task done (assertion): {task_fqn}");
    Ok(())
}

/// Whether the `planned` → `started` move of `task_fqn` is its phase's first
/// `started` transition — the input that gates the move on the phase's
/// predecessors.
///
/// The predicate holds when no member of the phase other than the mover carries
/// `started` or `done` through the store's status fold
/// ([`task_status_or_planned`](crate::plan_cmd::store::task_status_or_planned)):
/// a phase whose members are all `planned` is a first start, a `started` or
/// `done` sibling is not, and a `cancelled`-only sibling set still is,
/// `cancelled` being neither. Membership is [`phase_members`] — the same
/// `Contains`-derived set [`phase_completion`] latches over — and the mover is
/// excluded by FQN, reading `planned` at that point because the caller validates
/// the transition first. A task restarted after `done` or `cancelled` never
/// reaches this predicate: the status matrix admits only `planned` → `started`,
/// and the caller refuses every other move before it. Pure — no filesystem,
/// database, git or process.
fn first_start(records: &[Record], phase_fqn: &str, task_fqn: &str) -> bool {
    !phase_members(records, phase_fqn).into_iter().any(|member| {
        member != task_fqn
            && records.iter().any(|r| {
                matches!(
                    r,
                    Record::Task { fqn, status, .. }
                        if fqn == member
                            && matches!(
                                crate::plan_cmd::store::task_status_or_planned(status),
                                "started" | "done"
                            )
                )
            })
    })
}

/// Flips a task's status to `started` in the transient plan JSONL, but only from
/// `planned`, reached by the grouped `apg plan task status <project> <task-fqn>
/// started` leaf. The move is admitted by [`task_status_transition_allowed`], so
/// every other move is refused rather than silently overwritten. A task whose
/// target phase carries its stored completion latch is refused before the
/// transition is considered — see [`refuse_latched_task_phase`].
///
/// The move is then gated on the phase's first-start boundary: when
/// [`first_start`] holds, phase 1 demands a current `review:plan-holistic`, and
/// a later phase demands — before its stamp — that the plan declares phase
/// `n-1` carrying its stored completion latch (`completion: true`), then a
/// current `review:phase-pre-start-<n>`. A non-first start takes no predecessor
/// at all. The gate runs after the read-only locate-and-validate pass, so the
/// mover still reads `planned` at the boundary and the one status write is
/// applied immediately before [`write_through_with_durable`], which forwards
/// `durable` — a refusal leaves `progress.jsonl` byte-identical. The session's
/// transient write holds `specs.lock` across the critical section, so the core
/// takes no lock of its own.
pub fn plan_start_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    plan_start_at_with_durable(apg_root, project, task_fqn, false)
}

/// The durable-aware core of [`plan_start_at`]: identical start semantics,
/// with `durable` forwarded to [`write_through_with_durable`].
pub fn plan_start_at_with_durable(
    apg_root: &Path,
    project: &str,
    task_fqn: &str,
    durable: bool,
) -> anyhow::Result<()> {
    let mut records = load_plan(apg_root, project)?;
    refuse_latched_task_phase(&records, task_fqn, "started")?;
    let mut found = false;
    for r in &records {
        match r {
            Record::Task { fqn, status, .. } if fqn == task_fqn => {
                if !task_status_transition_allowed(status, "started") {
                    anyhow::bail!(
                        "task `{task_fqn}` is `{status}` — only a `planned` task may start"
                    );
                }
                found = true;
            }
            _ => {}
        }
    }
    if !found {
        anyhow::bail!("task `{task_fqn}` not found in plan `{project}`");
    }

    if let Some(phase) = crate::plan_cmd::store::task_phase(task_fqn) {
        let declared = records.iter().find_map(|r| match r {
            Record::PlanPhase { fqn, number, .. } if *number == phase => Some(fqn.as_str()),
            _ => None,
        });
        // No phase FQN ⇒ no member set ⇒ a first start; a mover the plan does
        // not file under a phase is in no member set for the latch either.
        if declared.is_none_or(|phase_fqn| first_start(&records, phase_fqn, task_fqn)) {
            if phase <= 1 {
                gate::require_predecessor(apg_root, project, &[StampName::PlanHolistic])?;
            } else {
                let latched = records.iter().any(|r| {
                    matches!(
                        r,
                        Record::PlanPhase { number, completion, .. }
                            if *number == phase - 1 && *completion == Some(true)
                    )
                });
                if !latched {
                    anyhow::bail!(
                        "task `{task_fqn}` is phase {phase}'s first start — the plan declares no completed phase {} carrying its stored completion latch (`completion: true`), the predecessor this start requires; complete phase {} first",
                        phase - 1,
                        phase - 1
                    );
                }
                gate::require_predecessor(apg_root, project, &[StampName::PhasePreStart(phase)])?;
            }
        }
    }

    for r in &mut records {
        if let Record::Task { fqn, status, .. } = r
            && fqn == task_fqn
        {
            *status = "started".to_string();
        }
    }
    write_through_with_durable(apg_root, project, &records, durable)?;
    println!("Task started: {task_fqn}");
    Ok(())
}

/// Flips a task's status to `cancelled` in the transient plan JSONL, but only
/// from `planned` or `started`, reached by the grouped `apg plan task status
/// <project> <task-fqn> cancelled` leaf. The move is admitted by
/// [`task_status_transition_allowed`], so a `done` or already-`cancelled` task
/// is refused rather than silently overwritten. A task whose target phase
/// carries its stored completion latch is refused before the transition is
/// considered — see [`refuse_latched_task_phase`]. The session's transient
/// write holds `specs.lock` across the critical section, so the core takes no
/// lock of its own.
pub fn plan_cancel_at(apg_root: &Path, project: &str, task_fqn: &str) -> anyhow::Result<()> {
    plan_cancel_at_with_durable(apg_root, project, task_fqn, false)
}

/// The durable-aware core of [`plan_cancel_at`]: identical cancel semantics,
/// with `durable` forwarded to [`write_through_with_durable`].
pub fn plan_cancel_at_with_durable(
    apg_root: &Path,
    project: &str,
    task_fqn: &str,
    durable: bool,
) -> anyhow::Result<()> {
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
    write_through_with_durable(apg_root, project, &records, durable)?;
    println!("Task cancelled: {task_fqn}");
    Ok(())
}

/// Always refuses a plan note. The split plan store holds no note file —
/// `bucket_records` drops `Note`/`Details` and `save_store` never writes them —
/// so persisting a note would report success while discarding it. A deviation
/// or decision belongs in the implementing agent's report to the coordinator,
/// never the plan. The refusal fires before the store is resolved or locked, so
/// the banned note surface stays unreachable from every guarded `apg plan` arm.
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
