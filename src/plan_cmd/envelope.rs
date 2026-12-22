//! The plan envelope: the layout root, the named project's plan-store read and
//! write, and the plan-record identity helper.

use std::path::{Path, PathBuf};

use crate::schema::Record;
use crate::specs;

/// The layout root of the checkout the process runs in (walk-up discovery).
pub(crate) fn require_apg_root() -> anyhow::Result<PathBuf> {
    let start = std::env::current_dir()?;
    specs::find_apg_root(&start)
        .ok_or_else(|| anyhow::anyhow!("no apg/ directory found from {}", start.display()))
}

/// Resolves a registered project to its worktree's `apg` layout root.
///
/// The walk-up from `apg_root_hint` names the main checkout
/// ([`crate::git::repo_identity`]); that main checkout's registry is opened
/// read-only, the row for `project` is resolved and validated against the
/// repository ([`crate::registry::validate_row`]), and the row's worktree
/// supplies the layout root. It never falls back to the cwd checkout and never
/// creates or writes a registry, so `main` resolves to the main checkout's own
/// `apg` root and any other name to its linked worktree's root.
///
/// Read-only, and the one seam every plan verb resolves its project through, so
/// the member authorisation `registry::require_project` used to supply lives
/// here: once the row validates, a caller bound through `APG_PROJECT` is
/// authorised with [`crate::registry::require_owner`] — `main` stays readable by
/// every session, an ownerless row refuses until claimed and a foreign owner
/// refuses, each naming the caller's branch and one claim fix line. A caller
/// with no `APG_PROJECT` is unchanged (no authorisation to make).
pub(crate) fn project_apg_root(apg_root_hint: &Path, project: &str) -> anyhow::Result<PathBuf> {
    let identity = crate::git::repo_identity(apg_root_hint)?;
    let registry = crate::registry::require_registry(&identity.main_root)?;
    let Some(entry) = registry.get(project)? else {
        let mut names: Vec<String> = registry
            .entries()?
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        let registered = if names.is_empty() {
            "<none>".to_string()
        } else {
            names.join(", ")
        };
        anyhow::bail!(
            "refused: project `{project}` is not registered in the project registry `{reg}` (registered projects: {registered}). Fix: start it with `apg project start {project}`, or rebuild the registry from the worktree list with `apg project reconstruct`.",
            reg = registry.path().display()
        );
    };
    crate::registry::validate_row(&identity.main_root, &entry)?;
    if let Some(caller) = crate::registry::caller_from_env() {
        crate::registry::require_owner(&entry, &caller, identity.branch.as_deref())?;
    }
    Ok(entry.worktree.join(specs::LAYOUT))
}

/// Reads the plan of the NAMED project from its own worktree store.
///
/// The worktree is resolved through [`project_apg_root`], so a run from the
/// default checkout (`apg plan render <project>`, `verify`, the status verbs)
/// reads that project's store rather than the cwd checkout's, and `main` reads
/// the main checkout's own (absent) store. The store itself is read by
/// [`super::store::load_store`]; the returned record set is the same
/// `Vec<Record>` the plan command surface already consumes.
///
/// One refusal only: a record set carrying no [`Record::PlanPhase`] is an empty
/// plan — the store is born with the worktree, so the fix is to author a phase,
/// not to create a plan.
pub fn load_plan(apg_root: &Path, project: &str) -> anyhow::Result<Vec<Record>> {
    let worktree_root = project_apg_root(apg_root, project)?;
    let records = super::store::load_store(&worktree_root, project)?;
    if !records
        .iter()
        .any(|record| matches!(record, Record::PlanPhase { .. }))
    {
        anyhow::bail!(
            "no plan for project `{project}`: no plan phases under `{}` — author one with `apg plan phase add {project} <n> …`",
            specs::plan_store_dir(&worktree_root).display()
        );
    }
    Ok(records)
}

/// Writes the plan of the NAMED project into its own worktree store.
///
/// The worktree is resolved through [`project_apg_root`], and the record set is
/// handed to [`super::store::save_store`], so the store, its lock, its DB and
/// its membership guard all live in that worktree. It never writes a legacy
/// single-file `plans/<project>.jsonl` plan: the plans-tier companion that path
/// names carries feedback on plan targets only.
pub fn write_through(apg_root: &Path, project: &str, records: &[Record]) -> anyhow::Result<()> {
    write_through_with_durable(apg_root, project, records, false)
}

/// Like [`write_through`], but forwards `durable` to
/// [`super::store::save_store_with_durable`] so a durable caller waits behind
/// every earlier pending write's durable step.
pub fn write_through_with_durable(
    apg_root: &Path,
    project: &str,
    records: &[Record],
    durable: bool,
) -> anyhow::Result<()> {
    let project_root = project_apg_root(apg_root, project)?;
    super::store::save_store_with_durable(&project_root, project, records, durable)
}

/// The project a plan record set belongs to — the leading segment of a
/// plan-qualified FQN (`<project>/plan.phase-<n>`,
/// `<project>/plan.phase-<n>.task-<k>`, `<project>/feedback-<n>`). Any phase,
/// task or feedback record therefore names the project. Names the follow-up
/// `update`/`rm` commands in `plan_add_planned_at`'s refusal (that core takes
/// no separate `project` argument). A planned node's FQN is real code
/// (`/todo/app.ts`), never project-qualified, so it cannot supply the
/// segment; a slice with no qualified record reads `""`.
pub(crate) fn plan_project(records: &[Record]) -> String {
    records
        .iter()
        .find_map(|r| {
            let fqn = match r {
                Record::PlanPhase { fqn, .. }
                | Record::Task { fqn, .. }
                | Record::Feedback { fqn, .. } => fqn,
                Record::Reviews { from, .. } => from,
                _ => return None,
            };
            let (project, rest) = fqn.split_once('/')?;
            let qualified = rest.strip_prefix("plan.").is_some_and(|r| !r.is_empty())
                || rest
                    .strip_prefix("feedback-")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            (!project.is_empty() && qualified).then(|| project.to_string())
        })
        .unwrap_or_default()
}
