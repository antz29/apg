//! The `apg plan render` arm: PLAN.md-style markdown with the phase table and
//! each phase's tasks as a checkable list.

use std::collections::BTreeMap;
use std::path::Path;

use crate::artifacts::parse_args;
use crate::artifacts::stamp::relevant_set::StampName;
use crate::schema::Record;
use crate::specs;

use super::envelope::{load_plan, project_apg_root, require_apg_root};
use super::status::{phase_completion, plan_blocking_feedback};
use super::store::task_status_or_planned;

/// `apg plan render <project> [--out <path>|-] [--durable]` — PLAN.md-style
/// markdown with the phase table and each phase's tasks as a checkable list.
/// The named project's worktree root is resolved through [`project_apg_root`],
/// so the read renders that project's plan store from any checkout and the
/// default `--out` path follows the resolved root. `--durable` (boolean,
/// default false; `--durable=false` opts out) is accepted for CLI uniformity:
/// render reads only the plan store's JSONL files and the stamp log, so there
/// is no durable request to thread.
pub(crate) fn plan_render(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let _durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let Some(project) = p.positional.first() else {
        anyhow::bail!("usage: apg plan render <project> [--out <path>|-] [--durable]");
    };
    let apg_root = project_apg_root(&require_apg_root()?, project)?;
    let records = load_plan(&apg_root, project)?;
    // The valid `review:implementation-phase-<n>` stamp evidence, computed once
    // and shared by every phase-derived cell below: the phase table's Status,
    // Review and Stage columns and each phase section's heading marker and
    // `review:`/`stage:` lines all render from this one input.
    let stamps = crate::artifacts::stamp::gate::implementation_phase_stamps(&apg_root)?;
    let out = render_plan_markdown(project, &records, &stamps)?;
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

/// Render the plan markdown from the plan store's records and the phase
/// stamp evidence: the `# Plan — <project>` header, the `## Phases` table and
/// each phase's task section. Pure — no store, stamp log or filesystem read.
pub(crate) fn render_plan_markdown(
    project: &str,
    records: &[Record],
    stamps: &BTreeMap<u32, String>,
) -> anyhow::Result<String> {
    let mut out = String::new();
    out.push_str(&format!("# Plan — {project}\n\n"));
    let mut phases: Vec<(u32, &str)> = records
        .iter()
        .filter_map(|r| match r {
            Record::PlanPhase { number, fqn, .. } => Some((*number, fqn.as_str())),
            _ => None,
        })
        .collect();
    phases.sort_unstable_by_key(|(number, _)| *number);
    out.push_str(
        "## Phases\n\n| Phase | Status | Review | Stage | Deliverable | Prereq |\n|---|---|---|---|---|---|\n",
    );
    for (n, pfqn) in &phases {
        let pfqn = *pfqn;
        let deliverable = records
            .iter()
            .find_map(|r| match r {
                Record::PlanPhase {
                    fqn, deliverable, ..
                } if fqn.as_str() == pfqn => Some(deliverable.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let status =
            if phase_completion(records, &plan_blocking_feedback(records), stamps, *n).is_ok() {
                "done"
            } else {
                "pending"
            };
        let prereqs: Vec<String> = records
            .iter()
            .filter_map(|e| match e {
                Record::Gates { from, to } if from.as_str() == pfqn => Some(short_id(to, project)),
                _ => None,
            })
            .collect();
        let (_, review_sha, done, total) = phase_review_and_counts(records, pfqn, stamps)?;
        let reviewed = review_sha.is_some();
        let stage = phase_stage_position(reviewed, done, total);
        let review = match review_sha.as_deref() {
            Some(sha) if !sha.is_empty() => {
                let short: String = sha.chars().take(8).collect();
                short
            }
            _ => "none".to_string(),
        };
        out.push_str(&format!(
            "| {n} | {status} | {review} | {stage} | {deliverable} | {} |\n",
            prereqs.join(", ")
        ));
    }
    out.push('\n');
    for (n, pfqn) in &phases {
        let pfqn = *pfqn;
        let marker =
            if phase_completion(records, &plan_blocking_feedback(records), stamps, *n).is_ok() {
                " (complete)"
            } else {
                ""
            };
        let (_, review_sha, _, _) = phase_review_and_counts(records, pfqn, stamps)?;
        let review_marker = match review_sha.as_deref() {
            Some(sha) if !sha.is_empty() => "[green]".to_string(),
            _ => "[unreviewed]".to_string(),
        };
        out.push_str(&format!("## Phase {n}{marker} {review_marker}\n\n"));
        out.push_str(&render_phase_tasks_checked(records, pfqn, stamps)?);
        out.push('\n');
    }
    Ok(out)
}

/// The `apg project data <project>` read: the fixed TSV header `project`,
/// `stage_number`, `stage_name` followed by one data row carrying the project
/// name and the worktree's derived staged-flow stage (the number 1..6 and its
/// canonical name from [`staged_flow_stage`]). Both stage cells are empty where
/// the worktree carries no change-set data (no current review stamp and no plan
/// data — e.g. `main`), a stage is never fabricated.
///
/// Derivation runs on every read from the named project's branch review stamps
/// ([`crate::artifacts::stamp::gate::current_review_stamps`]), its plan store
/// ([`super::store::load_store`]) and the branch delta's `apg/layers/global/**`
/// flag ([`crate::artifacts::stamp::gate::global_delta_touched`]). `apg_root` is
/// the layout root the named project is resolved from, like [`plan_render`].
///
/// Impure: resolves the project registry, opens the stamp log and the plan
/// store, and reads the repository.
pub fn project_data(apg_root: &Path, project: &str) -> anyhow::Result<String> {
    project_data_with_durable(apg_root, project, false)
}

/// [`project_data`] with an explicit `durable` session barrier.
///
/// When `durable` is true, a read-only `query` request carrying `durable: true`
/// is sent to the named worktree's live session before the review-stamp read:
/// the session waits behind every earlier pending write's durable step before
/// replying, so the reads see the durable state; the barrier performs no write
/// step of its own. When `durable` is false, no barrier request is sent.
pub fn project_data_with_durable(
    apg_root: &Path,
    project: &str,
    durable: bool,
) -> anyhow::Result<String> {
    let worktree_root = project_apg_root(apg_root, project)?;
    if durable {
        let barrier = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        for response in crate::session::request(&worktree_root, &barrier)? {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "durable session barrier query failed".to_string())
                );
            }
        }
    }
    let review_stamps =
        crate::artifacts::stamp::gate::current_review_stamps(&worktree_root, project)?;
    let records = super::store::load_store(&worktree_root, project)?;
    let global_touched = crate::artifacts::stamp::gate::global_delta_touched(&worktree_root)?;
    let (number, name) = match staged_flow_stage(&review_stamps, &records, global_touched) {
        Some((number, name)) => (number.to_string(), name.to_string()),
        None => (String::new(), String::new()),
    };
    Ok(format!(
        "project\tstage_number\tstage_name\n{project}\t{number}\t{name}\n"
    ))
}

/// The markdown task list for one phase, grouped by the Agent each task is
/// assigned to. A task's `assigned-to` edge names its group heading (the Agent
/// FQN); a task carrying no assignment renders under `**unassigned**`.
///
/// Each task renders its title, its three-way checkbox marker and one
/// indented sub-line per operation edge: `[x]` for a `done` task, `[-]` for a
/// terminal `cancelled` task, and `[ ]` for every other status (`planned`,
/// `started`, or the empty string normalised through
/// [`task_status_or_planned`]).
///
/// A task's operation edges (SCHEMA.md task tier) render as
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
/// The section opens with the phase's valid `review:implementation-phase-<n>`
/// stamp evidence and its derived stage position. The review line is
/// `review: <sha8>` once the phase's implementation-phase stamp is present and
/// current (`stamps`, the same evidence
/// [`crate::artifacts::stamp::gate::implementation_phase_stamps`] folds), else
/// `review: none`. The stage line is the position derived from the three inputs
/// this pure render can see — the stamp's presence, the done/total task count,
/// and the outstanding (not `resolved`) `Feedback` records whose `Reviews` edge
/// names the phase or one of its tasks — rendered as
/// `stage: <plan|implement|implementation review> — <done>/<total> tasks done,
/// <n> outstanding feedback`. Feedback living only in a tier mirror (outside
/// the plan store this function is handed) is not counted.
pub(crate) fn render_phase_tasks_checked(
    records: &[Record],
    pfqn: &str,
    stamps: &BTreeMap<u32, String>,
) -> anyhow::Result<String> {
    let (tasks, review_sha, done, total) = phase_review_and_counts(records, pfqn, stamps)?;
    let reviewed = review_sha.is_some();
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
    match review_sha.as_deref() {
        Some(sha) if !sha.is_empty() => {
            let short: String = sha.chars().take(8).collect();
            out.push_str(&format!("review: {short}\n"));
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
            let check = match task_status_or_planned(&status) {
                "done" => "[x]",
                "cancelled" => "[-]",
                _ => "[ ]",
            };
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
pub(crate) fn render_phase_tasks(
    records: &[Record],
    pfqn: &str,
    stamps: &BTreeMap<u32, String>,
) -> String {
    render_phase_tasks_checked(records, pfqn, stamps).unwrap_or_else(|e| format!("error: {e}\n"))
}

/// A phase's ordered task FQNs, its valid `review:implementation-phase-<n>`
/// stamp sha (`None` when the phase carries no current implementation-phase
/// stamp), and its done/total task counts.
type PhaseSummary = (Vec<String>, Option<String>, usize, usize);

/// One phase's review evidence and task-completion counts — the shared
/// derivation behind both the phase section's review/stage lines and the
/// whole-plan phase table's Review and Stage columns. Returns the phase's task
/// FQNs (those a `Contains` edge from `pfqn` names and a `Task` record confirms)
/// ordered by the numeric index parsed from each task FQN, its valid
/// `review:implementation-phase-<n>` stamp sha read from `stamps` where the
/// retired recorded-review pair used to travel, and its terminal/total task
/// counts (a `done` or `cancelled` task is terminal).
pub(crate) fn phase_review_and_counts(
    records: &[Record],
    pfqn: &str,
    stamps: &BTreeMap<u32, String>,
) -> anyhow::Result<PhaseSummary> {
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
    let review_sha = records
        .iter()
        .find_map(|r| match r {
            Record::PlanPhase { fqn, number, .. } if fqn.as_str() == pfqn => stamps.get(number),
            _ => None,
        })
        .cloned();
    let total = tasks.len();
    let done = tasks
        .iter()
        .filter(|t| {
            records.iter().any(|r| {
                matches!(r, Record::Task { fqn, status, .. }
                    if fqn == *t && matches!(status.as_str(), "done" | "cancelled"))
            })
        })
        .count();
    Ok((tasks, review_sha, done, total))
}

/// The numeric task index `<k>` a `<project>/plan.phase-<n>.task-<k>` FQN ends
/// in. A malformed FQN is a named error rather than an ordering fallback.
pub(crate) fn task_index(fqn: &str) -> anyhow::Result<u32> {
    let Some((_, k)) = fqn.rsplit_once(".task-") else {
        anyhow::bail!("plan task FQN `{fqn}` has no `.task-<k>` segment");
    };
    k.parse::<u32>()
        .map_err(|_| anyhow::anyhow!("plan task FQN `{fqn}`: task index `{k}` is not a number"))
}

/// The change-set stage position derived from a phase's valid
/// `review:implementation-phase-<n>` stamp and its task completion: `plan` while
/// no current stamp is present (the phase's plan is still being
/// authored/reviewed), `implement` once the stamp is valid and its tasks are
/// incomplete, and `implementation review` once every task is terminal. The
/// caller's stage line also carries the outstanding feedback count.
pub(crate) fn phase_stage_position(reviewed: bool, done: usize, total: usize) -> &'static str {
    if !reviewed {
        "plan"
    } else if done < total {
        "implement"
    } else {
        "implementation review"
    }
}

/// The worktree's canonical staged-flow stage: `None` when the worktree
/// carries no change-set data — no current review stamp and no plan phase,
/// task or planned node in `records` — otherwise `Some((number, name))` with
/// the fixed stage number 1..6 and its canonical name: `1 Requirements`,
/// `2 Domain`, `3 Solution`, `4 Plan Skeleton`, `5 Plan Phases` and
/// `6 Implementation`.
///
/// `review_stamps` is the branch's current review stamp set (as
/// [`crate::artifacts::stamp::gate::current_review_stamps`] returns it),
/// treated as unordered; `records` is the plan store's record set; and
/// `global_touched` is whether the branch delta touches `apg/layers/global/**`.
///
/// A stage's number stays fixed from its write through its review, so the
/// stage is the cycle the work stands in: the next cycle once its
/// predecessor's review is current. The review stamp of a stage's predecessor
/// therefore advances the stage past it — `review:requirements` to stage 2,
/// `review:domain` to 3, `review:solution` to 4 (the spec tier reviews all
/// current, with no plan data, read `4 Plan Skeleton`), `review:plan-skeleton`
/// to 5, and `review:plan-holistic` to 6; a per-phase review stands in stage 5
/// and a phase pre-start or implementation-phase review in stage 6. The
/// delta-triggered constraints tier is the spec stage's unnumbered first tier:
/// while `global_touched` and `review:global` is not current, the work stands
/// at the first numbered spec cycle, `1 Requirements`. Plan state is a floor
/// beside the stamps: a phase or planned node puts the work at least at stage
/// 4, a task at least at 5, and a `started` or `done` task or a latched phase
/// at 6.
///
/// Pure: no stamp log, no plan store, no database, no filesystem.
pub fn staged_flow_stage(
    review_stamps: &[StampName],
    records: &[Record],
    global_touched: bool,
) -> Option<(u8, &'static str)> {
    const STAGES: [(u8, &str); 6] = [
        (1, "Requirements"),
        (2, "Domain"),
        (3, "Solution"),
        (4, "Plan Skeleton"),
        (5, "Plan Phases"),
        (6, "Implementation"),
    ];
    let mut plan_data = false;
    for record in records {
        if matches!(
            record,
            Record::PlanPhase { .. } | Record::Task { .. } | Record::PlannedNode { .. }
        ) {
            plan_data = true;
            break;
        }
    }
    if review_stamps.is_empty() && !plan_data {
        return None;
    }

    // The delta-triggered constraints tier is the spec stage's unnumbered
    // first tier: while it is open, the work stands at the first numbered
    // spec cycle, `1 Requirements`.
    if global_touched && !review_stamps.contains(&StampName::Global) {
        return Some(STAGES[0]);
    }

    let mut stage: u8 = 1;
    for stamp in review_stamps {
        let reached = match stamp {
            StampName::Global => 1,
            StampName::Requirements => 2,
            StampName::Domain => 3,
            StampName::Solution => 4,
            StampName::PlanSkeleton | StampName::PlanPhase(_) => 5,
            StampName::PlanHolistic
            | StampName::PhasePreStart(_)
            | StampName::Implementation
            | StampName::ImplementationPhase(_) => 6,
        };
        stage = stage.max(reached);
    }
    for record in records {
        match record {
            Record::PlanPhase { completion, .. } => {
                stage = stage.max(4);
                if *completion == Some(true) {
                    stage = stage.max(6);
                }
            }
            Record::PlannedNode { .. } => stage = stage.max(4),
            Record::Task { status, .. } => {
                stage = stage.max(5);
                if matches!(task_status_or_planned(status), "started" | "done") {
                    stage = stage.max(6);
                }
            }
            _ => {}
        }
    }
    Some(STAGES[usize::from(stage - 1)])
}

/// A task's operation edge as `(implementation kind, operation, from, to)`; the
/// SCHEMA.md per-kind create/modify/delete/move/rename variants, `None` for
/// every other record (the `target` destination edge included).
pub(crate) fn task_op_edge(r: &Record) -> Option<(&'static str, &'static str, &str, &str)> {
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
pub(crate) fn short_id(fqn: &str, project: &str) -> String {
    let prefix = format!("{project}/");
    fqn.strip_prefix(&prefix).unwrap_or(fqn).to_string()
}
