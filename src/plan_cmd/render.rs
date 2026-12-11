//! The `apg plan render` arm: PLAN.md-style markdown with the strategy, the
//! phase table, and each phase's tasks as a checkable list.

use crate::artifacts::parse_args;
use crate::schema::Record;
use crate::specs;

use super::{load_plan, require_apg_root};

/// `apg plan render <project> [--out <path>|-]` — PLAN.md-style markdown with
/// the strategy, the phase table, and each phase's tasks as a checkable list.
/// With `APG_PROJECT` present the read renders the registered worktree's plan
/// store; with the binding absent it renders the cwd-resolved checkout.
pub(crate) fn plan_render(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(project) = p.positional.first() else {
        anyhow::bail!("usage: apg plan render <project> [--out <path>|-]");
    };
    let apg_root = require_apg_root()?;
    // The env-gated project binding: a bound read renders the
    // registered project's own plan store, so `APG_PROJECT` present redirects
    // the store root (and the default `--out` path) to the row's worktree.
    // With the binding absent the cwd-resolved checkout is unchanged.
    let apg_root = match crate::registry::require_project(&apg_root)? {
        Some(row) => row.worktree.join(specs::LAYOUT),
        None => apg_root,
    };
    let records = load_plan(&apg_root, project)?;
    let Some((title, strategy)) = records.iter().find_map(|r| match r {
        Record::Plan {
            title, strategy, ..
        } => Some((title, strategy)),
        _ => None,
    }) else {
        anyhow::bail!("plan `{project}` has no plan node");
    };
    let mut out = String::new();
    out.push_str(&format!("# Plan — {title}\n\n"));
    if !strategy.is_empty() {
        out.push_str(&format!("## Strategy\n{strategy}\n\n"));
    }
    let mut phases: Vec<(u32, &str)> = records
        .iter()
        .filter_map(|r| match r {
            Record::PlanPhase { number, fqn, .. } => Some((*number, fqn.as_str())),
            _ => None,
        })
        .collect();
    phases.sort_unstable_by_key(|(number, _)| *number);
    out.push_str("## Phases\n\n| Phase | Status | Review | Stage | Deliverable | Satisfies | Prereq |\n|---|---|---|---|---|---|---|\n");
    for (n, pfqn) in &phases {
        let pfqn = *pfqn;
        let (deliverable, status) = records
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase {
                    fqn,
                    deliverable,
                    status,
                    ..
                } if fqn.as_str() == pfqn => Some((deliverable.clone(), status.clone())),
                _ => None,
            })
            .unwrap_or_default();
        let satisfies: Vec<String> = records
            .iter()
            .filter_map(|e| match e {
                Record::Satisfies { from, to } if from.as_str() == pfqn => {
                    Some(short_id(to, project))
                }
                _ => None,
            })
            .collect();
        let prereqs: Vec<String> = records
            .iter()
            .filter_map(|e| match e {
                Record::Gates { from, to } if from.as_str() == pfqn => Some(short_id(to, project)),
                _ => None,
            })
            .collect();
        let (_, review_status, reviewed_revision, done, total) =
            phase_review_and_counts(&records, pfqn)?;
        let reviewed = review_status.as_deref().is_some_and(|s| !s.is_empty());
        let stage = phase_stage_position(reviewed, done, total);
        let review = match (review_status.as_deref(), reviewed_revision.as_deref()) {
            (Some(status), Some(rev)) if !status.is_empty() && !rev.is_empty() => {
                let short: String = rev.chars().take(8).collect();
                format!("{status} @ {short}")
            }
            (Some(status), _) if !status.is_empty() => status.to_string(),
            _ => "none".to_string(),
        };
        out.push_str(&format!(
            "| {n} | {status} | {review} | {stage} | {deliverable} | {} | {} |\n",
            satisfies.join(", "),
            prereqs.join(", ")
        ));
    }
    out.push('\n');
    for (n, pfqn) in &phases {
        let pfqn = *pfqn;
        let pstatus = records
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase { fqn, status, .. } if fqn.as_str() == pfqn => {
                    Some(status.clone())
                }
                _ => None,
            })
            .unwrap_or_default();
        let marker = if pstatus == "done" { " (complete)" } else { "" };
        let (_, review_status, _, _, _) = phase_review_and_counts(&records, pfqn)?;
        let review_marker = match review_status.as_deref() {
            Some(status) if !status.is_empty() => format!("[{status}]"),
            _ => "[unreviewed]".to_string(),
        };
        out.push_str(&format!("## Phase {n}{marker} {review_marker}\n\n"));
        out.push_str(&render_phase_tasks_checked(&records, pfqn)?);
        out.push('\n');
    }
    match p.get("out").as_deref() {
        Some("-") => print!("{out}"),
        Some(path) => {
            std::fs::write(path, &out)?;
            println!("Rendered plan {project} to {path}");
        }
        None => {
            let out_path = apg_root
                .join(specs::TRANS)
                .join("plans")
                .join(format!("{project}.md"));
            std::fs::write(&out_path, &out)?;
            println!("Rendered plan {project} to {}", out_path.display());
        }
    }
    Ok(())
}

/// The markdown task list for one phase, grouped by the Agent each task is
/// assigned to. A task's `assigned-to` edge names its group heading (the Agent
/// FQN); a task carrying no assignment renders under `**unassigned**`.
///
/// Each task renders its title, its checkbox status and one indented sub-line
/// per operation edge. A task's operation edges (SCHEMA.md task tier) render as
/// one indented sub-line per edge, `<kind> <operation> `<target>`` — `<kind>`
/// is `module`/`file`/`struct`/`function`, `<operation>` is
/// `create`/`modify`/`delete`/`rename`/`move`, and `<target>` is the edge's
/// `to` — the planned destination of a `creates`, the target of a `modifies`
/// (a live FQN, or a planned node licensed by an earlier `creates` of the same
/// FQN), the live target of a `deletes`, or the live source of a
/// `renames`/`moves`. A renames/moves line folds in the task's `target` edge
/// destination as `-> `<destination>``:
///
/// ```text
/// **agent.implementer**
/// - [ ] `demo/plan.phase-01.task-1` — Rename gateway
///   - module rename `rust.apg.old` -> `rust.apg.new`
/// ```
///
/// A task carrying no operation edge renders the task line alone.
///
/// The section opens with the phase's recorded review state and its derived
/// stage position. The review line is `review: <status> @ <short revision>`
/// once `apg plan review` has recorded a green review on the phase (the
/// `PlanPhase` `review_status`/`reviewed_revision` fields), else `review:
/// none`. The stage line is the position derived from the three inputs this
/// pure render can see — the recorded review state, the done/total task count,
/// and the outstanding (not `resolved`) `Feedback` records whose `Reviews` edge
/// names the phase or one of its tasks — rendered as
/// `stage: <plan|implement|implementation review> — <done>/<total> tasks done,
/// <n> outstanding feedback`. Feedback living only in a tier mirror (outside
/// the plan store this function is handed) is not counted.
pub(crate) fn render_phase_tasks_checked(records: &[Record], pfqn: &str) -> anyhow::Result<String> {
    let (tasks, review_status, reviewed_revision, done, total) =
        phase_review_and_counts(records, pfqn)?;
    let reviewed = review_status.as_deref().is_some_and(|s| !s.is_empty());
    let targets: Vec<&str> = std::iter::once(pfqn)
        .chain(tasks.iter().map(String::as_str))
        .collect();
    let outstanding = records
        .iter()
        .filter_map(|e| match e {
            Record::Reviews { from, to } if targets.iter().any(|t| t == to) => Some(from.as_str()),
            _ => None,
        })
        .filter(|f| {
            records.iter().any(|r| {
                matches!(r, Record::Feedback { fqn, status, .. } if fqn.as_str() == *f && status != "resolved")
            })
        })
        .count();

    let mut out = String::new();
    match (review_status.as_deref(), reviewed_revision.as_deref()) {
        (Some(status), Some(rev)) if !status.is_empty() && !rev.is_empty() => {
            let short: String = rev.chars().take(8).collect();
            out.push_str(&format!("review: {status} @ {short}\n"));
        }
        (Some(status), _) if !status.is_empty() => {
            out.push_str(&format!("review: {status}\n"));
        }
        _ => out.push_str("review: none\n"),
    }
    out.push_str(&format!(
        "stage: {} — {done}/{total} tasks done, {outstanding} outstanding feedback\n\n",
        phase_stage_position(reviewed, done, total)
    ));

    let mut groups: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for t in tasks {
        let agent = records.iter().find_map(|r| match r {
            Record::AssignedTo { from, to } if from == &t => Some(to.clone()),
            _ => None,
        });
        match groups.iter_mut().find(|(a, _)| *a == agent) {
            Some((_, items)) => items.push(t),
            None => groups.push((agent, vec![t])),
        }
    }
    for (agent, tasks) in groups {
        out.push_str(&format!(
            "**{}**\n",
            agent.as_deref().unwrap_or("unassigned")
        ));
        for t in tasks {
            let (title, status) = records
                .iter()
                .find_map(|r| match r {
                    Record::Task {
                        fqn, title, status, ..
                    } if fqn == &t => Some((title.clone(), status.clone())),
                    _ => None,
                })
                .unwrap_or_default();
            let check = if status == "done" { "[x]" } else { "[ ]" };
            out.push_str(&format!("- {check} `{t}` — {title}\n"));
            let dest = records.iter().find_map(|r| match r {
                Record::Target { from, to } if from == &t => Some(to.as_str()),
                _ => None,
            });
            for r in records {
                let Some((edge_kind, op, from, to)) = task_op_edge(r) else {
                    continue;
                };
                if from != t.as_str() {
                    continue;
                }
                let arrow = match dest {
                    Some(d) if !d.is_empty() && matches!(op, "rename" | "move") => {
                        format!(" -> `{d}`")
                    }
                    _ => String::new(),
                };
                out.push_str(&format!("  - {edge_kind} {op} `{to}`{arrow}\n"));
            }
        }
    }
    Ok(out)
}

/// The infallible form of [`render_phase_tasks_checked`] the unit tests reach:
/// a malformed task FQN renders as an `error:` line instead of failing.
#[cfg(test)]
pub(crate) fn render_phase_tasks(records: &[Record], pfqn: &str) -> String {
    render_phase_tasks_checked(records, pfqn).unwrap_or_else(|e| format!("error: {e}\n"))
}

/// A phase's ordered task FQNs, its recorded review state, and its done/total
/// task counts.
type PhaseSummary = (Vec<String>, Option<String>, Option<String>, usize, usize);

/// One phase's review state and task-completion counts — the shared derivation
/// behind both the phase section's review/stage lines and the whole-plan phase
/// table's Review and Stage columns. Returns the phase's task FQNs (those a
/// `Contains` edge from `pfqn` names and a `Task` record confirms) ordered by
/// the numeric index parsed from each task FQN, its recorded
/// `review_status`/`reviewed_revision`, and its done/total task counts.
fn phase_review_and_counts(records: &[Record], pfqn: &str) -> anyhow::Result<PhaseSummary> {
    let mut tasks: Vec<(u32, String)> = records
        .iter()
        .filter_map(|e| match e {
            Record::Contains { from, to, .. } if from.as_str() == pfqn => Some(to.clone()),
            _ => None,
        })
        .filter(|t| {
            records
                .iter()
                .any(|r| matches!(r, Record::Task { fqn, .. } if fqn == t))
        })
        .map(|t| task_index(&t).map(|k| (k, t)))
        .collect::<anyhow::Result<_>>()?;
    tasks.sort_unstable_by_key(|(k, _)| *k);
    let tasks: Vec<String> = tasks.into_iter().map(|(_, t)| t).collect();
    let (review_status, reviewed_revision) = records
        .iter()
        .find_map(|r| match r {
            Record::PlanPhase {
                fqn,
                review_status,
                reviewed_revision,
                ..
            } if fqn.as_str() == pfqn => Some((review_status.clone(), reviewed_revision.clone())),
            _ => None,
        })
        .unwrap_or_default();
    let total = tasks.len();
    let done = tasks
        .iter()
        .filter(|t| {
            records.iter().any(
                |r| matches!(r, Record::Task { fqn, status, .. } if fqn == *t && status == "done"),
            )
        })
        .count();
    Ok((tasks, review_status, reviewed_revision, done, total))
}

/// The numeric task index `<k>` a `<project>/plan.phase-<n>.task-<k>` FQN ends
/// in. A malformed FQN is a named error rather than an ordering fallback.
fn task_index(fqn: &str) -> anyhow::Result<u32> {
    let Some((_, k)) = fqn.rsplit_once(".task-") else {
        anyhow::bail!("plan task FQN `{fqn}` has no `.task-<k>` segment");
    };
    k.parse::<u32>()
        .map_err(|_| anyhow::anyhow!("plan task FQN `{fqn}`: task index `{k}` is not a number"))
}

/// The change-set stage position derived from a phase's recorded review state
/// and its task completion: `plan` while no green review is recorded (the
/// phase's plan is still being authored/reviewed), `implement` once the review
/// is green and its tasks are incomplete, and `implementation review` once
/// every task is done. The caller's stage line also carries the outstanding
/// feedback count.
fn phase_stage_position(reviewed: bool, done: usize, total: usize) -> &'static str {
    if !reviewed {
        "plan"
    } else if done < total {
        "implement"
    } else {
        "implementation review"
    }
}

/// A task's operation edge as `(implementation kind, operation, from, to)`; the
/// SCHEMA.md per-kind create/modify/delete/move/rename variants, `None` for
/// every other record (the `target` destination edge included).
fn task_op_edge(r: &Record) -> Option<(&'static str, &'static str, &str, &str)> {
    use Record::*;
    Some(match r {
        ModuleCreate { from, to } => ("module", "create", from, to),
        ModuleModify { from, to } => ("module", "modify", from, to),
        ModuleDelete { from, to } => ("module", "delete", from, to),
        ModuleMove { from, to } => ("module", "move", from, to),
        ModuleRename { from, to } => ("module", "rename", from, to),
        FileCreate { from, to } => ("file", "create", from, to),
        FileModify { from, to } => ("file", "modify", from, to),
        FileDelete { from, to } => ("file", "delete", from, to),
        FileMove { from, to } => ("file", "move", from, to),
        FileRename { from, to } => ("file", "rename", from, to),
        StructCreate { from, to } => ("struct", "create", from, to),
        StructModify { from, to } => ("struct", "modify", from, to),
        StructDelete { from, to } => ("struct", "delete", from, to),
        StructMove { from, to } => ("struct", "move", from, to),
        StructRename { from, to } => ("struct", "rename", from, to),
        FunctionCreate { from, to } => ("function", "create", from, to),
        FunctionModify { from, to } => ("function", "modify", from, to),
        FunctionDelete { from, to } => ("function", "delete", from, to),
        FunctionMove { from, to } => ("function", "move", from, to),
        FunctionRename { from, to } => ("function", "rename", from, to),
        _ => return None,
    })
}

/// Render a plan FQN without its `{project}/` prefix.
fn short_id(fqn: &str, project: &str) -> String {
    let prefix = format!("{project}/");
    fqn.strip_prefix(&prefix).unwrap_or(fqn).to_string()
}
