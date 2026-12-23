//! `apg review` — the closed, coordinator-mediated writer↔reviewer feedback
//! cycle (SPEC R25/R26). A reviewer attaches a `Feedback` (`open`); the owning
//! writer works it and returns an ACTIONED/WONT-FIX claim; the coordinator
//! performs the shallow claim-vs-change consistency check and then actions the
//! item (`actioned`); the reviewer then resolves (terminal) or rejects
//! (reopens). The writer cannot resolve and the reviewer cannot action —
//! enforced by tool permissions (R28), never by convention; the coordinator is
//! the only actor that runs `apg review action`.
//!
//! Feedback is **transient** (apg-projects SPEC §5): branch-lifecycle data,
//! never committed. Both halves of the relationship — the `Feedback` record
//! AND its `Reviews` edge — live under the gitignored `apg/.trans/`, in the
//! tier dir of the attached node: `.trans/plans/<project>.jsonl` for
//! plan-phase/task targets (the plan store itself), `.trans/<tier>/<project>
//! .jsonl` for the five tier mirrors (requirements/domain/solution/
//! implementation/global). Review state dies with the branch; the reviewed
//! nodes persist.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::artifacts::stamp::event::{StampEvent, record_event};
use crate::artifacts::stamp::fold::fold_events;
use crate::artifacts::stamp::identity::WorktreeContent;
use crate::artifacts::stamp::{relevant_set, store::StampStore};
use crate::artifacts::{self, ParsedArgs, node_fqn, parse_args};
use crate::git::{RepoStatusSource, StatusSource};
use crate::layers::Layer;
use crate::schema::Record;
use crate::specs;

/// The project of a project-scoped plan/review fqn (`<project>/plan.phase-01`,
/// `<project>/feedback-1`). Callers must already know the fqn is plan-family
/// (a feedback fqn, a plan-family FQN) — for arbitrary fqns use the DB to
/// discriminate code nodes first. Durable layer FQNs
/// (`<layer>.<type>.<name>`) carry no project and never reach this helper.
fn project_of(fqn: &str) -> Option<String> {
    fqn.split('/').next().map(|s| s.to_string())
}

/// The project of a bare `<project>/plan` feedback target, or `None` for every
/// other shape (a `<project>/plan.phase-<n>`/`.task-<k>` target included).
///
/// The plan is implicit and has no node in the graph — no `Record::Plan` and no
/// `Plan` table — so this one shape is recognised before the `node_label`
/// lookup and its existence proved through the plan store instead.
fn bare_plan_project(target: &str) -> Option<&str> {
    let (project, rest) = target.split_once('/')?;
    (!project.is_empty() && rest == "plan").then_some(project)
}

/// The plan phase a feedback target concerns: a phase FQN is its own phase, a
/// task FQN's phase is the FQN minus its `.task-<k>` suffix, and the implicit
/// plan (a bare `<project>/plan` target) names no single phase. `None` for every
/// other shape, so only a phase/task target ever reads the plan store.
fn feedback_target_phase<'a>(target: &'a str, project: &str) -> Option<&'a str> {
    let phase = target
        .rsplit_once(".task-")
        .map_or(target, |(phase, _)| phase);
    let n = phase.strip_prefix(project)?.strip_prefix("/plan.phase-")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(phase)
}

/// The latched plan phase a feedback target concerns: the phase FQN when the
/// target is a plan phase or one of its tasks and `plan` holds that phase with
/// its stored completion latch set (`completion: Some(true)`) — the
/// `domain.constraint.plan-complete-phase-is-immutable` predicate. Pure over
/// the target, project and plan records; `None` for a non-plan-family target
/// or an unlatched phase.
pub(crate) fn latched_phase_of_target<'a>(
    target: &'a str,
    project: &str,
    plan: &[Record],
) -> Option<&'a str> {
    let phase_fqn = feedback_target_phase(target, project)?;
    plan.iter()
        .any(|r| {
            matches!(
                r,
                Record::PlanPhase {
                    fqn,
                    completion: Some(true),
                    ..
                } if fqn.as_str() == phase_fqn
            )
        })
        .then_some(phase_fqn)
}

/// Refuse attaching a Feedback item to a latched phase or to one of its tasks:
/// a phase carrying its stored completion latch is complete (terminal)
/// (`domain.constraint.plan-complete-phase-is-immutable`), so no new review item
/// may land on it. The guard is per target phase, so an unlatched phase still
/// accepts one, and a target outside the plan family is never checked.
fn refuse_latched_feedback_target(
    apg_root: &Path,
    project: &str,
    target: &str,
) -> anyhow::Result<()> {
    if feedback_target_phase(target, project).is_none() {
        return Ok(());
    }
    let records = crate::plan_cmd::envelope::load_plan(apg_root, project)?;
    if let Some(phase_fqn) = latched_phase_of_target(target, project, &records) {
        anyhow::bail!(
            "review add on `{target}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so no Feedback may be attached to it or its tasks"
        );
    }
    Ok(())
}

/// The reject-on-latched-phase refusal: an `open` (reject) transition — which
/// reopens the item — is refused when the reviewed target is a plan phase
/// carrying its stored completion latch or one of its tasks, while a resolve
/// (which clears the item) and an action (which never clears one) stay
/// allowed. Pure over the status, target and plan records.
pub(crate) fn reject_on_latched_phase_refusal(
    fqn: &str,
    target: &str,
    project: &str,
    status: &str,
    plan: &[Record],
) -> anyhow::Result<()> {
    if status != "open" {
        return Ok(());
    }
    let Some(phase_fqn) = latched_phase_of_target(target, project, plan) else {
        return Ok(());
    };
    anyhow::bail!(
        "review reject `{fqn}` on `{target}` — `{phase_fqn}` is complete (terminal): its stored completion latch is set, so its Feedback may no longer be reopened"
    );
}

/// Whether a status transition reads the plan store for the resolve latch:
/// only a `resolved` transition on a plan-family target does. Pure over the
/// status, target and project — the caller loads the store only when true.
pub(crate) fn resolve_reads_plan_store(status: &str, target: &str, project: &str) -> bool {
    status == "resolved" && feedback_tier(target, project) == Layer::Plans
}

/// The resolve-latch decision: a resolve on a plan-family target latches a
/// phase when the plan store holds at least one phase (a phase-less store has
/// no phase to latch). Pure over the caller-supplied plan records.
pub(crate) fn resolve_latches_phase(
    status: &str,
    target: &str,
    project: &str,
    plan_store: &[Record],
) -> bool {
    resolve_reads_plan_store(status, target, project) && plan_store_has_phases(plan_store)
}

/// Whether the post-write resolve latch persists the plan store: the pre-write
/// resolve-latch decision fired and the folded status is `resolved`. Pure.
pub(crate) fn resolve_latch_applies(latches: bool, derived: &str) -> bool {
    latches && derived == "resolved"
}

/// The absent-target refusal message: `target` named beside the searched
/// project context (checkout root and branch), so it reads distinctly from the
/// project-context refusal, which fires earlier at the CLI. Pure over the
/// context values.
pub(crate) fn absent_target_refusal(
    target: &str,
    checkout_root: &Path,
    branch: Option<&str>,
) -> anyhow::Error {
    anyhow::anyhow!(
        "review target `{target}` does not exist in the graph searched at project root {} on branch `{}`",
        checkout_root.display(),
        branch.unwrap_or("<detached>")
    )
}

/// The refusal for a target that resolves to no graph node and no live plan:
/// name the searched project context beside the target, so it reads distinctly
/// from the project-context refusal, which fires earlier at the CLI.
fn absent_review_target(apg_root: &Path, target: &str) -> anyhow::Result<anyhow::Error> {
    let identity = crate::git::repo_identity(apg_root)?;
    Ok(absent_target_refusal(
        target,
        &identity.checkout_root,
        identity.branch.as_deref(),
    ))
}

fn require_apg_root() -> anyhow::Result<PathBuf> {
    let start = std::env::current_dir()?;
    specs::find_apg_root(&start)
        .ok_or_else(|| anyhow::anyhow!("no apg/ directory found from {}", start.display()))
}

/// The five `apg review` verbs, resolved purely from the argument slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewVerb {
    Add,
    Action,
    Resolve,
    Reject,
    List,
}

impl ReviewVerb {
    /// Whether the verb is a mutation that runs the dispatch-level
    /// project-context guard before any target or feedback-store resolution;
    /// the read `list` stays unguarded on main.
    pub(crate) fn requires_project_context(self) -> bool {
        !matches!(self, ReviewVerb::List)
    }

    /// The `(status, disposition)` pair a status verb hands to
    /// [`review_set`]/[`set_feedback`]: `action` → `actioned` with its claim
    /// disposition (`fixed`/`wont-fix`), `resolve` → `resolved` with no
    /// disposition, `reject` → `open` with `rejected`; `None` for the
    /// non-status verbs (`add`/`list`). Pure routing decision.
    pub(crate) fn lifecycle_transition(
        self,
        action_disposition: Option<&'static str>,
    ) -> Option<(&'static str, Option<&'static str>)> {
        match self {
            ReviewVerb::Action => action_disposition.map(|d| ("actioned", Some(d))),
            ReviewVerb::Resolve => Some(("resolved", None)),
            ReviewVerb::Reject => Some(("open", Some("rejected"))),
            _ => None,
        }
    }

    /// The `(status, disposition)` pair `resolve`/`reject` hand to
    /// [`review_set`] (`resolved` with no disposition; `open` with
    /// `rejected`); `None` for the other verbs. Pure routing decision.
    pub(crate) fn set_transition(self) -> Option<(&'static str, Option<&'static str>)> {
        match self {
            ReviewVerb::Resolve | ReviewVerb::Reject => self.lifecycle_transition(None),
            _ => None,
        }
    }
}

/// The disposition a coordinator's `review action` claim selects: `--fix` →
/// `fixed`, `--wont-fix` → `wont-fix`; neither flag refuses. Pure over the
/// two flag-presence booleans.
pub(crate) fn action_disposition(fix: bool, wont_fix: bool) -> anyhow::Result<&'static str> {
    if fix {
        Ok("fixed")
    } else if wont_fix {
        Ok("wont-fix")
    } else {
        anyhow::bail!("action requires --fix or --wont-fix")
    }
}

/// The pure `apg review` dispatch decision over the argument slice: an empty
/// slice refuses with the usage naming the five verbs (`add|action|resolve|
/// reject|list`), an unknown first token refuses naming the verb, and each
/// known verb resolves to its [`ReviewVerb`].
pub(crate) fn review_dispatch(args: &[String]) -> anyhow::Result<ReviewVerb> {
    let Some(sub) = args.first().map(|s| s.as_str()) else {
        anyhow::bail!("usage: apg review <add|action|resolve|reject|list> … [--durable]");
    };
    match sub {
        "add" => Ok(ReviewVerb::Add),
        "action" => Ok(ReviewVerb::Action),
        "resolve" => Ok(ReviewVerb::Resolve),
        "reject" => Ok(ReviewVerb::Reject),
        "list" => Ok(ReviewVerb::List),
        other => anyhow::bail!("unknown apg review subcommand: {other}"),
    }
}

/// `apg review <add|action|resolve|reject|list> … [--durable]` — every verb in
/// the review family accepts `--durable` (boolean, default false). This
/// dispatcher hands `&args[1..]` unchanged to each subcommand wrapper, and the
/// wrapper parses `--durable` itself.
pub fn cmd_review(args: &[String]) -> anyhow::Result<()> {
    let verb = review_dispatch(args)?;
    // Every mutating verb is a project-context act (R3). The guard runs
    // BEFORE any subcommand argument, target or feedback-store resolution,
    // so an absent context refuses as such — never as an absent target. A
    // read is never a mutation place: `list` stays legal on main.
    if verb.requires_project_context() {
        let apg_root = require_apg_root()?;
        crate::git::require_project_context(&apg_root)?;
    }
    match verb {
        ReviewVerb::List => review_list(&args[1..]),
        ReviewVerb::Add => review_add(&args[1..]),
        ReviewVerb::Action => review_action(&args[1..]),
        ReviewVerb::Resolve | ReviewVerb::Reject => {
            let (status, disposition) = verb
                .set_transition()
                .expect("resolve/reject carry a set transition");
            review_set(&args[1..], status, disposition.map(str::to_string))
        }
    }
}

/// `apg review add <target-fqn> --body … [--kind …] [--project <p>]
/// [--checks <invariant-fqn>]* [--durable]` — attach a `Feedback` (`open`) to a
/// review-filable target: a located code node (Module/File/Struct/Function),
/// a durable layer node (`<layer>.<type>.<name>`), a plan-family node
/// (`<project>/plan`, `<project>/plan.phase-<n>` or
/// `<project>/plan.phase-<n>.task-<k>`), or an Agent definition
/// (`agent.<stem>`, its `.opencode/agents/<stem>.md` file). Planned code
/// nodes, `Feedback` nodes and `UnresolvedTarget`s are refused by
/// `feedback_target_sha`, naming their class and reason. Routing (SPEC §5):
/// both halves land in the `.trans` tier mirror of the attached node —
/// plan-family targets in `.trans/plans/<project>.jsonl` (the plan store),
/// durable/code/Agent targets in `.trans/<tier>/<project>.jsonl`. Code and
/// durable-layer targets (whose FQNs carry no project prefix) need an
/// explicit `--project`; plan-family targets derive it from their FQN.
/// `--durable` (boolean, default false) requests the durable barrier for the
/// mirror write.
fn review_add(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    if p.positional.is_empty() {
        anyhow::bail!(
            "usage: apg review add <target-fqn> --body … [--kind …] [--project <p>] [--checks <invariant-fqn>]* [--durable]\n       \
             <target-fqn> is a review-filable target: located code (Module/File/Struct/Function), a durable layer node \
             (<layer>.<type>.<name>), a plan-family node (<project>/plan, <project>/plan.phase-<n>, \
             <project>/plan.phase-<n>.task-<k>), or an Agent definition (agent.<stem>); planned code nodes, \
             Feedback nodes and UnresolvedTargets are refused"
        );
    }
    if p.get("body").is_none() {
        anyhow::bail!("review add requires --body");
    }
    let apg_root = require_apg_root()?;
    apply_review_add(&apg_root, &p)
}

/// Core of `review add`, split from the CLI wrapper so tests can drive it
/// against a fixture root (the `apply_invariant_add` pattern).
///
/// Public so the e2e crates reach it as
/// `apg::review_cmd::apply_review_add`.
pub fn apply_review_add(apg_root: &Path, p: &ParsedArgs) -> anyhow::Result<()> {
    let target = p.positional.first().expect("review add requires a target");
    let body = p.get("body").expect("review add requires --body");
    // R26 accepts `--kind`; the Feedback record has no kind column, so it is
    // accepted for CLI compatibility and ignored.
    let _ = p.get("kind");
    // Durable mirror write: `--durable` returns once the mirror write's durable
    // step completes; absent/false keeps the transient write.
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };

    // Discriminate a code target from an authored (durable/plan) target. Every
    // target but one is resolved by its DB node label: code nodes (Module/
    // Struct/Function/File/UnresolvedTarget) need an explicit `--project`;
    // plan-phase/task targets (`<project>/plan.phase-…`) derive the project
    // from their FQN's first segment; durable layer nodes
    // (`<layer>.<type>.<name>` — no project prefix, the old `<project>/spec.*`
    // vocabulary is gone) also need an explicit `--project` to route the
    // feedback's `<project>/feedback-<n>` fqn.
    //
    // The bare `<project>/plan` target is the exception: the plan is implicit
    // and has no node in the graph, so it is recognised before the label
    // lookup and its existence proved through the named project's plan store.
    //
    // The target's node label is read over the worktree's live session (a
    // `query` request; no database handle is opened here). The pure
    // `classify_filable_target` decision turns the labels and FQN shape into
    // the target's filable class, project and tier.
    let labels: BTreeSet<String> = if let Some(plan_project) = bare_plan_project(target) {
        // `load_plan` resolves the named project and requires a `PlanPhase`, so
        // a ghost project's (or a phase-less store's) bare target still refuses
        // as absent. The bare plan has no graph node, so no label lookup runs.
        if crate::plan_cmd::envelope::load_plan(apg_root, plan_project).is_err() {
            return Err(absent_review_target(apg_root, target)?);
        }
        BTreeSet::new()
    } else {
        // Resolve the target's node labels over the worktree's live session,
        // keeping the old `node_label` verdict: the first label in schema order
        // that holds the FQN.
        let fqn = artifacts::db::lit(target);
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({
                "cypher": format!("MATCH (n) WHERE n.fqn = {fqn} RETURN label(n) AS label")
            }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        let mut labels: BTreeSet<String> = BTreeSet::new();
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
        labels
    };
    let (project, tier) =
        match classify_filable_target(target, &labels, p.get("project").as_deref())? {
            FilableTarget::Absent => return Err(absent_review_target(apg_root, target)?),
            FilableTarget::Code { project, tier }
            | FilableTarget::DurableLayer { project, tier }
            | FilableTarget::PlanFamily { project, tier }
            | FilableTarget::Agent { project, tier } => (project, tier),
        };

    // A phase carrying its stored completion latch is terminal
    // (`domain.constraint.plan-complete-phase-is-immutable`): no review item may
    // be attached to it or to one of its tasks.
    refuse_latched_feedback_target(apg_root, &project, target)?;

    // File the item against the reviewed target's current content identity: the
    // sha its relevant set folds, resolved through the one pure feedback
    // resolver (the same fold a stamp names). A durable layer node is its own
    // node file, so it needs no graph map; scanned code and a plan target's
    // touched-file resolution read the branch FQN→path map over the handle-free
    // live session request (`relevant_set::branch_code_paths_at`, no
    // `ArtifactDb::open_read_only` for that map). The graph facts the pure
    // resolver needs — the target's classification, its located Agent path,
    // the repo-relative plan-store file list and the plan store's bytes — are
    // gathered here at the call site.
    let sha = {
        let repo = git2::Repository::discover(apg_root).map_err(|e| {
            anyhow::anyhow!(
                "review: discovering the repository for `{}`: {e}",
                apg_root.display()
            )
        })?;
        let status = RepoStatusSource::scan(&repo).capture().ok_or_else(|| {
            anyhow::anyhow!(
                "review: capturing the worktree status for `{}` failed",
                apg_root.display()
            )
        })?;
        let content = WorktreeContent {
            repo: &repo,
            status: &status,
        };
        let code_paths = if crate::layers::parse_fqn(target).is_ok() {
            BTreeMap::new()
        } else {
            relevant_set::branch_code_paths_at(apg_root)?
        };
        let plan_files: Vec<String> = {
            let workdir = repo.workdir().ok_or_else(|| {
                anyhow::anyhow!("feedback: repository for target `{target}` has no working tree")
            })?;
            specs::plan_files(apg_root)
                .iter()
                .map(|path| crate::cache::rel_path_of(workdir, path.to_string_lossy().as_ref()))
                .collect()
        };
        let target_classification = relevant_set::feedback_target_classification(apg_root, target);
        let agent_path = if target.starts_with("agent.") && !code_paths.contains_key(target) {
            let mut found = None;
            for row in relevant_set::session_query_rows(
                apg_root,
                &format!(
                    "MATCH (n:Agent {{fqn: {}}}) RETURN n.path AS path",
                    crate::artifacts::db::lit(target)
                ),
            )? {
                let path = relevant_set::session_cell(&row, "path");
                if !path.is_empty() {
                    found = Some(path);
                }
            }
            found
        } else {
            None
        };
        let plan_store = if target.starts_with(&format!("{project}/plan")) {
            WorktreeContent::plan_store_bytes(apg_root, &project)
        } else {
            None
        };
        relevant_set::feedback_target_sha(
            target,
            apg_root,
            &project,
            &content,
            &code_paths,
            target_classification,
            agent_path.as_deref(),
            &plan_files,
            plan_store.as_deref(),
        )?
    };

    let fqn = next_feedback_fqn(&project, &transient_feedback_records(apg_root, &project)?);
    let rec = Record::Feedback {
        fqn: fqn.clone(),
        body,
        status: "open".to_string(),
        disposition: String::new(),
    };
    let edge = Record::Reviews {
        from: fqn.clone(),
        to: target.to_string(),
    };

    // Both halves of the relationship land in `.trans` — the tier mirror of
    // the attached node (SPEC §5). Nothing here ever touches committed node
    // files, `apg/specs/`, or `apg/notes/`.
    let file = write_transient_feedback(apg_root, &project, tier, &[rec, edge], durable)?;

    // Append the `feedback-opened` event naming the filing sha through the one
    // typed append entry point, inside the existing durable-write critical
    // section (`StampStore::append` takes the same flock). The log carries the
    // sha the item was filed against; the transient mirror above stays the
    // query surface.
    let store = StampStore::create(apg_root)?;
    record_event(&store, &feedback_opened_event(&sha, &fqn))?;
    println!(
        "Attached {fqn} (open) → {target} (mirror: {})",
        file.display()
    );
    Ok(())
}

/// The pure filable-target classification of one review target: its filable
/// class together with the project whose review state it files into and the
/// transient tier mirror it routes to, or an absent target (no graph label and
/// no implicit bare-plan shape — the caller raises the searched-context
/// refusal). Decided from the target's graph labels and FQN shape alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FilableTarget {
    Code { project: String, tier: Layer },
    DurableLayer { project: String, tier: Layer },
    PlanFamily { project: String, tier: Layer },
    Agent { project: String, tier: Layer },
    Absent,
}

/// Decide a review target's filable class, project and tier from its graph
/// labels and FQN shape alone — no filesystem, database or git I/O.
///
/// `labels` are the graph labels holding the target's FQN; `project` is the
/// explicit `--project` value. A bare `<project>/plan` target has no graph node
/// (the plan is implicit) and is recognised first from its shape as
/// plan-family. Otherwise the first matching label in schema order decides:
/// - a code label (Module/Struct/Function/File/UnresolvedTarget) needs
///   `--project` and routes to the Implementation mirror;
/// - a non-code target whose FQN carries a `/` is plan-family and derives its
///   project from the FQN's first segment;
/// - a non-code target without a `/` is an Agent definition (`agent.<stem>`)
///   or a durable layer node, needs `--project` and routes by
///   [`feedback_tier`].
pub(crate) fn classify_filable_target(
    target: &str,
    labels: &BTreeSet<String>,
    project: Option<&str>,
) -> anyhow::Result<FilableTarget> {
    if let Some(plan_project) = bare_plan_project(target) {
        return Ok(FilableTarget::PlanFamily {
            project: plan_project.to_string(),
            tier: feedback_tier(target, plan_project),
        });
    }
    let label = crate::load::node_labels()
        .iter()
        .copied()
        .find(|l| labels.contains(*l));
    let Some(label) = label else {
        return Ok(FilableTarget::Absent);
    };
    if crate::load::is_code_label(label) {
        let proj = project.ok_or_else(|| {
            anyhow::anyhow!(
                "target `{target}` is a code node — pass --project <p> for code-target reviews"
            )
        })?;
        return Ok(FilableTarget::Code {
            project: proj.to_string(),
            tier: Layer::Implementation,
        });
    }
    if target.contains('/') {
        let proj = project_of(target).ok_or_else(|| {
            anyhow::anyhow!("target `{target}` is a spec/plan node without a project prefix")
        })?;
        let tier = feedback_tier(target, &proj);
        return Ok(FilableTarget::PlanFamily {
            project: proj,
            tier,
        });
    }
    let proj = project
        .ok_or_else(|| {
            anyhow::anyhow!(
                "target `{target}` is a durable layer node without a project prefix — pass --project <p> for durable-node reviews"
            )
        })?
        .to_string();
    let tier = feedback_tier(target, &proj);
    if label == "Agent" || target.starts_with("agent.") {
        Ok(FilableTarget::Agent {
            project: proj,
            tier,
        })
    } else {
        Ok(FilableTarget::DurableLayer {
            project: proj,
            tier,
        })
    }
}

/// The tier a feedback target routes to (SPEC §5), for the four review-filable
/// target classes [`relevant_set::feedback_target_sha`] accepts: a plan-family
/// FQN (`<project>/plan…` — plan, phase, task) → Plans, whose `.trans` dir is
/// the plan store itself; a durable node FQN with a layer prefix
/// (`requirements.`/`domain.`/`solution.`/`implementation.`/`global.`) → that
/// layer's tier mirror; a located code node and an Agent definition
/// (`agent.<stem>`, its `.opencode/agents/<stem>.md` file) → Global. Planned
/// code nodes, `Feedback` nodes and `UnresolvedTarget`s are not review-filable
/// and are refused by `feedback_target_sha` before routing, naming the class
/// and reason.
pub(crate) fn feedback_tier(target: &str, project: &str) -> Layer {
    if target.starts_with(&format!("{project}/plan")) {
        return Layer::Plans;
    }
    for layer in [
        Layer::Requirements,
        Layer::Domain,
        Layer::Solution,
        Layer::Implementation,
        Layer::Global,
    ] {
        if target.starts_with(&format!("{}.", layer.layer_dir())) {
            return layer;
        }
    }
    Layer::Global
}

/// Route one feedback + Reviews pair into the transient mirror for the
/// attached node's tier (SPEC §5): `apg/.trans/plans/<project>.jsonl` for
/// plan-family targets, `apg/.trans/<tier>/<project>.jsonl` for the five
/// tier mirrors. Both halves of the relationship — the `Feedback` record AND
/// the `Reviews` edge — live in `.trans`; never in committed node files,
/// never in `apg/specs/` or `apg/notes/` (and `.trans` is gitignored and
/// transient, so the mirror write never commits — the durable-commit path
/// handles only `apg/layers/**`, never review state). Returns the mirror path
/// written.
///
/// **Commit-then-project**: the mirror write lands FIRST
/// (via `write_jsonl_and_reingest_with_durable`, with `durable` forwarded) and
/// the exact projection delta is applied only after it, so the newly attached
/// Feedback is immediately queryable by a separate `apg query` process with no
/// scan. The delta is computed inside the funnel — this caller never threads a
/// delete set.
fn write_transient_feedback(
    apg_root: &Path,
    project: &str,
    tier: Layer,
    records: &[Record],
    durable: bool,
) -> anyhow::Result<PathBuf> {
    let file = specs::transient_feedback_path(apg_root, project, tier);
    let mut existing = if file.exists() {
        specs::read_jsonl(&file)?
    } else {
        Vec::new()
    };
    existing.extend_from_slice(records);
    artifacts::write_jsonl_and_reingest_with_durable(apg_root, &file, project, &existing, durable)?;
    Ok(file)
}

/// The transient records of the named project across its six transient files —
/// the plan store plus the five tier mirrors — in file order.
fn transient_feedback_records(apg_root: &Path, project: &str) -> anyhow::Result<Vec<Record>> {
    let mut records = Vec::new();
    for file in specs::project_transient_files(apg_root, project) {
        if file.exists() {
            records.extend(specs::read_jsonl(&file)?);
        }
    }
    Ok(records)
}

/// The next free `feedback-<n>` across the project's transient records as the
/// new item's `<project>/feedback-<n>` FQN. Feedback FQNs share one namespace
/// regardless of which mirror a review routes to; numbering per-file would give
/// two reviews the same FQN and the re-ingest would collapse them into one
/// Feedback node with both edges. The namespace starts at `feedback-1` even
/// when no transient record exists yet, matching `artifacts::next_free`, which
/// returns 1 for an empty record set. Pure over the records.
pub(crate) fn next_feedback_fqn(project: &str, records: &[Record]) -> String {
    format!(
        "{project}/feedback-{}",
        artifacts::next_free(records, "feedback")
    )
}

/// The `feedback-opened` event for a newly attached item, naming the target's
/// current content sha and the new `<project>/feedback-<n>` FQN. Pure.
pub(crate) fn feedback_opened_event(sha: &str, feedback: &str) -> StampEvent {
    StampEvent::FeedbackOpened {
        sha: sha.to_string(),
        feedback: feedback.to_string(),
    }
}

/// The transition event for a status verb: `actioned` → `FeedbackActioned`,
/// `resolved` → `FeedbackResolved`, `open` (reject) → `FeedbackRejected`,
/// each naming the current target `sha` and the item's `feedback` FQN; any
/// other status refuses. Pure.
pub(crate) fn feedback_transition_event(
    status: &str,
    sha: &str,
    feedback: &str,
) -> anyhow::Result<StampEvent> {
    Ok(match status {
        "actioned" => StampEvent::FeedbackActioned {
            sha: sha.to_string(),
            feedback: feedback.to_string(),
        },
        "resolved" => StampEvent::FeedbackResolved {
            sha: sha.to_string(),
            feedback: feedback.to_string(),
        },
        "open" => StampEvent::FeedbackRejected {
            sha: sha.to_string(),
            feedback: feedback.to_string(),
        },
        other => anyhow::bail!("unknown feedback status `{other}`"),
    })
}

/// The feedback status folded from the appended event stream for `fqn`, naming
/// the requested status only when the item has no `feedback-opened` event (a
/// mirror seeded outside the event path). Pure over the events.
pub(crate) fn folded_feedback_status(
    events: &[(u64, StampEvent)],
    fqn: &str,
    requested: &str,
) -> String {
    fold_events(events, &[fqn.to_string()])
        .feedback
        .get(fqn)
        .map(|(s, _)| s.clone())
        // An item with no `feedback-opened` event has no folded status — a
        // mirror seeded outside the event path — so the requested status is
        // the only authority there.
        .unwrap_or_else(|| requested.to_string())
}

/// `apg review action <feedback-fqn> --fix|--wont-fix [--note …] [--durable]`
/// — the coordinator actions the item (`actioned`, disposition set) after the
/// owning writer returns an ACTIONED/WONT-FIX claim and the shallow
/// claim-vs-change consistency check passes; reviewers never action.
/// `--durable` (boolean, default false) requests the durable barrier for the
/// mirror write.
fn review_action(args: &[String]) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(fqn) = p.positional.first() else {
        anyhow::bail!(
            "usage: apg review action <feedback-fqn> --fix|--wont-fix [--note …] [--durable]"
        );
    };
    let disposition = action_disposition(p.has("fix"), p.has("wont-fix"))?;
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    let (status, disposition) = ReviewVerb::Action
        .lifecycle_transition(Some(disposition))
        .expect("action carries a set transition");
    set_feedback(
        fqn,
        status,
        disposition.map(str::to_string),
        p.get("note"),
        durable,
    )
}

/// `apg review resolve <feedback-fqn> [--durable]` / `reject <feedback-fqn>
/// [--durable]` — the reviewer accepts (`resolved`, terminal) or rejects the
/// action (back to `open`, disposition `rejected`). `--durable` (boolean,
/// default false) requests the durable barrier for the mirror write.
fn review_set(args: &[String], status: &str, disposition: Option<String>) -> anyhow::Result<()> {
    let p = parse_args(args);
    let Some(fqn) = p.positional.first() else {
        anyhow::bail!(
            "usage: apg review {} <feedback-fqn> [--durable]",
            if status == "resolved" {
                "resolve"
            } else {
                "reject"
            }
        );
    };
    let durable = match p.get("durable") {
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
        None => p.has("durable"),
    };
    set_feedback(fqn, status, disposition, None, durable)
}

/// Locates the transient file a feedback fqn lives in (the plan store or one
/// of the five tier mirrors) and updates its status/disposition, write-through.
fn set_feedback(
    fqn: &str,
    status: &str,
    disposition: Option<String>,
    _note: Option<String>,
    durable: bool,
) -> anyhow::Result<()> {
    let project = project_of(fqn)
        .ok_or_else(|| anyhow::anyhow!("feedback fqn `{fqn}` must be `<project>/feedback-<n>`"))?;
    let apg_root = require_apg_root()?;
    set_feedback_at_with_durable(&apg_root, fqn, &project, status, disposition, durable)
}

/// Core of `set_feedback`: update a feedback node's status/disposition in the
/// transient file that carries it (the plan store or one of the five tier
/// mirrors), write-through.
///
/// Under `global.constraint.feedback-follows-its-target`, a Feedback dies with
/// its target: an explicit removal deletes the item and its `Reviews` edge in
/// the same operation, and a scan — whole-tree or restricted — deletes it when
/// a source deletion or rename takes its target out. A status update therefore
/// applies only to an item still present in the transient record set — the
/// `!found` bail below is that enforcement.
///
/// **The event log is the authority**: the transition is appended as the
/// matching [`StampEvent`] variant (`feedback-actioned` / `feedback-resolved` /
/// `feedback-rejected`) naming the reviewed target's **current** content sha,
/// resolved through the one shared [`relevant_set::feedback_target_sha`] fold
/// `review add` files against. The mirror's status is then read back out of that
/// event stream through [`fold_events`], so a rejection reopens the item exactly
/// as the fold says rather than by the verb's name alone.
///
/// **Commit-then-project**: the event append lands first, then the mutated
/// mirror (via `write_jsonl_and_reingest`) and the exact projection delta —
/// including the changed Feedback FQN — is applied, so an actioned/resolved
/// status is immediately queryable by a separate `apg query` process with no
/// scan. The delta is computed inside the funnel.
///
/// **The latched phase freezes its items**: a reject — which reopens the item —
/// is refused when the reviewed target is a phase carrying its stored
/// completion latch or one of its tasks, while a resolve (which clears the
/// blocking item) and an action (which never clears one) stay allowed. A
/// resolve of a **plan-family feedback target** (the plan itself or one of its
/// phases/tasks) then loads that plan store and persists the derived latch
/// through its one write in the same invocation, so resolving the last
/// blocking item latches the phase immediately. Whether there is a plan to
/// latch is read **before** the event append and the mirror write, so no
/// refusal can land after the resolution is persisted: a plan-family target
/// whose store holds no phase — the bare `<project>/plan` item a `plan rm …
/// --force` cascade leaves behind, since it removes only a departing
/// phase/task/planned target's items — has no phase to latch and writes
/// nothing to the plan store, while any other target never touches it.
///
/// Public so the e2e crates reach it as
/// `apg::review_cmd::set_feedback_at`.
pub fn set_feedback_at(
    apg_root: &Path,
    fqn: &str,
    project: &str,
    status: &str,
    disposition: Option<String>,
) -> anyhow::Result<()> {
    set_feedback_at_with_durable(apg_root, fqn, project, status, disposition, false)
}

/// The durable-aware core of [`set_feedback_at`]: identical semantics, with
/// `durable` forwarded to [`artifacts::write_jsonl_and_reingest_with_durable`].
pub fn set_feedback_at_with_durable(
    apg_root: &Path,
    fqn: &str,
    project: &str,
    status: &str,
    disposition: Option<String>,
    durable: bool,
) -> anyhow::Result<()> {
    let candidates = specs::project_transient_files(apg_root, project);
    let mut file: Option<PathBuf> = None;
    for c in &candidates {
        if c.exists()
            && specs::read_jsonl(c)?
                .iter()
                .any(|r| node_fqn(r) == Some(fqn))
        {
            file = Some(c.clone());
            break;
        }
    }
    let Some(file) = file else {
        // Name the searched project context beside the feedback fqn (the
        // malformed-fqn and `!found` bails below are not genuine absence).
        let identity = crate::git::repo_identity(apg_root)?;
        anyhow::bail!(
            "feedback `{fqn}` not found in {project}'s transient plan store or feedback mirrors searched at project root {} on branch `{}`",
            identity.checkout_root.display(),
            identity.branch.as_deref().unwrap_or("<detached>")
        );
    };
    let mut records = specs::read_jsonl(&file)?;

    // The item's reviewed target is its one `Reviews` half — the same identity
    // `review add` filed against, read from the record set that owns the pair.
    let target = records
        .iter()
        .find_map(|r| match r {
            Record::Reviews { from, to } if from == fqn => Some(to.clone()),
            _ => None,
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "feedback `{fqn}` carries no Reviews edge naming its reviewed target — there is no target to sha"
            )
        })?;

    // A phase carrying its stored completion latch is complete (terminal)
    // (`domain.constraint.plan-complete-phase-is-immutable`), so its review
    // items are frozen: a reject — which reopens the item — is refused, while a
    // resolve (which clears the item) and an action (which never clears a
    // blocking one) stay allowed.
    if status == "open" && feedback_target_phase(&target, project).is_some() {
        let plan = crate::plan_cmd::envelope::load_plan(apg_root, project)?;
        reject_on_latched_phase_refusal(fqn, &target, project, status, &plan)?;
    }

    // The event names the target's *current* content identity, resolved through
    // the same pure fold `review add` files against. A durable layer node is
    // its own node file; scanned code and a plan target's touched-file set read
    // the branch FQN→path map over the handle-free live session request
    // (`relevant_set::branch_code_paths_at`, no `ArtifactDb::open_read_only` for
    // that map). The graph facts the pure resolver needs — the target's
    // classification, its located Agent path, the repo-relative plan-store file
    // list and the plan store's bytes — are gathered here at the call site.
    let sha = {
        let repo = git2::Repository::discover(apg_root).map_err(|e| {
            anyhow::anyhow!(
                "review: discovering the repository for `{}`: {e}",
                apg_root.display()
            )
        })?;
        let captured = RepoStatusSource::scan(&repo).capture().ok_or_else(|| {
            anyhow::anyhow!(
                "review: capturing the worktree status for `{}` failed",
                apg_root.display()
            )
        })?;
        let content = WorktreeContent {
            repo: &repo,
            status: &captured,
        };
        let code_paths = if crate::layers::parse_fqn(&target).is_ok() {
            BTreeMap::new()
        } else {
            relevant_set::branch_code_paths_at(apg_root)?
        };
        let plan_files: Vec<String> = {
            let workdir = repo.workdir().ok_or_else(|| {
                anyhow::anyhow!("feedback: repository for target `{target}` has no working tree")
            })?;
            specs::plan_files(apg_root)
                .iter()
                .map(|path| crate::cache::rel_path_of(workdir, path.to_string_lossy().as_ref()))
                .collect()
        };
        let target_classification = relevant_set::feedback_target_classification(apg_root, &target);
        let agent_path = if target.starts_with("agent.") && !code_paths.contains_key(&target) {
            let mut found = None;
            for row in relevant_set::session_query_rows(
                apg_root,
                &format!(
                    "MATCH (n:Agent {{fqn: {}}}) RETURN n.path AS path",
                    crate::artifacts::db::lit(&target)
                ),
            )? {
                let path = relevant_set::session_cell(&row, "path");
                if !path.is_empty() {
                    found = Some(path);
                }
            }
            found
        } else {
            None
        };
        let plan_store = if target.starts_with(&format!("{project}/plan")) {
            WorktreeContent::plan_store_bytes(apg_root, project)
        } else {
            None
        };
        relevant_set::feedback_target_sha(
            &target,
            apg_root,
            project,
            &content,
            &code_paths,
            target_classification,
            agent_path.as_deref(),
            &plan_files,
            plan_store.as_deref(),
        )?
    };

    // Whether this resolve must latch its plan's phase is read BEFORE anything
    // is persisted, so a refusal can never follow the event append: a
    // plan-family target whose store holds no phase has no phase to latch and
    // persists nothing.
    let latches = if resolve_reads_plan_store(status, &target, project) {
        let plan_store = crate::plan_cmd::store::load_store(apg_root, project)?;
        resolve_latches_phase(status, &target, project, &plan_store)
    } else {
        false
    };

    // Append the transition through the one typed append entry point, then read
    // the item's status back out of the log: the requested verb is only the
    // event's input, the fold is the state. The store handle is scoped to this
    // block so it drops before the mirror write and the latched plan write-through
    // below, which may reach the same stamp log.
    let event = feedback_transition_event(status, &sha, fqn)?;
    let derived = {
        let store = StampStore::create(apg_root)?;
        record_event(&store, &event)?;
        let events: Vec<(u64, StampEvent)> = store.events()?;
        folded_feedback_status(&events, fqn, status)
    };

    let mut found = false;
    for r in &mut records {
        match r {
            Record::Feedback {
                fqn: f,
                status: s,
                disposition: d,
                ..
            } if f == fqn => {
                *s = derived.clone();
                if let Some(new_d) = &disposition {
                    *d = new_d.clone();
                }
                found = true;
            }
            _ => {}
        }
    }
    if !found {
        anyhow::bail!("feedback `{fqn}` not found");
    }
    artifacts::write_jsonl_and_reingest_with_durable(apg_root, &file, project, &records, durable)?;

    // A resolve leaves the blocking set, so the phase it reviewed may now
    // derive complete: the same invocation re-derives the latch by loading the
    // plan store (the mirror write above is already on disk) and persisting it
    // through the store's one write. Gated on the pre-write read above, so a
    // plan-family target with no phase — and any other target — never touches
    // the plan store.
    if resolve_latch_applies(latches, &derived) {
        let plan = crate::plan_cmd::envelope::load_plan(apg_root, project)?;
        crate::plan_cmd::envelope::write_through(apg_root, project, &plan)?;
    }

    println!(
        "Feedback {fqn} → {derived}{}",
        disposition.map(|d| format!(" ({d})")).unwrap_or_default()
    );
    Ok(())
}

/// The prune of `global.constraint.feedback-follows-its-target`: a Feedback
/// dies with its target. Every Feedback whose `Reviews` edge targets a member
/// of `departed` is removed together with that edge, and every other record is
/// kept (a Feedback reviewing a still-present target keeps its item and its
/// edge) — a restricted scan's delta records the departed FQNs it saw go, so it
/// prunes the same way. Pure list logic over the caller-supplied records;
/// returns the kept records and the deleted Feedback count.
pub fn prune_feedback_for_departed_targets(
    records: &[Record],
    departed: &BTreeSet<String>,
) -> (Vec<Record>, usize) {
    let feedback: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Feedback { fqn, .. } => Some(fqn.as_str()),
            _ => None,
        })
        .collect();
    let doomed: BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Reviews { from, to }
                if departed.contains(to) && feedback.contains(from.as_str()) =>
            {
                Some(from.as_str())
            }
            _ => None,
        })
        .collect();
    let kept = records
        .iter()
        .filter(|r| match r {
            Record::Feedback { fqn, .. } => !doomed.contains(fqn.as_str()),
            Record::Reviews { from, .. } => !doomed.contains(from.as_str()),
            _ => true,
        })
        .cloned()
        .collect();
    (kept, doomed.len())
}

/// One rendered `review list` row: a `Feedback` record's fqn, status and
/// disposition beside its reviewed target (the `Reviews` edge's destination;
/// `None` when the record set carries no edge from the item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewListRow {
    pub fqn: String,
    pub status: String,
    pub disposition: String,
    pub target: Option<String>,
}

/// Selects the `review list` rows from a transient record set: every
/// `Feedback` record paired with its `Reviews` edge's target, filtered to
/// `target_filter` when one is named (an item with no `Reviews` edge never
/// matches a named target). Pure over the records.
pub(crate) fn review_list_rows(
    records: &[Record],
    target_filter: Option<&str>,
) -> Vec<ReviewListRow> {
    records
        .iter()
        .filter_map(|r| match r {
            Record::Feedback {
                fqn,
                status,
                disposition,
                ..
            } => {
                let target = records.iter().find_map(|e| match e {
                    Record::Reviews { from, to } if from == fqn => Some(to.as_str()),
                    _ => None,
                });
                if target_filter.is_some_and(|t| Some(t) != target) {
                    return None;
                }
                Some(ReviewListRow {
                    fqn: fqn.clone(),
                    status: status.clone(),
                    disposition: disposition.clone(),
                    target: target.map(str::to_string),
                })
            }
            _ => None,
        })
        .collect()
}

/// Whether the plan store record set proves the implicit `<project>/plan`
/// exists: it carries at least one `PlanPhase`. Pure over the records.
pub(crate) fn plan_store_has_phases(records: &[Record]) -> bool {
    records
        .iter()
        .any(|r| matches!(r, Record::PlanPhase { .. }))
}

/// The unique reviewed targets a `review list` read must resolve through the
/// graph: every row target except the bare `<project>/plan` while the plan
/// store proves it (the plan has no graph node). Pure over the rows.
pub(crate) fn review_list_targets_to_resolve<'a>(
    rows: &'a [ReviewListRow],
    bare_plan: &str,
    plan_store_has_phases: bool,
) -> BTreeSet<&'a str> {
    rows.iter()
        .filter_map(|row| row.target.as_deref())
        .filter(|target| !(*target == bare_plan && plan_store_has_phases))
        .collect()
}

/// The reviewed-target cell of a `review list` row: `(no target)` for a
/// Feedback carrying no `Reviews` edge; the bare `<project>/plan` target as
/// itself while the plan store carries a phase (the plan has no graph node); a
/// target in `present`; and `<target> (removed target)` for any other target
/// the graph no longer holds. Pure over the decision inputs.
pub(crate) fn review_target_display(
    target: Option<&str>,
    bare_plan: &str,
    plan_store_has_phases: bool,
    present: &BTreeSet<String>,
) -> String {
    match target {
        None => "(no target)".to_string(),
        Some(target) if target == bare_plan && plan_store_has_phases => target.to_string(),
        Some(target) if present.contains(target) => target.to_string(),
        Some(target) => format!("{target} (removed target)"),
    }
}

/// `apg review list [<target-fqn>]` — list every Feedback in the current
/// project's **authoritative transient record set**, by status (global
/// constraint `feedback-follows-its-target`).
///
/// A Feedback dies with its target: an explicit removal deletes the item and
/// its `Reviews` edge in the same operation, and a scan — whole-tree or
/// restricted — deletes it when a source deletion or rename takes its target
/// out. This list therefore reports the **surviving** transient records —
/// including one retained for a reason the law does not police (an out-of-band
/// target removal or the crash window) — each with its status and disposition.
///
/// The record set — `.trans/plans/<project>.jsonl` (the plan store) plus the
/// five `.trans/<tier>/<project>.jsonl` tier mirrors ([`specs::
/// project_transient_files`]) — carries every surviving Feedback item and its
/// reviewed-target reference. A project's review state is branch-local, so the
/// current worktree's branch is the project whose set this reads. With
/// `APG_PROJECT` present the read lists the registered worktree's review state
/// (its store root, its project key and its database); with the binding absent
/// it is the cwd-resolved checkout, unchanged.
///
/// The branch DB's `Feedback`/`Reviews` projection is only a derived
/// read-model: it keeps a Reviews edge while the reviewed target resolves and
/// drops it once the target is gone. Reading the records keeps a retained item
/// visible; a target absent from the layer store and the code graph (absent
/// from the DB projection) is marked `(removed target)` in the reviewed-target
/// column, and an item carrying no `Reviews` reference at all is marked
/// `(no target)` — every surviving record is reported, never skipped. The bare
/// `<project>/plan` target is the exception: its `Plan` node is retired from the
/// DB projection, so it lists as itself while the plan store still holds a
/// `PlanPhase`, and reads `(removed target)` only for a phase-less store. A
/// phase/task target resolves through the DB as before.
///
/// The reviewed-target existence check is resolved over the **live session**
/// ([`crate::session::request`]) as a read-only `query` operation, so listing
/// feedback opens no database handle of its own and takes no exclusive
/// read-write class a concurrent reader or writer needs.
///
/// `--durable` (boolean, default false) sends a read-only `query` request
/// carrying `durable: true` to the resolved worktree's live session before the
/// transient-JSONL and node-label reads: the session waits behind every earlier
/// pending write's durable step before replying, and the barrier performs no
/// write step of its own.
///
/// The output stays the CSV the suite's `apg_review` tool consumes — the same
/// four columns: `f.fqn,f.status,f.disposition,n.fqn`.
fn review_list(args: &[String]) -> anyhow::Result<()> {
    // Strip `--durable` before `parse_args`: its flag handler consumes every
    // following non-`--` token, which would swallow the optional target filter.
    let mut durable = false;
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--durable" {
            durable = true;
            i += 1;
            if let Some(v) = args.get(i) {
                let lower = v.to_ascii_lowercase();
                if matches!(lower.as_str(), "true" | "false" | "0" | "no") {
                    durable = !matches!(lower.as_str(), "false" | "0" | "no");
                    i += 1;
                }
            }
            continue;
        }
        if let Some(value) = arg.strip_prefix("--durable=") {
            durable = !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no");
            i += 1;
            continue;
        }
        rest.push(args[i].clone());
        i += 1;
    }
    let p = parse_args(&rest);
    let apg_root = require_apg_root()?;
    // The env-gated project binding: a bound read lists the
    // registered project's own review state, so `APG_PROJECT` present
    // redirects the store root, the project key and the DB open to the row's
    // worktree. With the binding absent the cwd-resolved checkout is unchanged.
    let apg_root = match crate::registry::require_project(&apg_root)? {
        Some(row) => row.worktree.join(specs::LAYOUT),
        None => apg_root,
    };
    if durable {
        let barrier = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        for response in crate::session::request(&apg_root, &barrier)? {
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
    let filter = p.positional.first();

    let project = crate::git::repo_identity(&apg_root)?
        .branch
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cannot resolve the current project — `apg review list` reads branch-local review state; run it inside a project worktree"
            )
        })?;

    let mut records: Vec<Record> = Vec::new();
    for f in specs::project_transient_files(&apg_root, &project) {
        if f.exists() {
            records.extend(specs::read_jsonl(&f)?);
        }
    }

    // Both halves of the relationship live in the record set: the Feedback
    // record and the `Reviews` edge carrying its reviewed target. A record
    // with no `Reviews` edge is still reported as `(no target)`, and an
    // item whose target the projection cannot resolve is `(removed
    // target)` — so the four-column CSV shape is preserved.
    let rows = review_list_rows(&records, filter.map(String::as_str));
    // The bare `<project>/plan` target no longer has a `Plan` node in the DB
    // projection, but the plan store's own phase records prove the plan exists.
    let bare_plan = format!("{project}/plan");
    let has_plan_phases = plan_store_has_phases(&records);
    // `review list` is a verdict read; the session-backed existence query keeps
    // a concurrent `apg query`/`plan verify` read unblocked. Resolve every
    // reported target in one label-scoped union query, one round trip, rather
    // than one request per Feedback row.
    let to_resolve = review_list_targets_to_resolve(&rows, &bare_plan, has_plan_phases);
    let mut present: BTreeSet<String> = BTreeSet::new();
    if !to_resolve.is_empty() {
        let list = to_resolve
            .iter()
            .map(|target| artifacts::db::lit(target))
            .collect::<Vec<_>>()
            .join(", ");
        let query = crate::load::node_labels()
            .iter()
            .map(|label| format!("MATCH (n:{label}) WHERE n.fqn IN [{list}] RETURN n.fqn AS fqn"))
            .collect::<Vec<_>>()
            .join(" UNION ");
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": query }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        for response in crate::session::request(&apg_root, &request)? {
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
                if let Some(fqn) = object.get("fqn").and_then(|v| v.as_str()) {
                    present.insert(fqn.to_string());
                }
            }
        }
    }
    println!("f.fqn,f.status,f.disposition,n.fqn");
    for row in rows {
        let shown =
            review_target_display(row.target.as_deref(), &bare_plan, has_plan_phases, &present);
        println!("{},{},{},{}", row.fqn, row.status, row.disposition, shown);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
