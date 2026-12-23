//! The stamp-name vocabulary and its relevant file set.
//!
//! [`StampName`] is the name a stamp is issued under: the specification tier
//! whose layers its relevant set covers, or a plan name covering the whole
//! solution set. [`parse_name`] is the rendered `<kind>:<scope>` parser,
//! [`layers`] is the cumulative layer mapping, [`artifact_exists`] the
//! presence predicate the issuer refuses a missing reviewed artifact by,
//! [`relevant_prefixes`] its `apg/layers/<dir>` prefixes,
//! [`relevant_paths`] the tracked paths under them,
//! [`entry_for_path`] the one per-path encoding, and [`resolve_relevant_set`]
//! the encoded entries a content sha folds. [`feedback_target_paths`] selects
//! the paths a feedback item's reviewed target is filed against, and
//! [`feedback_target_sha`] folds them into the filing sha through the same
//! encoder and fold. [`stamp_sha`] is the one public entry point that folds a
//! named set.

use std::collections::BTreeMap;
use std::path::Path;

use crate::artifacts::db::ArtifactDb;
use crate::layers::{LAYERS_DIR, Layer, NodeFile, OutEdge};
use crate::schema::Record;
use crate::specs::LAYOUT;

use super::identity::{ContentSource, WorktreeContent};
use super::sha::{ResolvedEntry, content_sha};

/// The name a stamp is issued under.
///
/// The three specification names cover their tier and every tier above it; the
/// global name covers the laws alone; a plan name covers the whole [`layers`]
/// set of [`StampName::Solution`], and the implementation names cover the whole
/// non-excluded tracked tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampName {
    /// The `requirements` layer, with `global`.
    Requirements,
    /// The `requirements` and `domain` layers, with `global`.
    Domain,
    /// The `requirements`, `domain` and `solution` layers, with `global`.
    Solution,
    /// The `global` layer alone: nothing sits above global.
    Global,
    /// A plan's declared skeleton: the `solution` layer set.
    PlanSkeleton,
    /// One plan phase's nodes, by phase number; the layer set is the
    /// `solution` one — the number selects files, never layers.
    PlanPhase(u32),
    /// A plan phase's pre-start review, by phase number: the same relevant set
    /// as [`StampName::PlanPhase`], which the pre-start review revalidates.
    PhasePreStart(u32),
    /// A plan assessed as a whole: the `solution` layer set.
    PlanHolistic,
    /// The whole non-excluded tracked tree: no layer set, so it has no prefix
    /// set and [`resolve_relevant_set`] never serves it.
    Implementation,
    /// One implementation phase's review, by phase number: the whole
    /// non-excluded tracked tree, the same set as [`StampName::Implementation`].
    ImplementationPhase(u32),
}

/// Parses a rendered stamp name `<kind>:<scope>` into the [`StampName`] that
/// selects its relevant set and the kind it was issued under — `"lint"` or
/// `"review"`, returned as its canonical token because a `lint:` and a
/// `review:` of one scope hash the same set but assert different things.
///
/// The scope vocabulary is exact: `requirements`, `domain`, `solution` and
/// `global`; `plan-skeleton` and `plan-holistic`; and the numbered families
/// `plan-phase-<n>`, `phase-pre-start-<n>` and `implementation-phase-<n>`. A
/// numbered family's `<n>` is all ASCII digits parsed as a `u32` and at least
/// `1`; leading zeros are accepted (`plan-phase-01` and `plan-phase-1` both
/// canonicalise to `1`), matching the plan store's plain phase-number parse
/// and the zero-padded `plan.phase-<nn>` FQN rendering — the padding is
/// rendering, never identity.
///
/// An empty name, one without a `:`, an unknown kind, or a scope outside the
/// vocabulary is a named error quoting the offending input, never a guess.
pub fn parse_name(name: &str) -> anyhow::Result<(StampName, &'static str)> {
    let (kind, scope) = name
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("stamp: stamp name `{name}` is not `<kind>:<scope>`"))?;
    let kind = match kind {
        "lint" => "lint",
        "review" => "review",
        _ => {
            return Err(anyhow::anyhow!(
                "stamp: stamp name `{name}` has unknown kind `{kind}`; expected `lint` or `review`"
            ));
        }
    };
    let stamp = match scope {
        "requirements" => StampName::Requirements,
        "domain" => StampName::Domain,
        "solution" => StampName::Solution,
        "global" => StampName::Global,
        "plan-skeleton" => StampName::PlanSkeleton,
        "plan-holistic" => StampName::PlanHolistic,
        _ => {
            let number = |prefix: &str| {
                let digits = scope.strip_prefix(prefix)?;
                digits
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
                    .then_some(digits)?
                    .parse::<u32>()
                    .ok()
                    .filter(|number| *number >= 1)
            };
            if let Some(number) = number("plan-phase-") {
                StampName::PlanPhase(number)
            } else if let Some(number) = number("phase-pre-start-") {
                StampName::PhasePreStart(number)
            } else if let Some(number) = number("implementation-phase-") {
                StampName::ImplementationPhase(number)
            } else {
                return Err(anyhow::anyhow!(
                    "stamp: stamp name `{name}` has unknown scope `{scope}`"
                ));
            }
        }
    };
    Ok((stamp, kind))
}

/// The layers `name` covers: cumulative, so a broader name never omits a file a
/// narrower name hashes, and `global` is in every set.
///
/// [`StampName::Implementation`] and [`StampName::ImplementationPhase`] are the
/// exception in shape: their relevant set is the whole non-excluded tracked
/// tree, not a layer-prefix set, so they have no layers and map to the empty
/// slice. [`relevant_prefixes`] and [`relevant_paths`] derive from this slice,
/// so they yield nothing for them; the tracked tree still contains
/// `apg/layers/global/**`, so `global` stays in their set by construction
/// rather than through this mapping.
pub const fn layers(name: StampName) -> &'static [Layer] {
    match name {
        StampName::Requirements => &[Layer::Requirements, Layer::Global],
        StampName::Domain => &[Layer::Requirements, Layer::Domain, Layer::Global],
        StampName::Solution => &[
            Layer::Requirements,
            Layer::Domain,
            Layer::Solution,
            Layer::Global,
        ],
        StampName::Global => &[Layer::Global],
        StampName::PlanSkeleton
        | StampName::PlanPhase(_)
        | StampName::PhasePreStart(_)
        | StampName::PlanHolistic => layers(StampName::Solution),
        StampName::Implementation | StampName::ImplementationPhase(_) => &[],
    }
}

/// Whether `name`'s reviewed artifact is actually present — the issuer's
/// refusal of a stamp over something that does not exist.
///
/// Every arm reads the artifact's own store, never a caller-supplied flag:
///
/// - [`StampName::Requirements`], [`StampName::Domain`], [`StampName::Solution`]
///   and [`StampName::Global`] — the name's **own** layer holds at least one
///   durable node file under `apg/layers/<layer>/`, read through
///   [`crate::layers::read_existing_nodes`] (the store the write path validates
///   against). It is the tier's layer alone, not the cumulative [`layers`] set:
///   a review of one tier reviews that tier, and the tier above it is what its
///   stamp's sha already covers.
/// - [`StampName::PlanSkeleton`] and [`StampName::PlanHolistic`] — the plan
///   exists, which one-implicit-plan-per-worktree means it declares at least one
///   `plan_phase` record in the worktree's plan store.
/// - [`StampName::PlanPhase(n)`](StampName::PlanPhase),
///   [`StampName::PhasePreStart(n)`](StampName::PhasePreStart) and
///   [`StampName::ImplementationPhase(n)`](StampName::ImplementationPhase) —
///   phase `n` exists, so a pre-start or implementation review of a phase the
///   plan does not declare is refused.
/// - [`StampName::Implementation`] — the whole non-excluded tracked tree, which
///   is the checkout the tool runs in; it is always present. [`parse_name`]
///   never yields the name (it is [`StampName::ImplementationPhase`]'s base
///   set), so this arm only serves a direct caller.
///
/// The plan store is read through [`WorktreeContent::plan_store_bytes`] and
/// decoded by [`parse_plan_records`] — the same pair [`stamp_sha`] uses — so an
/// absent store is `Ok(false)` (no plan yet) while a non-UTF-8 store or a
/// malformed line is a named error, never a silent absence.
pub fn artifact_exists(name: StampName, apg_root: &Path, project: &str) -> anyhow::Result<bool> {
    let tier = match name {
        StampName::Requirements => Some(Layer::Requirements),
        StampName::Domain => Some(Layer::Domain),
        StampName::Solution => Some(Layer::Solution),
        StampName::Global => Some(Layer::Global),
        _ => None,
    };
    if let Some(layer) = tier {
        let dir = layer.layer_dir();
        return Ok(crate::layers::read_existing_nodes(apg_root)?
            .iter()
            .any(|node| node.layer == dir));
    }
    if name == StampName::Implementation {
        return Ok(true);
    }

    let Some(bytes) = WorktreeContent::plan_store_bytes(apg_root, project) else {
        return Ok(false);
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| {
        anyhow::anyhow!(
            "stamp: plan store `{}` is not UTF-8: {e}",
            crate::specs::plan_store_dir(apg_root).display()
        )
    })?;
    let records = parse_plan_records(text)?;
    let phases = |number: Option<u32>| {
        records.iter().any(|record| match record {
            Record::PlanPhase { number: n, .. } => number.is_none_or(|wanted| *n == wanted),
            _ => false,
        })
    };
    Ok(match name {
        StampName::PlanSkeleton | StampName::PlanHolistic => phases(None),
        StampName::PlanPhase(number)
        | StampName::PhasePreStart(number)
        | StampName::ImplementationPhase(number) => phases(Some(number)),
        _ => unreachable!("artifact_exists serves the specification and plan names"),
    })
}

/// The repo-relative `apg/layers/<layer dir>` prefix of each layer `name`
/// covers, rendered from the layout constants — never a restated path literal.
pub fn relevant_prefixes(name: StampName) -> Vec<String> {
    layers(name)
        .iter()
        .map(|layer| format!("{LAYOUT}/{LAYERS_DIR}/{}", layer.layer_dir()))
        .collect()
}

/// The status-side paths under `name`'s prefixes: the content source's
/// [`ContentSource::status_paths`] — on the git source the status collection's
/// index paths unioned with its status-entry paths, so untracked working-tree
/// node files and staged additions are both covered; on the in-memory source
/// its work ∪ head paths — kept when equal to a prefix or under it, sorted and
/// deduplicated. The selected paths fold through the node-aware
/// [`entry_for_path`], so durable node files contribute structured node
/// content. [`resolve_implementation_set`] folds the tracked set instead.
pub fn relevant_paths(name: StampName, content: &impl ContentSource) -> Vec<String> {
    let prefixes = relevant_prefixes(name);
    let mut paths: Vec<String> = content
        .status_paths()
        .into_iter()
        .filter(|path| {
            prefixes.iter().any(|prefix| {
                let prefix = prefix.as_str();
                path == prefix
                    || path
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The repo-relative paths a feedback item's reviewed target is filed against —
/// the target's classification and non-empty predicate, selected by the target's
/// own class:
///
/// - a **located code node** — a `Module`, `File`, `Struct` or `Function` FQN
///   present in `code_paths` ([`branch_code_paths`]' FQN → path(s) map) — is
///   the file(s) it lives in, so a `File` FQN maps to itself and a `Module` to
///   every file it directly contains; the paths fold through [`entry_for_path`]
///   and [`content_sha`];
/// - an **Agent definition** (`agent.<stem>`) is its `.opencode/agents/<stem>.md`
///   definition file, the source a review of that agent reads; when the branch
///   graph holds a located `Agent` row for the target, [`feedback_target_sha`]
///   resolves it to that recorded path instead — either way the definition file
///   folds through [`entry_for_path`];
/// - a **durable authored node** (`<layer>.<type>.<name>`, via
///   [`crate::layers::parse_fqn`]) is its own node file under
///   `apg/layers/<layer>/<type>/<name>.json` — the reviewed node alone, never
///   its neighbours — only when `<type>` is one of that layer's declared node
///   types. The path selection is unchanged; the node file itself folds as
///   canonical structured node content through the node-aware
///   [`entry_for_path`] — body, properties and sorted out-edges, in-edges
///   excluded — so a later-tier edge write's in-half into the reviewed node
///   leaves the requirements content sha and the feedback filing sha unchanged.
///   The mapping is shape-only; the caller classifies the target from the
///   branch graph and [`feedback_target_sha`] refuses a classified target, so
///   a foreign symbol shaped like an authored FQN (an `UnresolvedTarget`) is
///   refused rather than filed against a phantom node file;
/// - a **plan-family node** (`<project>/plan…`) is the plan store's content
///   files — the ones the corresponding plan name's definition projection reads
///   through [`WorktreeContent::plan_store_bytes`] — with `progress.jsonl`
///   dropped: a task's status is runtime progress, never plan content. This set
///   only classifies the target and proves it non-empty; the path set itself is
///   never folded. For a plan-family target the caller injects the store's raw
///   bytes and [`feedback_target_sha`] folds the target's plan definition alone
///   through [`feedback_plan_definition_text`] — a task target its task's
///   definition, a phase target the phase definition and its tasks, the
///   whole-plan target every phase and task — never [`stamp_sha`] and never the
///   touched code files or the solution layer, so a definition edit moves the
///   sha while a touched-file edit, a status flip or a completion-latch write
///   does not.
///
/// Planned code (`status: planned` — no location, so absent from `code_paths`),
/// `Feedback` nodes (`<project>/feedback-<n>`) and `UnresolvedTarget` targets are
/// not review-filable: the caller gathers the target's graph classification,
/// independently of the path set, and [`feedback_target_sha`] refuses a
/// classified target naming the class.
/// Pure: the caller hands in the model it already holds
/// — the branch graph's code-path map and the plan store's own file list
/// rendered repo-relative ([`crate::specs::plan_files`], which is the store and
/// never the plans-tier feedback mirror). Nothing here reads a file, a
/// repository or a database. The result is sorted and deduplicated.
pub fn feedback_target_paths(
    target: &str,
    project: &str,
    code_paths: &BTreeMap<String, Vec<String>>,
    plan_files: &[String],
) -> Vec<String> {
    let mut paths: Vec<String> = if let Some(paths) = code_paths.get(target) {
        paths.clone()
    } else if let Some(stem) = target.strip_prefix("agent.") {
        if stem.is_empty() || stem.contains('/') {
            Vec::new()
        } else {
            vec![format!(".opencode/agents/{stem}.md")]
        }
    } else if target.starts_with(&format!("{project}/feedback-")) {
        Vec::new()
    } else if target.starts_with(&format!("{project}/plan")) {
        plan_files
            .iter()
            .filter(|path| path.rsplit('/').next() != Some("progress.jsonl"))
            .cloned()
            .collect()
    } else if let Ok((layer, node_type, name)) = crate::layers::parse_fqn(target)
        && layer.node_types().contains(&node_type.as_str())
        && !name.is_empty()
    {
        vec![format!(
            "{LAYOUT}/{LAYERS_DIR}/{}/{node_type}/{name}.json",
            layer.layer_dir()
        )]
    } else {
        Vec::new()
    };
    paths.sort();
    paths.dedup();
    paths
}

/// The [`StampName`] a plan-family feedback target maps to, or `None` when the
/// target is not plan-family.
///
/// The three `<project>/plan…` shapes — the whole plan, a `PlanPhase` and a
/// `Task` — map to the plan family the target belongs to, recognised from the
/// FQN shape alone rather than a live plan node — the plan is implicit:
///
/// - `<project>/plan` → [`StampName::PlanHolistic`];
/// - `<project>/plan.phase-<n>` → [`StampName::PlanPhase(n)`];
/// - `<project>/plan.phase-<n>.task-<k>` → [`StampName::PlanPhase(n)`], the
///   digits between `plan.phase-` and `.task-<k>` — the phase whose plan
///   family holds the task. The task target's shape does not claim its
///   feedback sha folds the phase: [`feedback_plan_definition_text`] projects
///   that task's definition alone.
///
/// `<n>` is parsed exactly as [`crate::plan_cmd::store`]'s phase-number rule
/// does — a bare `u32` parse, so leading zeros are accepted and there is no
/// lower bound (`plan.phase-00` is creatable and maps to `PlanPhase(0)`, though
/// no rendered `plan-phase-<n>` stamp name can be issued for it). Any other
/// `<project>/plan…` shape is a named error quoting the target and the accepted
/// forms, never a guess.
fn plan_target_name(target: &str, project: &str) -> anyhow::Result<Option<StampName>> {
    let Some(rest) = target.strip_prefix(&format!("{project}/plan")) else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Ok(Some(StampName::PlanHolistic));
    }
    let refused = || {
        anyhow::anyhow!(
            "feedback: plan target `{target}` of project `{project}` is not one of the plan-family forms `{project}/plan`, `{project}/plan.phase-<n>` or `{project}/plan.phase-<n>.task-<k>`"
        )
    };
    let phase = rest.strip_prefix(".phase-").ok_or_else(refused)?;
    let digits = phase
        .rsplit_once(".task-")
        .map_or(phase, |(digits, _)| digits);
    let number = digits.parse::<u32>().map_err(|_| refused())?;
    Ok(Some(StampName::PlanPhase(number)))
}

/// The content sha a feedback item's reviewed target is filed against — the
/// pure twin of [`feedback_target_paths`]: the target's relevant path set
/// (used for classification and refused when empty) folds into one content
/// sha — or, for a plan-family target, its plan definition text alone does.
///
/// Pure: the function reads no repository, database, session or filesystem —
/// the caller gathers the graph facts it already holds and injects them, and
/// the content itself comes from `content`:
///
/// - `target_classification` — the branch graph's classification of the
///   target: `Some((class, reason))` for a `status: planned` code node, a
///   `Feedback` node or an `UnresolvedTarget`, `None` otherwise;
/// - `agent_path` — the located `Agent` row's recorded path when the branch
///   graph holds one for an `agent.<stem>` target, `None` otherwise;
/// - `plan_files` — the plan store's file list rendered repo-relative
///   ([`crate::specs::plan_files`], never the plans-tier feedback mirror); it
///   only classifies a plan-family target and proves it non-empty;
/// - `plan_store` — the plan store's raw content bytes
///   ([`WorktreeContent::plan_store_bytes`]), the source the plan-family fold
///   parses; `apg_root` renders only the store path in the refusal messages.
///
/// A **code or durable-node** target folds its selected paths once through the
/// node-aware [`entry_for_path`] and [`content_sha`], exactly as a stamp's
/// content identity is. A durable authored-node target's node file folds as its
/// canonical structured node content through [`node_entry_for_path`] →
/// [`node_content_bytes`] — its `body`, its `properties` and its sorted `out`
/// edges, with `in_edges` excluded — so a later tier's edge write into the
/// reviewed node (which lands in that node's in-edge half) leaves the filing
/// sha unchanged, while a body or property edit moves it. **An empty path set
/// is refused**, never folded to a defined constant: a target outside the four
/// classes [`feedback_target_paths`] serves — not scanned code, not a durable
/// node, not a plan-family node, not an Agent definition — cannot be filed
/// against, and a silent constant would file an item that can never go stale.
/// `apg review add` surfaces the refusal as its own error.
///
/// A **plan-family** target never folds the store's raw bytes. The store lives
/// under gitignored `apg/.trans`, where [`entry_for_path`] sees neither a HEAD
/// entry nor working-tree content and folds a constant — a plan target's sha
/// would never move. A raw-byte fold is no better: the store's own
/// `progress.jsonl` records every task status flip, so each one would move
/// every plan target's sha. Instead this function parses the injected
/// `plan_store` bytes through [`parse_plan_records`] and folds the target's
/// plan-definition text alone through [`feedback_plan_definition_text`]: a task
/// target folds its task's definition, a phase target the phase definition and
/// its tasks, and the whole-plan target every phase and task. Never the
/// touched code files and never the solution layer: a definition edit moves the
/// sha while a touched-file edit, a status flip or a completion-latch write
/// does not.
///
/// An **Agent** target folds the injected `agent_path` when the graph holds a
/// located `Agent` row, otherwise the `.opencode/agents/<stem>.md` shape
/// [`feedback_target_paths`] selected — the path is never queried here.
///
/// The target's **classification** is checked before the path set is folded —
/// independently of whether [`feedback_target_paths`] found a path — and a
/// `status: planned` code node, a `Feedback` node or an `UnresolvedTarget` is
/// refused with its **class and reason**: a planned code node has no source
/// file yet, a `Feedback` node is a review item rather than a file-backed
/// target, and an `UnresolvedTarget` is an unresolved symbol reference with no
/// source file (even when its FQN has a durable node's shape). An empty path
/// set for any other target is refused generically.
///
/// `project` names the target's project in the refusal and selects the plan
/// store's path.
#[allow(clippy::too_many_arguments)]
pub fn feedback_target_sha(
    target: &str,
    apg_root: &Path,
    project: &str,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
    target_classification: Option<(&'static str, &'static str)>,
    agent_path: Option<&str>,
    plan_files: &[String],
    plan_store: Option<&[u8]>,
) -> anyhow::Result<String> {
    let mut paths = feedback_target_paths(target, project, code_paths, plan_files);
    if target.starts_with("agent.")
        && !code_paths.contains_key(target)
        && let Some(path) = agent_path
    {
        paths = vec![path.to_string()];
    }
    // The caller classified the target from the graph independently of the
    // path set: a durable-shaped UnresolvedTarget maps to a phantom node path
    // above, so the classification check comes before the path fold.
    const FILABLE_TARGET_CLASSES: &str = "a review-filable target is located code (Module/File/Struct/Function), a durable layer node (<layer>.<type>.<name>), a plan-family node (<project>/plan, <project>/plan.phase-<n>, <project>/plan.phase-<n>.task-<k>), or an Agent definition (agent.<stem>)";
    if let Some((class, reason)) = target_classification {
        anyhow::bail!(
            "feedback: target `{target}` has no reviewable file for project `{project}` — it is {class}: {reason}, so there is nothing to file against; {FILABLE_TARGET_CLASSES}"
        );
    }
    if paths.is_empty() {
        anyhow::bail!(
            "feedback: target `{target}` resolves to no tracked file for project `{project}` — it is not one of the review-filable target classes, so there is nothing to file against; {FILABLE_TARGET_CLASSES}"
        );
    }
    if let Some(name) = plan_target_name(target, project)? {
        let store = crate::specs::plan_store_dir(apg_root);
        let bytes = plan_store.ok_or_else(|| {
            anyhow::anyhow!(
                "stamp: no plan store for project `{project}` at `{}`",
                store.display()
            )
        })?;
        let text = std::str::from_utf8(bytes).map_err(|e| {
            anyhow::anyhow!("stamp: plan store `{}` is not UTF-8: {e}", store.display())
        })?;
        let records = parse_plan_records(text)?;
        let definition = feedback_plan_definition_text(target, project, &records)?
            .expect("plan_target_name matched the plan family");
        let definition_path = match name {
            StampName::PlanHolistic => format!("{project}/plan.holistic"),
            StampName::PlanPhase(number) | StampName::PhasePreStart(number) => {
                let phase = format!("{project}/plan.phase-{number:02}");
                match target
                    .strip_prefix(&format!("{project}/plan.phase-"))
                    .and_then(|rest| rest.split_once('.'))
                {
                    Some((_, task)) => format!("{phase}.{task}"),
                    None => phase,
                }
            }
            StampName::PlanSkeleton
            | StampName::Requirements
            | StampName::Domain
            | StampName::Solution
            | StampName::Global
            | StampName::Implementation
            | StampName::ImplementationPhase(_) => {
                unreachable!("plan_target_name returns a plan-family name")
            }
        };
        return Ok(content_sha(&[ResolvedEntry {
            path: definition_path,
            bytes: definition.into_bytes(),
        }]));
    }
    let entries = paths
        .iter()
        .map(|path| entry_for_path(path, content))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(content_sha(&entries))
}

/// Runs one `query` request over the worktree's live session (the handle-free
/// [`crate::session::request`], no database handle opened here) and returns the
/// streamed row objects, keyed by the query's `AS` column names. A session or
/// `error` response is refused with its message.
pub(crate) fn session_query_rows(
    apg_root: &Path,
    cypher: &str,
) -> anyhow::Result<Vec<serde_json::Map<String, serde_json::Value>>> {
    let request = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": cypher }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    let mut rows = Vec::new();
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
            rows.push(object);
        }
    }
    Ok(rows)
}

/// One string cell of a streamed session row, keyed by its `AS` column name.
pub(crate) fn session_cell(row: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    row.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// Classifies a feedback target's graph node over the live session — the
/// session-backed twin of the branch database's `is_planned` / `node_label`
/// pair. Returns the refusal's class and reason for a planned code node, a
/// `Feedback` node or an `UnresolvedTarget`, else `None`. An unavailable graph
/// (session request error, `error` response or malformed row) yields `None`,
/// preserving the old `.ok()` guard so classification never hard-fails.
pub(crate) fn feedback_target_classification(
    apg_root: &Path,
    target: &str,
) -> Option<(&'static str, &'static str)> {
    let fqn = crate::artifacts::db::lit(target);
    let planned = session_query_rows(
        apg_root,
        &format!(
            "MATCH (n:Struct|Function|File|Module {{fqn: {fqn}}}) WHERE n.status = 'planned' RETURN n.fqn AS fqn LIMIT 1"
        ),
    )
    .ok()?;
    if !planned.is_empty() {
        return Some((
            "planned code",
            "a `status: planned` code node has no source file until it is realized",
        ));
    }
    let label_rows = session_query_rows(
        apg_root,
        &format!("MATCH (n) WHERE n.fqn = {fqn} RETURN label(n) AS label"),
    )
    .ok()?;
    let labels: std::collections::BTreeSet<String> = label_rows
        .iter()
        .map(|row| session_cell(row, "label"))
        .collect();
    // `node_label` returns the first match in the schema's label order.
    match crate::load::node_labels()
        .iter()
        .copied()
        .find(|label| labels.contains(*label))
    {
        Some("Feedback") => Some((
            "a Feedback node",
            "a Feedback node is a review item, not a file-backed review target",
        )),
        Some("UnresolvedTarget") => Some((
            "an UnresolvedTarget",
            "an unresolved symbol reference has no source file",
        )),
        _ => None,
    }
}

/// The canonical structured bytes of one durable node file — its `body`, its
/// `properties`, and its `out` edges sorted by `(kind, target, properties)`,
/// with `in_edges` excluded: a later tier's edge write into this node lands in
/// its `in_edges` half, so the node's bytes do not move.
///
/// Every string is its byte length as a fixed-width little-endian `u64`
/// followed by its UTF-8 bytes, and every sequence (the properties map, the
/// out-edge list) is a `u64` count followed by its elements, so distinct nodes
/// cannot collide. The properties map is a `BTreeMap` (sorted key order); the
/// out-edge list is sorted by `(kind, target, properties)`, normalising input
/// order. Pure: nothing is read.
pub fn node_content_bytes(node: &NodeFile) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(node.body.len() as u64).to_le_bytes());
    bytes.extend_from_slice(node.body.as_bytes());
    bytes.extend_from_slice(&(node.properties.len() as u64).to_le_bytes());
    for (key, value) in &node.properties {
        bytes.extend_from_slice(&(key.len() as u64).to_le_bytes());
        bytes.extend_from_slice(key.as_bytes());
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    let mut out: Vec<&OutEdge> = node.out.iter().collect();
    out.sort_by(|a, b| {
        (a.kind.as_str(), a.target.as_str(), &a.properties).cmp(&(
            b.kind.as_str(),
            b.target.as_str(),
            &b.properties,
        ))
    });
    bytes.extend_from_slice(&(out.len() as u64).to_le_bytes());
    for edge in out {
        bytes.extend_from_slice(&(edge.kind.len() as u64).to_le_bytes());
        bytes.extend_from_slice(edge.kind.as_bytes());
        bytes.extend_from_slice(&(edge.target.len() as u64).to_le_bytes());
        bytes.extend_from_slice(edge.target.as_bytes());
        bytes.extend_from_slice(&(edge.properties.len() as u64).to_le_bytes());
        for (key, value) in &edge.properties {
            bytes.extend_from_slice(&(key.len() as u64).to_le_bytes());
            bytes.extend_from_slice(key.as_bytes());
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
    }
    bytes
}

/// The structured content entry for a durable node file at `path`, or `None`
/// when `path` is not a real durable node file — the node-aware entry the
/// resolvers fold. Delegates to [`ContentSource::node_entry`], the trait's
/// provided node-entry parse over the content source's working-tree bytes:
/// `path` must be a repo-relative
/// `apg/layers/<layer dir>/<declared node type>/<name>.json` with a durable
/// layer and a node type that layer declares, and its bytes must parse as a
/// [`NodeFile`] whose `layer`/`type`/`name` identity matches the path segments;
/// the entry folds [`node_content_bytes`].
pub fn node_entry_for_path(path: &str, content: &impl ContentSource) -> Option<ResolvedEntry> {
    content.node_entry(path)
}

/// The canonical per-path content entry: `path`'s content under the one
/// encoding every stamp name folds.
///
/// A real durable node file — a path [`node_entry_for_path`] accepts — folds as
/// its canonical structured node bytes ([`node_content_bytes`]: body,
/// properties and sorted out-edges, with in-edges excluded), so a later tier's
/// edge write into the node does not move its entry.
///
/// Every other path (including raw `.md` fixtures) keeps the HEAD-work raw
/// encoding. `bytes` is built from [`WorktreeContent::head_entry`] and then
/// [`WorktreeContent::working_tree_bytes`] on `path`, head first:
///
/// - head half: `0x00` when nothing is committed at the path; else `0x01`, the
///   filemode as a little-endian `u32`, then the blob-oid hex bytes behind a
///   fixed-width little-endian `u64` length prefix;
/// - work half: `0x00` when the working tree has no such file; `0x01` for an
///   empty file; else `0x02`, the bytes' length as a fixed-width little-endian
///   `u64`, then the bytes.
///
/// So a deletion (head `0x01` + work `0x00`), an empty file (work `0x01`) and a
/// truly absent path (head `0x00` + work `0x00`) stay distinct, and an
/// uncommitted edit moves the entry exactly as a committed change does. Every
/// length prefix is a fixed-width `u64`, never `usize`, and the oid contributes
/// its hex-string bytes, never a raw oid.
///
/// A `head_entry` refusal propagates as a named `Err`; a `head_entry` or
/// `working_tree_bytes` panic propagates: a corruption is never folded into
/// the absent tag.
pub fn entry_for_path(path: &str, content: &impl ContentSource) -> anyhow::Result<ResolvedEntry> {
    if let Some(entry) = node_entry_for_path(path, content) {
        return Ok(entry);
    }
    let mut bytes = Vec::new();
    match content.head_entry(path)? {
        None => bytes.push(0x00),
        Some((mode, oid)) => {
            bytes.push(0x01);
            bytes.extend_from_slice(&mode.to_le_bytes());
            bytes.extend_from_slice(&(oid.len() as u64).to_le_bytes());
            bytes.extend_from_slice(oid.as_bytes());
        }
    }
    match content.working_tree_bytes(path)? {
        None => bytes.push(0x00),
        Some(work) if work.is_empty() => bytes.push(0x01),
        Some(work) => {
            bytes.push(0x02);
            bytes.extend_from_slice(&(work.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&work);
        }
    }
    Ok(ResolvedEntry {
        path: path.to_owned(),
        bytes,
    })
}

/// `name`'s content entries: every relevant path folded through the node-aware
/// [`entry_for_path`], sorted by path.
///
/// A relevant durable node file folds as its canonical structured node content
/// (body, properties and sorted out-edges, with in-edges excluded); every
/// non-node path keeps the raw HEAD-work encoding. The encoding is
/// [`entry_for_path`]'s alone; this resolver chooses the paths and nothing else.
/// Only the specification names — the tier names and [`StampName::Global`] —
/// are served; a plan name is the plan resolver's and an implementation name is
/// [`resolve_implementation_set`]'s, and reaching here with either is a caller
/// bug.
pub fn resolve_relevant_set(
    name: StampName,
    content: &impl ContentSource,
) -> anyhow::Result<Vec<ResolvedEntry>> {
    match name {
        StampName::Requirements | StampName::Domain | StampName::Solution | StampName::Global => {}
        StampName::PlanSkeleton
        | StampName::PlanPhase(_)
        | StampName::PhasePreStart(_)
        | StampName::PlanHolistic => {
            unreachable!(
                "resolve_relevant_set serves the specification names; plan names belong to the plan resolver"
            )
        }
        StampName::Implementation | StampName::ImplementationPhase(_) => unreachable!(
            "resolve_relevant_set serves the specification names; implementation names belong to resolve_implementation_set"
        ),
    }
    let mut entries: Vec<ResolvedEntry> = relevant_paths(name, content)
        .into_iter()
        .map(|path| entry_for_path(&path, content))
        .collect::<anyhow::Result<_>>()?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// The implementation name's content entries: every path in the worktree's
/// **tracked** set ([`ContentSource::tracked_paths`] — on the git source the
/// index paths unioned with the HEAD tree's leaves, untracked working-tree
/// files excluded; on the in-memory source its work ∪ head paths) folded once
/// through the node-aware [`entry_for_path`], sorted by path. It folds the
/// tracked set, not the status-side set [`relevant_paths`] selects from.
///
/// A durable node file in the tracked set folds as its canonical structured
/// node content (body, properties and sorted out-edges, with in-edges excluded);
/// every non-node path keeps the raw HEAD-work encoding. The encoding is
/// [`entry_for_path`]'s alone; this resolver chooses the paths and nothing else.
///
/// The implementation name's relevant set is the whole non-excluded tracked
/// tree, not a layer-prefix set, so this resolver does not consult [`layers`]
/// or [`relevant_paths`] — those yield nothing for the name by design.
/// [`ContentSource::tracked_paths`] already returns the set sorted and
/// deduplicated (its ordering is `merge_tracked_paths`'s), so mapping it
/// preserves the path order and nothing is re-sorted behind that guarantee.
pub fn resolve_implementation_set(
    content: &impl ContentSource,
) -> anyhow::Result<Vec<ResolvedEntry>> {
    content
        .tracked_paths()
        .into_iter()
        .map(|path| entry_for_path(&path, content))
        .collect()
}

/// A plan name's content entries: the full-spec paths — a plan name covers the
/// [`StampName::Solution`] layer set, so [`relevant_paths`] already yields it —
/// unioned with [`plan_touched_files`]' files, each folded once through the
/// node-aware [`entry_for_path`], plus one definition entry for the plan itself.
///
/// A durable node file in either path list folds as its canonical structured
/// node content (body, properties and sorted out-edges, with in-edges excluded);
/// every non-node path keeps the raw HEAD-work encoding. The encoding is
/// [`entry_for_path`]'s alone; this resolver chooses the paths and the
/// definition entry and nothing else.
///
/// The definition entry is not a file: its path is the name's plan FQN in the
/// plan namespace — `<project>/plan.skeleton`, `<project>/plan.phase-<nn>` (the
/// phase record's own FQN, `n` zero-padded to two digits) and
/// `<project>/plan.holistic` — and its bytes are [`plan_definition_text`]'s
/// UTF-8 text directly, never the head/work encoding. A touched path that is
/// also a full-spec path is folded once: both path lists are sorted and
/// deduplicated before encoding, and the synthetic path is distinct from any
/// repo-relative path, so the union order never matters.
///
/// Only the plan names are served — [`StampName::PhasePreStart`] included, with
/// the same definition entry as the [`StampName::PlanPhase`] it revalidates; a
/// specification name is [`resolve_relevant_set`]'s, an implementation name is
/// [`resolve_implementation_set`]'s, and reaching here with either is a caller
/// bug.
pub fn resolve_plan_relevant_set(
    name: StampName,
    project: &str,
    content: &impl ContentSource,
    records: &[Record],
    code_paths: &BTreeMap<String, Vec<String>>,
) -> anyhow::Result<Vec<ResolvedEntry>> {
    let definition_path = match name {
        StampName::PlanSkeleton => format!("{project}/plan.skeleton"),
        StampName::PlanPhase(number) | StampName::PhasePreStart(number) => {
            format!("{project}/plan.phase-{number:02}")
        }
        StampName::PlanHolistic => format!("{project}/plan.holistic"),
        StampName::Requirements | StampName::Domain | StampName::Solution | StampName::Global => {
            unreachable!(
                "resolve_plan_relevant_set serves the plan names; a specification name belongs to resolve_relevant_set"
            )
        }
        StampName::Implementation | StampName::ImplementationPhase(_) => unreachable!(
            "resolve_plan_relevant_set serves the plan names; an implementation name belongs to resolve_implementation_set"
        ),
    };

    let mut paths = relevant_paths(name, content);
    paths.extend(plan_touched_files(name, records, code_paths));
    paths.sort();
    paths.dedup();

    let mut entries: Vec<ResolvedEntry> = paths
        .into_iter()
        .map(|path| entry_for_path(&path, content))
        .collect::<anyhow::Result<_>>()?;
    entries.push(ResolvedEntry {
        path: definition_path,
        bytes: plan_definition_text(name, records).into_bytes(),
    });
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Parses plan-store JSONL text into records — the pure, path-free twin of
/// [`crate::specs::read_jsonl`]: one [`Record`] per trimmed non-blank line
/// through the same line-level helper, blank and whitespace-only lines skipped,
/// a line whose `type` names a retired plan-store record kind skipped by name
/// (never widened to any unknown `type`), and a malformed line failing loudly
/// naming its 1-based line number and the offending text (never silently
/// dropped). No filesystem access: the caller hands in the text, so the plan
/// projection is drivable from a fixed string.
pub fn parse_plan_records(text: &str) -> anyhow::Result<Vec<Record>> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let at = format!("line {}", i + 1);
        if let Some(rec) = crate::specs::parse_jsonl_line::<Record>(line, &at)? {
            out.push(rec);
        }
    }
    Ok(out)
}

/// The plan phases and tasks `name` selects, plus whether `name` is the
/// whole-plan name — the one membership rule [`plan_definition_text`] and
/// [`plan_touched_files`] share, so the two never disagree about which tasks a
/// name covers.
///
/// [`StampName::PlanSkeleton`] selects every `plan_phase` record and no task;
/// [`StampName::PlanPhase(n)`](StampName::PlanPhase) and
/// [`StampName::PhasePreStart(n)`](StampName::PhasePreStart) select the phase
/// record numbered `n` and the `task` records below its FQN;
/// [`StampName::PlanHolistic`] selects every phase and every task (the flag). A
/// specification or implementation name selects nothing.
fn selected_plan_members(name: StampName, records: &[Record]) -> (Vec<&str>, Vec<&str>, bool) {
    let (phase_number, select_tasks, holistic) = match name {
        StampName::PlanSkeleton => (None, false, false),
        StampName::PlanPhase(number) | StampName::PhasePreStart(number) => {
            (Some(number), true, false)
        }
        StampName::PlanHolistic => (None, true, true),
        StampName::Requirements
        | StampName::Domain
        | StampName::Solution
        | StampName::Global
        | StampName::Implementation
        | StampName::ImplementationPhase(_) => {
            return (Vec::new(), Vec::new(), false);
        }
    };

    // Every plan_phase record for the skeleton and holistic arms, only phase
    // `n` for `PlanPhase(n)`.
    let phase_fqns: Vec<&str> = records
        .iter()
        .filter_map(|record| match record {
            Record::PlanPhase { fqn, number, .. } if phase_number.is_none_or(|n| *number == n) => {
                Some(fqn.as_str())
            }
            _ => None,
        })
        .collect();

    // The selected phases' tasks: every task for the holistic arm, the tasks
    // below a selected phase FQN otherwise, none for the skeleton.
    let task_fqns: Vec<&str> = if select_tasks {
        records
            .iter()
            .filter_map(|record| match record {
                Record::Task { fqn, .. }
                    if holistic
                        || phase_fqns.iter().any(|phase| {
                            fqn.strip_prefix(*phase)
                                .is_some_and(|rest| rest.starts_with('.'))
                        }) =>
                {
                    Some(fqn.as_str())
                }
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };

    (phase_fqns, task_fqns, holistic)
}

/// The deterministic definition projection of the plan store `records` for a
/// selection of plan members: every selected record serialised to its canonical
/// JSON line with the progress fields cleared, the lines text-sorted and joined
/// with a newline, so the same definition always yields the same text whatever
/// order the store holds its records in and whatever progress they record.
///
/// Selection is the phase FQNs in `phase_fqns`, the task FQNs in `task_fqns`,
/// and whether the selection is the whole plan (`holistic`):
///
/// - a `plan_phase` record is selected when its FQN is in `phase_fqns`; its
///   `gates` records when `holistic` or the phase is in `phase_fqns`;
/// - a `task` record is selected when its FQN is in `task_fqns`, with its
///   `assigned-to` / `implements` / per-kind operation / `target` edges;
/// - a `planned_node` record is selected when `holistic` or a selected task's
///   create edge names it;
/// - no other record — `feedback` and `reviews` records are dropped entirely.
///
/// Progress is **cleared, not omitted** — `plan_phase.status` and
/// `completion`, and `task.status` — so the projection still shows the
/// definition while a status flip or a completion-latch flip changes nothing in
/// the text.
fn project_plan_definition(
    records: &[Record],
    phase_fqns: &[&str],
    task_fqns: &[&str],
    holistic: bool,
) -> String {
    // The planned nodes the selected tasks' create edges declare.
    let created: Vec<&str> = records
        .iter()
        .filter_map(|record| match record {
            Record::ModuleCreate { from, to }
            | Record::FileCreate { from, to }
            | Record::StructCreate { from, to }
            | Record::FunctionCreate { from, to }
                if task_fqns.contains(&from.as_str()) =>
            {
                Some(to.as_str())
            }
            _ => None,
        })
        .collect();

    let selected = |record: &Record| -> bool {
        match record {
            Record::PlanPhase { fqn, .. } => phase_fqns.contains(&fqn.as_str()),
            Record::Gates { from, .. } => holistic || phase_fqns.contains(&from.as_str()),
            Record::Task { fqn, .. } => task_fqns.contains(&fqn.as_str()),
            Record::AssignedTo { from, .. }
            | Record::Implements { from, .. }
            | Record::Target { from, .. }
            | Record::ModuleCreate { from, .. }
            | Record::ModuleModify { from, .. }
            | Record::ModuleDelete { from, .. }
            | Record::ModuleMove { from, .. }
            | Record::ModuleRename { from, .. }
            | Record::FileCreate { from, .. }
            | Record::FileModify { from, .. }
            | Record::FileDelete { from, .. }
            | Record::FileMove { from, .. }
            | Record::FileRename { from, .. }
            | Record::StructCreate { from, .. }
            | Record::StructModify { from, .. }
            | Record::StructDelete { from, .. }
            | Record::StructMove { from, .. }
            | Record::StructRename { from, .. }
            | Record::FunctionCreate { from, .. }
            | Record::FunctionModify { from, .. }
            | Record::FunctionDelete { from, .. }
            | Record::FunctionMove { from, .. }
            | Record::FunctionRename { from, .. } => task_fqns.contains(&from.as_str()),
            Record::PlannedNode { fqn, .. } => holistic || created.contains(&fqn.as_str()),
            _ => false,
        }
    };

    let mut lines: Vec<String> = records
        .iter()
        .filter(|record| selected(record))
        .map(|record| {
            let mut record = record.clone();
            match &mut record {
                Record::PlanPhase {
                    status, completion, ..
                } => {
                    status.clear();
                    *completion = None;
                }
                Record::Task { status, .. } => status.clear(),
                _ => {}
            }
            serde_json::to_string(&record).expect("stamp: plan record serialises")
        })
        .collect();
    lines.sort();
    lines.join("\n")
}

/// The deterministic definition projection of the plan store `records` under
/// `name` — the [`StampName`]-named selection [`project_plan_definition`]
/// serialises.
///
/// Selection, per name:
///
/// - [`StampName::PlanSkeleton`] — every `plan_phase` record with the `gates`
///   records naming it, and **no** `task` record, task edge or
///   `planned_node`: the declared phase metadata (`number` / `title` /
///   `deliverable`) alone, so authoring a task never moves the skeleton.
/// - [`StampName::PlanPhase(n)`](StampName::PlanPhase) and
///   [`StampName::PhasePreStart(n)`](StampName::PhasePreStart) — the
///   `plan_phase` record numbered `n` with its `gates` records,
///   the `task` records below that phase's FQN, their `assigned-to` /
///   `implements` / per-kind operation / `target` edges, and the `planned_node`
///   records those tasks' create edges name — the task definitions declare what
///   the phase builds.
/// - [`StampName::PlanHolistic`] — every phase and every task with all their
///   edges and every planned node.
///
/// The three tree-hash arms select the plan definition tree alone — phase
/// metadata and task definitions — with no plan record: a plan is identified
/// by its project, so no arm carries a plan-level title or strategy. `feedback`
/// and `reviews` records are dropped entirely. Progress is **cleared, not
/// omitted** — `plan_phase.status` and `completion`, and `task.status` — so the
/// projection still shows the definition while a status flip or a
/// completion-latch flip changes nothing in the text.
pub fn plan_definition_text(name: StampName, records: &[Record]) -> String {
    match name {
        StampName::PlanSkeleton
        | StampName::PlanPhase(_)
        | StampName::PhasePreStart(_)
        | StampName::PlanHolistic => {}
        StampName::Requirements | StampName::Domain | StampName::Solution | StampName::Global => {
            unreachable!(
                "plan_definition_text serves the plan names; a specification name is a caller bug"
            )
        }
        StampName::Implementation | StampName::ImplementationPhase(_) => unreachable!(
            "plan_definition_text serves the plan names; an implementation name belongs to resolve_implementation_set"
        ),
    }
    let (phase_fqns, task_fqns, holistic) = selected_plan_members(name, records);
    project_plan_definition(records, &phase_fqns, &task_fqns, holistic)
}

/// The plan-definition text a plan-family feedback target folds — the target's
/// definition alone through [`project_plan_definition`], never the plan store's
/// touched code files or the solution layer.
///
/// The `<project>/plan…` shape maps through [`plan_target_name`] to its plan
/// family and projects:
///
/// - `<project>/plan.phase-<n>.task-<k>` → that task's definition alone: its
///   `task` record, its `assigned-to` / `implements` / per-kind operation /
///   `target` edges and the `planned_node` records its create edges name — no
///   phase record, no `gates` edge and no sibling task;
/// - `<project>/plan.phase-<n>` → the phase's definition and its tasks, the
///   [`StampName::PlanPhase`] projection;
/// - `<project>/plan` → every phase and every task, the
///   [`StampName::PlanHolistic`] projection.
///
/// `Ok(None)` when the target is not plan-family — the same `None`
/// [`plan_target_name`] returns; a malformed `<project>/plan…` shape is that
/// function's named error. Pure: the caller hands in the records it already
/// parsed, so nothing here reads a file, a repository or a database.
pub fn feedback_plan_definition_text(
    target: &str,
    project: &str,
    records: &[Record],
) -> anyhow::Result<Option<String>> {
    let Some(name) = plan_target_name(target, project)? else {
        return Ok(None);
    };
    let rest = target
        .strip_prefix(&format!("{project}/plan"))
        .expect("plan_target_name matched the project's plan prefix");
    if let Some((_, task)) = rest
        .strip_prefix(".phase-")
        .and_then(|phase| phase.rsplit_once(".task-"))
    {
        let StampName::PlanPhase(number) = name else {
            unreachable!("plan_target_name maps a task target to its phase name");
        };
        let task_fqn = format!("{project}/plan.phase-{number:02}.task-{task}");
        return Ok(Some(project_plan_definition(
            records,
            &[],
            &[task_fqn.as_str()],
            false,
        )));
    }
    let (phase_fqns, task_fqns, holistic) = selected_plan_members(name, records);
    Ok(Some(project_plan_definition(
        records,
        &phase_fqns,
        &task_fqns,
        holistic,
    )))
}

/// The repository-relative files `name`'s tasks touch.
///
/// For every task [`selected_plan_members`] selects under `name` (so
/// [`StampName::PlanSkeleton`] touches nothing, and a specification name
/// nothing either), each `<kind>_<verb>` operation edge's target and each
/// `target` record's rename/move destination is resolved to the file(s) it
/// lands in, with the operation edge's kind:
///
/// - a `file` target is its own repo-relative path — a `File` FQN is its path;
/// - a `module` / `struct` / `function` target declared as a `planned_node`
///   walks the plan store's `parent` chain — over every planned node the store
///   holds, whichever phase declared it — to the nearest `kind == "file"`
///   planned node, whose FQN is the path;
/// - any other target is already-scanned code and resolves through
///   `code_paths`, the FQN → path(s) map a scan produces (a module may map to
///   several files, so every one is included).
///
/// **A target that resolves to nothing contributes no path**: a planned node
/// with no `kind == "file"` planned ancestor and an FQN absent from `code_paths`
/// are both skipped, never a panic. Every path
/// [`crate::git::state::is_backlog_path`] rejects is dropped, so `apg/backlog/**`
/// and `apg/logs/**` never enter a plan name, as is every path that is not
/// repository-relative — empty, absolute, or carrying a `.` or `..` segment —
/// so a malformed `file` target (a planned File node at an absolute FQN, say)
/// contributes no path instead of reaching a HEAD-tree lookup that treats the
/// malformed path as a loud failure. The result is sorted and deduplicated.
pub fn plan_touched_files(
    name: StampName,
    records: &[Record],
    code_paths: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let (_, task_fqns, _) = selected_plan_members(name, records);

    // Every planned node in the store, keyed by FQN, as (kind, parent).
    let planned: BTreeMap<&str, (&str, &str)> = records
        .iter()
        .filter_map(|record| match record {
            Record::PlannedNode {
                fqn, kind, parent, ..
            } => Some((fqn.as_str(), (kind.as_str(), parent.as_str()))),
            _ => None,
        })
        .collect();

    // The kind of each selected task's rename/move edge; it decides how that
    // task's `target` destination resolves.
    let mut target_kinds: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for record in records {
        let (kind, from) = match record {
            Record::ModuleMove { from, .. } | Record::ModuleRename { from, .. } => ("module", from),
            Record::FileMove { from, .. } | Record::FileRename { from, .. } => ("file", from),
            Record::StructMove { from, .. } | Record::StructRename { from, .. } => ("struct", from),
            Record::FunctionMove { from, .. } | Record::FunctionRename { from, .. } => {
                ("function", from)
            }
            _ => continue,
        };
        if task_fqns.contains(&from.as_str()) {
            target_kinds.entry(from.as_str()).or_default().push(kind);
        }
    }

    let resolve = |fqn: &str, kind: &str| -> Vec<String> {
        if kind == "file" {
            return vec![fqn.to_string()];
        }
        match planned_file_above(&planned, fqn) {
            Some(path) => vec![path],
            None => code_paths.get(fqn).cloned().unwrap_or_default(),
        }
    };

    let mut paths: Vec<String> = Vec::new();
    for record in records {
        if let Record::Target { from, to } = record
            && task_fqns.contains(&from.as_str())
        {
            for kind in target_kinds.get(from.as_str()).into_iter().flatten() {
                paths.extend(resolve(to, kind));
            }
        } else if let Some((kind, from, to)) = operation_edge(record)
            && task_fqns.contains(&from)
        {
            paths.extend(resolve(to, kind));
        }
    }

    paths.retain(|path| !crate::git::state::is_backlog_path(path) && is_repo_relative_path(path));
    paths.sort();
    paths.dedup();
    paths
}

/// True when `path` is a repository-relative path a HEAD tree lookup can name:
/// non-empty, not absolute (a repo-relative path never starts with `/`), and
/// carrying no `.` or `..` segment. Anything else cannot be a tracked path, so
/// [`plan_touched_files`] drops it beside the excluded trees rather than
/// letting a malformed `file` target reach a HEAD-tree lookup.
pub(super) fn is_repo_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !Path::new(path).is_absolute()
        && !path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
}

/// One per-kind operation edge as `(kind, from, to)` — the task it belongs to
/// and the code FQN it names — or `None` for any other record.
fn operation_edge(record: &Record) -> Option<(&'static str, &str, &str)> {
    match record {
        Record::ModuleCreate { from, to }
        | Record::ModuleModify { from, to }
        | Record::ModuleDelete { from, to }
        | Record::ModuleMove { from, to }
        | Record::ModuleRename { from, to } => Some(("module", from, to)),
        Record::FileCreate { from, to }
        | Record::FileModify { from, to }
        | Record::FileDelete { from, to }
        | Record::FileMove { from, to }
        | Record::FileRename { from, to } => Some(("file", from, to)),
        Record::StructCreate { from, to }
        | Record::StructModify { from, to }
        | Record::StructDelete { from, to }
        | Record::StructMove { from, to }
        | Record::StructRename { from, to } => Some(("struct", from, to)),
        Record::FunctionCreate { from, to }
        | Record::FunctionModify { from, to }
        | Record::FunctionDelete { from, to }
        | Record::FunctionMove { from, to }
        | Record::FunctionRename { from, to } => Some(("function", from, to)),
        _ => None,
    }
}

/// The FQN of the nearest `kind == "file"` planned node above `fqn` in the plan
/// store's `parent` chain — the file a planned module, struct or function lands
/// in — or `None` when the chain ends without one.
fn planned_file_above<'a>(
    planned: &BTreeMap<&'a str, (&'a str, &'a str)>,
    fqn: &str,
) -> Option<String> {
    let mut current = fqn;
    // A malformed store's parent cycle ends the walk instead of looping.
    for _ in 0..=planned.len() {
        let (kind, parent) = *planned.get(current)?;
        if kind == "file" {
            return Some(current.to_string());
        }
        if parent.is_empty() {
            return None;
        }
        current = parent;
    }
    None
}

/// The FQN → repo-relative file path(s) map the branch database holds: the
/// already-scanned half of [`plan_touched_files`]'s target resolution.
///
/// - every `File` FQN maps to itself — a `File` FQN is its own path;
/// - every located `Struct` / `Function` maps to its single `path`;
/// - every `Module` maps to the files it directly `Contains` (a module may list
///   several).
///
/// A planned placeholder carries no location, so it is skipped: its FQN is
/// resolved through the plan store, never here. One `conn()` and four `MATCH`
/// reads, no per-FQN query, and the database is only ever read. The
/// session-backed twin for callers holding no [`ArtifactDb`] is
/// [`branch_code_paths_at`].
pub fn branch_code_paths(db: &ArtifactDb) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let conn = db.conn()?;
    let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();

    // A File FQN is its own repo-relative path; a planned placeholder is not
    // located code.
    for row in conn.query("MATCH (n:File) RETURN n.fqn, n.status")? {
        let fqn = row.first().map(|v| v.to_string()).unwrap_or_default();
        let status = row.get(1).map(|v| v.to_string()).unwrap_or_default();
        if status != "planned" {
            paths.insert(fqn.clone(), vec![fqn]);
        }
    }

    // A located Struct/Function maps to its single source path; a planned
    // placeholder's path is empty.
    for label in ["Struct", "Function"] {
        for row in conn.query(&format!("MATCH (n:{label}) RETURN n.fqn, n.path"))? {
            let fqn = row.first().map(|v| v.to_string()).unwrap_or_default();
            let path = row.get(1).map(|v| v.to_string()).unwrap_or_default();
            if !path.is_empty() {
                paths.insert(fqn, vec![path]);
            }
        }
    }

    // A Module maps to the files it directly contains.
    for row in conn.query("MATCH (m:Module)-[:Contains]->(f:File) RETURN m.fqn, f.fqn")? {
        let module = row.first().map(|v| v.to_string()).unwrap_or_default();
        let file = row.get(1).map(|v| v.to_string()).unwrap_or_default();
        paths.entry(module).or_default().push(file);
    }

    Ok(paths)
}

/// The FQN → repo-relative file path(s) map the branch graph holds, read over
/// the handle-free live session — the session-backed twin of
/// [`branch_code_paths`] for callers that hold no [`ArtifactDb`]. The same four
/// `query` requests through [`crate::session::request`] build the identical
/// map: a `File` FQN maps to itself unless `status = 'planned'`; a located
/// `Struct`/`Function` maps to its single `path`; a `Module` maps to the files
/// it directly `Contains`. A session or query `error` response is refused with
/// its message.
pub fn branch_code_paths_at(apg_root: &Path) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();

    // A File FQN is its own repo-relative path; a planned placeholder is not
    // located code.
    for row in session_query_rows(
        apg_root,
        "MATCH (n:File) RETURN n.fqn AS fqn, n.status AS status",
    )? {
        let fqn = session_cell(&row, "fqn");
        let status = session_cell(&row, "status");
        if status != "planned" {
            paths.insert(fqn.clone(), vec![fqn]);
        }
    }

    // A located Struct/Function maps to its single source path; a planned
    // placeholder's path is empty.
    for label in ["Struct", "Function"] {
        for row in session_query_rows(
            apg_root,
            &format!("MATCH (n:{label}) RETURN n.fqn AS fqn, n.path AS path"),
        )? {
            let fqn = session_cell(&row, "fqn");
            let path = session_cell(&row, "path");
            if !path.is_empty() {
                paths.insert(fqn, vec![path]);
            }
        }
    }

    // A Module maps to the files it directly contains.
    for row in session_query_rows(
        apg_root,
        "MATCH (m:Module)-[:Contains]->(f:File) RETURN m.fqn AS module, f.fqn AS file",
    )? {
        let module = session_cell(&row, "module");
        let file = session_cell(&row, "file");
        paths.entry(module).or_default().push(file);
    }

    Ok(paths)
}

/// The content sha a stamp is issued under — the single public entry point the
/// stamp issuer and the gate checker call.
///
/// Every arm ends in [`content_sha`]: this function never hashes anything
/// itself, so each name has one fold and one digest.
///
/// - [`StampName::Requirements`], [`StampName::Domain`],
///   [`StampName::Solution`] and [`StampName::Global`] fold
///   [`resolve_relevant_set`]'s entries.
/// - [`StampName::Implementation`] and [`StampName::ImplementationPhase`] fold
///   [`resolve_implementation_set`]'s.
/// - [`StampName::PlanSkeleton`], [`StampName::PlanPhase`],
///   [`StampName::PhasePreStart`] and [`StampName::PlanHolistic`] are the plan
///   store's sole composed read: the
///   store's content files come back as one buffer from
///   [`WorktreeContent::plan_store_bytes`] — every `phase-<n>.jsonl`, then every
///   `tasks-<n>.jsonl`, then `planned.jsonl`, with `progress.jsonl` excluded
///   because a status is not plan content — which decode as UTF-8 and parse
///   through [`parse_plan_records`] into the records handed to
///   [`resolve_plan_relevant_set`] — so no caller supplies a record slice it
///   cannot verify came from that store, and [`parse_plan_records`] stays the
///   only parse into [`Record`].
///
/// The spec and implementation resolvers fold durable node files as structured
/// node content (body, properties and sorted out-edges; in-edges excluded),
/// through the node-aware [`entry_for_path`]; non-node paths keep the raw
/// HEAD-work encoding.
///
/// An absent plan store is a named error, never a silent empty relevant set: a
/// plan name would otherwise stamp against nothing. A store that is not UTF-8
/// is a named error too, as is a malformed line (through
/// [`parse_plan_records`]). For the spec and implementation names `apg_root`
/// and `project` are inert — those names read no store.
pub fn stamp_sha(
    name: StampName,
    apg_root: &Path,
    project: &str,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
) -> anyhow::Result<String> {
    match name {
        StampName::Requirements | StampName::Domain | StampName::Solution | StampName::Global => {
            Ok(content_sha(&resolve_relevant_set(name, content)?))
        }
        StampName::Implementation | StampName::ImplementationPhase(_) => {
            Ok(content_sha(&resolve_implementation_set(content)?))
        }
        StampName::PlanSkeleton
        | StampName::PlanPhase(_)
        | StampName::PhasePreStart(_)
        | StampName::PlanHolistic => {
            let store = crate::specs::plan_store_dir(apg_root);
            let bytes = WorktreeContent::plan_store_bytes(apg_root, project).ok_or_else(|| {
                anyhow::anyhow!(
                    "stamp: no plan store for project `{project}` at `{}`",
                    store.display()
                )
            })?;
            let text = std::str::from_utf8(&bytes).map_err(|e| {
                anyhow::anyhow!("stamp: plan store `{}` is not UTF-8: {e}", store.display())
            })?;
            let records = parse_plan_records(text)?;
            Ok(content_sha(&resolve_plan_relevant_set(
                name, project, content, &records, code_paths,
            )?))
        }
    }
}

/// The content sha a stamp is issued under, with the plan records handed in
/// instead of read from the plan store — the pure records-injected twin of
/// [`stamp_sha`].
///
/// Every arm ends in [`content_sha`], exactly as [`stamp_sha`]'s:
///
/// - [`StampName::PlanSkeleton`], [`StampName::PlanPhase`],
///   [`StampName::PhasePreStart`] and [`StampName::PlanHolistic`] fold
///   [`resolve_plan_relevant_set`] over the supplied `records`; they read no
///   plan store and do no filesystem I/O.
/// - [`StampName::Requirements`], [`StampName::Domain`],
///   [`StampName::Solution`] and [`StampName::Global`] fold
///   [`resolve_relevant_set`]'s entries.
/// - [`StampName::Implementation`] and [`StampName::ImplementationPhase`] fold
///   [`resolve_implementation_set`]'s.
///
/// For the plan names this equals [`stamp_sha`] whenever `records` are the
/// records `load_store` returns: [`plan_definition_text`] (through
/// [`project_plan_definition`]) clears `plan_phase.status`,
/// `plan_phase.completion` and `task.status`, text-sorts the serialised lines
/// and drops `feedback`/`reviews` records, so the `load_store` records fold to
/// a byte-identical definition projection to
/// `parse_plan_records(WorktreeContent::plan_store_bytes(apg_root, project))`.
/// The tier and implementation names take no `apg_root`, `project` or store
/// read, the same as [`stamp_sha`].
pub fn stamp_sha_with_records(
    name: StampName,
    project: &str,
    content: &impl ContentSource,
    records: &[Record],
    code_paths: &BTreeMap<String, Vec<String>>,
) -> anyhow::Result<String> {
    match name {
        StampName::Requirements | StampName::Domain | StampName::Solution | StampName::Global => {
            Ok(content_sha(&resolve_relevant_set(name, content)?))
        }
        StampName::Implementation | StampName::ImplementationPhase(_) => {
            Ok(content_sha(&resolve_implementation_set(content)?))
        }
        StampName::PlanSkeleton
        | StampName::PlanPhase(_)
        | StampName::PhasePreStart(_)
        | StampName::PlanHolistic => Ok(content_sha(&resolve_plan_relevant_set(
            name, project, content, records, code_paths,
        )?)),
    }
}
