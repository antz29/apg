//! The deterministic verify gate: the required stamp-name set and the read-only
//! sha comparison.
//!
//! [`required_stamp_names`] derives the aggregate set of names the plan's phase
//! state and the branch's spec delta require: the three tiers' `lint:` and
//! `review:` names, `review:global` when the merge-base delta touches
//! `apg/layers/global/**`, and — while any phase lacks its stored completion
//! latch — the plan boundary's skeleton, holistic and per-phase names.
//! [`global_delta_touched`]
//! reads that merge-base delta. [`gate_refusal`] compares each required name's
//! effective stamp — the highest-`seq` log entry whose recorded name denotes the
//! same stamp under [`relevant_set::parse_name`] — against a fresh recomputation
//! of the same content sha the issuer recorded, and names every missing or stale
//! name. [`implementation_phase_stamps`] folds the same log into the valid
//! implementation-phase review evidence. It opens the log read-only, so a gate
//! run issues no stamp, resolves no Feedback, writes nothing and takes no write
//! lock.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::artifacts::db::ArtifactDb;
use crate::git::{RepoStatusSource, StatusSource};
use crate::layers::Layer;
use crate::schema::Record;
use crate::specs;

use super::event::StampEvent;
use super::identity::{ContentSource, MemoryContentSource, WorktreeContent};
use super::relevant_set::{self, StampName};
use super::store::{StampLog, StampStore};

/// The aggregate set of stamp names the plan's phase state and the branch's
/// spec delta require, as rendered `<kind>:<scope>` name → typed [`StampName`].
///
/// The membership is exactly: the three tiers' `lint:` and `review:` names;
/// `review:global` if and only if `global_touched`; and, while any
/// [`Record::PlanPhase`] lacks the stored completion latch
/// (`completion != Some(true)`), the plan boundary's `review:plan-skeleton` and
/// `review:plan-holistic` plus one `review:plan-phase-<n>` per unlatched phase.
/// A phase is open iff it is not latched: `completion == Some(true)` is the
/// stored latch, so this set never consults the derived completion predicate:
/// a derived-complete phase that is not yet latched keeps its name. A latched
/// phase contributes no per-phase name, and once every phase is latched the
/// three plan-boundary names drop out too.
///
/// The map carries both halves the gate needs: the rendered string is exactly
/// the spelling [`super::relevant_set::parse_name`] accepts, while the typed name
/// is what [`super::relevant_set::stamp_sha`] folds the content under and what
/// [`effective_stamp`] matches an event's recorded name against — through the
/// same parser, so any accepted spelling denotes it. Ordered by the rendered
/// string, it is deterministic and deduplicated — two records naming one phase
/// yield one entry.
pub fn required_stamp_names(
    records: &[Record],
    global_touched: bool,
) -> BTreeMap<String, StampName> {
    let mut names: BTreeMap<String, StampName> = BTreeMap::new();
    for (rendered, name) in [
        ("lint:requirements", StampName::Requirements),
        ("review:requirements", StampName::Requirements),
        ("lint:domain", StampName::Domain),
        ("review:domain", StampName::Domain),
        ("lint:solution", StampName::Solution),
        ("review:solution", StampName::Solution),
    ] {
        names.insert(rendered.to_owned(), name);
    }
    if global_touched {
        names.insert("review:global".to_owned(), StampName::Global);
    }
    let mut open_phases = records.iter().filter_map(|record| match record {
        Record::PlanPhase {
            number, completion, ..
        } if *completion != Some(true) => Some(*number),
        _ => None,
    });
    if let Some(first) = open_phases.next() {
        names.insert("review:plan-skeleton".to_owned(), StampName::PlanSkeleton);
        names.insert("review:plan-holistic".to_owned(), StampName::PlanHolistic);
        for number in std::iter::once(first).chain(open_phases) {
            names.insert(
                format!("review:plan-phase-{number}"),
                StampName::PlanPhase(number),
            );
        }
    }
    names
}

/// Whether the branch's `apg/layers/global/**` differs from the merge-base
/// with the repo's default branch — the input that makes `review:global`
/// required.
///
/// `true` when a path under the layout's global layer was added, removed, or
/// carries different bytes on the branch (the working tree rooted at
/// `apg_root`) than in the merge-base tree. The layout directory inside the
/// checkout is resolved exactly as
/// [`change_set_spec_delta`](crate::plan_cmd::verify::change_set_spec_delta)
/// resolves it — `apg_root` stripped of the checkout root, else
/// [`specs::LAYOUT`] — and the layer path comes from the layer catalog, never
/// a restated literal.
///
/// **Fail-safe — the whole branch is the delta.** An unavailable default
/// branch, default ref, branch tip or merge-base, and a base tree carrying no
/// parseable durable spec (`<layout>/layers/**/*.json` absent or unparseable),
/// all return `true`, mirroring `change_set_spec_delta`'s degenerate case. It
/// never returns `false` on an unavailable base: a missing law review must not
/// silently pass.
///
/// Impure: opens the repository, reads git objects and the working tree.
pub fn global_delta_touched(apg_root: &Path) -> anyhow::Result<bool> {
    let identity = crate::git::repo_identity(apg_root)?;
    let root = std::fs::canonicalize(apg_root).ok();
    let layout = root
        .as_ref()
        .and_then(|p| p.strip_prefix(&identity.checkout_root).ok())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(specs::LAYOUT));
    let layers = format!("{}/{}/", layout.display(), crate::layers::LAYERS_DIR);

    // The merge-base tree's global-layer blobs. `None` ⇒ the base is absent
    // (no default branch, no ref, no merge-base, or no parseable durable spec
    // there), which collapses to the whole-branch delta below.
    let base_global: Option<BTreeMap<String, Vec<u8>>> = (|| {
        let default = identity.default_branch.as_deref()?;
        // Refs are shared across linked worktrees, so the main-root repo
        // resolves both the default and the project branch by name.
        let repo = git2::Repository::open(&identity.main_root).ok()?;
        let default_commit = repo
            .find_reference(&format!("refs/heads/{default}"))
            .or_else(|_| repo.find_reference(&format!("refs/remotes/origin/{default}")))
            .ok()?
            .peel_to_commit()
            .ok()?;
        let checkout_repo = git2::Repository::open(&identity.checkout_root).ok();
        let branch_commit = match identity.branch.as_deref() {
            Some(branch) => repo
                .find_reference(&format!("refs/heads/{branch}"))
                .ok()?
                .peel_to_commit()
                .ok()?,
            None => checkout_repo.as_ref()?.head().ok()?.peel_to_commit().ok()?,
        };
        let base_oid = repo
            .merge_base(branch_commit.id(), default_commit.id())
            .ok()?;
        let base_tree = repo.find_commit(base_oid).ok()?.tree().ok()?;

        let global = format!("{layers}{}/", Layer::Global.layer_dir());
        let mut any_spec = false;
        let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        base_tree
            .walk(git2::TreeWalkMode::PreOrder, |root, entry| {
                if entry.kind() != Some(git2::ObjectType::Blob) {
                    return 0;
                }
                let name = entry.name().unwrap_or_default();
                let path = format!("{root}{name}");
                if !name.ends_with(".json") || !path.starts_with(&layers) {
                    return 0;
                }
                if let Ok(blob) = repo.find_blob(entry.id()) {
                    if serde_json::from_slice::<crate::layers::NodeFile>(blob.content()).is_ok() {
                        any_spec = true;
                    }
                    if path.starts_with(&global) {
                        blobs.insert(path, blob.content().to_vec());
                    }
                }
                0
            })
            .ok()?;
        if any_spec { Some(blobs) } else { None }
    })();
    let Some(base_global) = base_global else {
        return Ok(true);
    };

    // The branch side: the working tree's global-layer node files, keyed by
    // their repo-relative path so they compare against the base tree walk.
    let mut branch_global: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    collect_global_node_files(
        &root
            .as_deref()
            .unwrap_or(apg_root)
            .join(crate::layers::LAYERS_DIR)
            .join(Layer::Global.layer_dir()),
        &identity.checkout_root,
        &mut branch_global,
    )?;
    Ok(branch_global != base_global)
}

/// The boundary a write crosses, keyed by the predecessor set it must satisfy.
///
/// It is the one key the predecessor map renders, and it exists because a bare
/// [`Layer`] cannot separate the plans layer's two plan boundaries, while a bare
/// [`StampName`] would make `Solution` → `Domain` a layer-write rule rather than
/// the phase-add rule. The mapping, by rendered `<kind>:<scope>` name:
///
/// - `LayerWrite(Layer::Requirements)` → `[review:global]` iff the delta touches
///   `apg/layers/global/**`, else `[]`;
/// - `LayerWrite(Layer::Domain)` → `[review:requirements]`;
/// - `LayerWrite(Layer::Solution)` → `[review:domain]`;
/// - `LayerWrite(Layer::Plans)` → the same set as [`Stage::PhaseAdd`]: a
///   plans-layer record is a store record under `apg/.trans/plan/` and no node
///   file ever carries that layer, so the write path never constructs it;
/// - `LayerWrite(Layer::Implementation)` and `LayerWrite(Layer::Global)` → `[]`;
/// - [`Stage::PhaseAdd`] → `[review:solution]` plus `[review:global]` iff the
///   delta touches the global layer, the arm requirement
///   `plan-authoring-requires-the-spec-review` names;
/// - [`Stage::FirstTaskAdd`] → `[review:plan-skeleton]` alone.
///
/// [`StampName::PhasePreStart`] and [`StampName::ImplementationPhase`] are
/// neither keys nor returned values: the first-start boundary and the
/// implementation-phase arms name them straight to the predecessor check from
/// plan state.
///
/// Declared before its consumer: the unit that maps it lands first and adds no
/// variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// A durable node-file write touching that layer.
    LayerWrite(Layer),
    /// The plan's first record, written by `apg plan phase add`.
    PhaseAdd,
    /// The first `apg plan task add` into a phase whose member set is empty.
    FirstTaskAdd,
}

/// The typed review names the write at `stage` requires, in ascending
/// rendered-name order and deduplicated.
///
/// It is the pure map [`Stage`] renders: `global_touched` is the caller's
/// [`global_delta_touched`] answer and the only input beyond the stage, and
/// every arm is exactly the mapping the [`Stage`] doc states. The order is the
/// rendered `<kind>:<scope>` string's — the inverse of
/// [`relevant_set::parse_name`] — so `review:global` sorts before
/// `review:solution` and the two-name arms list [`StampName::Global`] first.
/// [`StampName::PhasePreStart`] and [`StampName::ImplementationPhase`] are never
/// returned: plan state names them straight to the predecessor check.
///
/// Pure: no stamp log, no [`ArtifactDb`], no plan records, no filesystem.
pub fn predecessor_requirements(stage: Stage, global_touched: bool) -> Vec<StampName> {
    match stage {
        Stage::LayerWrite(Layer::Requirements) => {
            if global_touched {
                vec![StampName::Global]
            } else {
                Vec::new()
            }
        }
        Stage::LayerWrite(Layer::Domain) => vec![StampName::Requirements],
        Stage::LayerWrite(Layer::Solution) => vec![StampName::Domain],
        Stage::LayerWrite(Layer::Plans) | Stage::PhaseAdd => {
            let mut names = Vec::new();
            if global_touched {
                names.push(StampName::Global);
            }
            names.push(StampName::Solution);
            names
        }
        Stage::LayerWrite(Layer::Implementation | Layer::Global) => Vec::new(),
        Stage::FirstTaskAdd => vec![StampName::PlanSkeleton],
    }
}

/// The required stamp names that block verify, split into the names the log
/// never recorded and the names it recorded under a stale content sha.
///
/// Both lists carry the rendered `<kind>:<scope>` names in ascending order, each
/// name once: [`required_stamp_names`] iterates in that order and a name lands
/// in at most one list.
#[derive(Debug, PartialEq, Eq)]
pub struct GateRefusal {
    /// Required names with no effective `stamp-issued` in the folded log — the
    /// log is absent entirely, or the name was never stamped.
    pub missing: Vec<String>,
    /// Required names whose effective stamp's `sha` differs from the sha the
    /// current worktree content recomputes — the content changed after it was
    /// stamped.
    pub stale: Vec<String>,
}

/// The `sha` of the highest-`seq` `stamp-issued` event whose recorded name
/// denotes the same stamp as `required` — the same [`StampName`] under the same
/// kind — through [`relevant_set::parse_name`], so every spelling the parser
/// accepts matches: a padded `review:plan-phase-01` satisfies
/// `review:plan-phase-1`. `events` is in ascending `seq` order, so a later
/// matching event supersedes an earlier one. Pure: no I/O, no clock.
pub(super) fn effective_stamp<'a>(
    events: &'a [(u64, StampEvent)],
    required: (StampName, &str),
) -> Option<&'a str> {
    let mut effective = None;
    for (_, event) in events {
        if let StampEvent::StampIssued { sha, name, .. } = event
            && relevant_set::parse_name(name).is_ok_and(|parsed| parsed == required)
        {
            effective = Some(sha.as_str());
        }
    }
    effective
}

/// Names every required stamp name whose effective stamp is missing or stale —
/// the read-only half of the verify gate.
///
/// The required set comes from [`required_stamp_names`], fed the branch's
/// merge-base `apg/layers/global/**` delta through [`global_delta_touched`]
/// (never a separately derived flag). The log is opened read-only through
/// [`StampStore::open`], and an absent log means every required name is
/// [`missing`](GateRefusal::missing), so nothing is hashed. Otherwise each
/// required name is matched against the events through [`effective_stamp`]: a
/// name no `stamp-issued` event denotes is missing, and one whose effective
/// `sha` differs from [`relevant_set::stamp_sha`]'s fresh recomputation is stale.
///
/// The recomputation builds exactly the [`WorktreeContent`] the issuer did — one
/// `RepoStatusSource::scan` capture over the repository discovered at
/// `apg_root` — and reads the branch's FQN → path map over the live session
/// ([`relevant_set::branch_code_paths_at`]) only when the required set holds a
/// plan name, mirroring [`issue_stamp`](super::issue::issue_stamp); a different
/// assembly would make a valid stamp read stale.
///
/// This is a thin wrapper over [`gate_refusal_at`], kept for callers that still
/// hold an [`ArtifactDb`]; `_db` is unused.
///
/// Read-only: this issues no stamp, resolves no Feedback, appends no event and
/// takes no write lock, and it writes neither the log nor the plan store.
pub fn gate_refusal(
    apg_root: &Path,
    project: &str,
    records: &[Record],
    _db: &ArtifactDb,
) -> anyhow::Result<GateRefusal> {
    gate_refusal_at(apg_root, project, records)
}

/// The session-backed implementation of [`gate_refusal`] — names every required
/// stamp name whose effective stamp is missing or stale, reading the branch's
/// FQN → path map over the live session rather than an [`ArtifactDb`]. It
/// gathers the branch delta, log, content source and code-path map, then
/// decides through [`gate_refusal_with_log`].
///
/// Read-only: this issues no stamp, resolves no Feedback, appends no event and
/// takes no write lock, and it writes neither the log nor the plan store.
pub fn gate_refusal_at(
    apg_root: &Path,
    project: &str,
    records: &[Record],
) -> anyhow::Result<GateRefusal> {
    let global_touched = global_delta_touched(apg_root)?;
    let required = required_stamp_names(records, global_touched);

    let Some(store) = StampStore::open(apg_root)? else {
        return Ok(GateRefusal {
            missing: required.into_keys().collect(),
            stale: Vec::new(),
        });
    };
    let log = StampLog::from_events(store.events()?);

    let repo = git2::Repository::discover(apg_root).with_context(|| {
        format!(
            "stamp: discovering the repository for `{}`",
            apg_root.display()
        )
    })?;
    let status = RepoStatusSource::scan(&repo)
        .capture()
        .context("stamp: capturing the worktree status")?;
    let content = WorktreeContent {
        repo: &repo,
        status: &status,
    };
    let code_paths = if required.values().any(|name| {
        matches!(
            name,
            StampName::PlanSkeleton
                | StampName::PlanPhase(_)
                | StampName::PhasePreStart(_)
                | StampName::PlanHolistic
        )
    }) {
        relevant_set::branch_code_paths_at(apg_root)?
    } else {
        BTreeMap::new()
    };

    gate_refusal_with_log(
        apg_root,
        project,
        records,
        global_touched,
        &log,
        &content,
        &code_paths,
    )
}

/// The pure decision core of [`gate_refusal_at`]: names every required stamp
/// name whose effective stamp in `log` is missing or stale, recomputing each
/// present name's content sha over the injected `content` and `code_paths`
/// alone.
///
/// `records` and `global_touched` feed [`required_stamp_names`], `log` is the
/// folded event sequence [`effective_stamp`] matches against, `content` is the
/// [`ContentSource`] [`relevant_set::stamp_sha`] folds over and `code_paths` is
/// the branch graph's FQN → path map a plan name's touched files resolve
/// through. No repository, status capture, redb log or session is opened here:
/// the caller gathers those and hands them in.
///
/// An empty log leaves every required name missing, so nothing is hashed.
pub fn gate_refusal_with_log(
    apg_root: &Path,
    project: &str,
    records: &[Record],
    global_touched: bool,
    log: &StampLog,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
) -> anyhow::Result<GateRefusal> {
    let required = required_stamp_names(records, global_touched);
    let events = log.events();
    let mut refusal = GateRefusal {
        missing: Vec::new(),
        stale: Vec::new(),
    };
    for (rendered, name) in &required {
        let (_, kind) = relevant_set::parse_name(rendered).with_context(|| {
            format!("stamp: required name `{rendered}` is not a parsed stamp name")
        })?;
        match effective_stamp(events, (*name, kind)) {
            None => refusal.missing.push(rendered.clone()),
            Some(sha) => {
                let expected =
                    relevant_set::stamp_sha(*name, apg_root, project, content, code_paths)?;
                if sha != expected {
                    refusal.stale.push(rendered.clone());
                }
            }
        }
    }
    Ok(refusal)
}

/// Refuses unless every predecessor in `required` holds a present, current
/// `review:` stamp — the write-path gate beside [`gate_refusal`], the verify
/// gate's read.
///
/// `required` is exactly the typed slice [`predecessor_requirements`] returns,
/// plus the plan-state names a phase boundary passes straight through; its
/// rendering, matching and recomputation are [`require_predecessor_with_log`]'s.
/// This wrapper gathers the store log read-only through [`StampStore::open`] (so
/// an absent log or one holding no event means every required name is missing
/// and nothing is hashed), the one `RepoStatusSource::scan` capture over the
/// repository discovered at `apg_root`, and — for the plan names
/// ([`StampName::PlanSkeleton`], [`StampName::PlanPhase`],
/// [`StampName::PhasePreStart`], [`StampName::PlanHolistic`]) — the branch
/// FQN → path map through [`relevant_set::branch_code_paths_at`] over the
/// handle-free live session request, whose session or query error is refused
/// rather than degrading. An empty `required` accepts and reads nothing.
/// `project` feeds [`relevant_set::stamp_sha`] exactly as it does for the
/// issuer, because a plan name hashes the synthetic `{project}/plan.*` paths;
/// the tier names ignore it.
///
/// Read-only: it writes neither the log nor the plan store, appends no event and
/// takes no write lock.
pub fn require_predecessor(
    apg_root: &Path,
    project: &str,
    required: &[StampName],
) -> anyhow::Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    let log = match StampStore::open(apg_root)? {
        Some(store) => StampLog::from_events(store.events()?),
        None => StampLog::new(),
    };
    if log.events().is_empty() {
        return require_predecessor_with_log(
            apg_root,
            project,
            required,
            &log,
            &MemoryContentSource::default(),
            &BTreeMap::new(),
        );
    }
    let repo = git2::Repository::discover(apg_root).with_context(|| {
        format!(
            "stamp: discovering the repository for `{}`",
            apg_root.display()
        )
    })?;
    let status = RepoStatusSource::scan(&repo)
        .capture()
        .context("stamp: capturing the worktree status")?;
    let content = WorktreeContent {
        repo: &repo,
        status: &status,
    };
    let code_paths = if required.iter().any(|name| {
        matches!(
            name,
            StampName::PlanSkeleton
                | StampName::PlanPhase(_)
                | StampName::PhasePreStart(_)
                | StampName::PlanHolistic
        )
    }) {
        relevant_set::branch_code_paths_at(apg_root)?
    } else {
        BTreeMap::new()
    };
    require_predecessor_with_log(apg_root, project, required, &log, &content, &code_paths)
}

/// The pure decision core of [`require_predecessor`]: refuses unless every
/// predecessor in `required` holds a present, current `review:` stamp in `log`,
/// recomputing each present name's content sha over the injected `content` and
/// `code_paths` alone.
///
/// Each entry is rendered for the refusal text as the inverse of
/// [`relevant_set::parse_name`] spells it — `review:requirements`,
/// `review:domain`, `review:solution`, `review:global`, `review:plan-skeleton`,
/// `review:plan-holistic`, and `review:plan-phase-<n>`,
/// `review:phase-pre-start-<n>`, `review:implementation-phase-<n>` — and matched
/// through [`effective_stamp`] with kind `"review"`. An empty `required` accepts
/// and reads nothing. An empty `log` names every required predecessor missing
/// and hashes nothing; otherwise each name a `stamp-issued` event denotes has
/// its sha recomputed through [`relevant_set::stamp_sha`], and a name whose
/// effective `sha` differs from the fresh recomputation is stale. No repository,
/// status capture, redb log or session is opened here: the caller gathers those
/// and hands them in. `project` feeds [`relevant_set::stamp_sha`] exactly as
/// the issuer does.
pub fn require_predecessor_with_log(
    apg_root: &Path,
    project: &str,
    required: &[StampName],
    log: &StampLog,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
) -> anyhow::Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    // The exact inverse of `parse_name`'s vocabulary for the `review` kind.
    let render = |name: StampName| -> String {
        match name {
            StampName::Requirements => "review:requirements".to_owned(),
            StampName::Domain => "review:domain".to_owned(),
            StampName::Solution => "review:solution".to_owned(),
            StampName::Global => "review:global".to_owned(),
            StampName::PlanSkeleton => "review:plan-skeleton".to_owned(),
            StampName::PlanPhase(number) => format!("review:plan-phase-{number}"),
            StampName::PhasePreStart(number) => format!("review:phase-pre-start-{number}"),
            StampName::PlanHolistic => "review:plan-holistic".to_owned(),
            StampName::ImplementationPhase(number) => {
                format!("review:implementation-phase-{number}")
            }
            StampName::Implementation => unreachable!(
                "a predecessor name is a review name; `implementation` has no `<kind>:<scope>` spelling"
            ),
        }
    };

    let events = log.events();
    let mut missing: Vec<String> = Vec::new();
    let mut stale: Vec<String> = Vec::new();
    if events.is_empty() {
        missing.extend(required.iter().copied().map(render));
    } else {
        for name in required {
            match effective_stamp(events, (*name, "review")) {
                None => missing.push(render(*name)),
                Some(sha) => {
                    let expected =
                        relevant_set::stamp_sha(*name, apg_root, project, content, code_paths)?;
                    if sha != expected {
                        stale.push(render(*name));
                    }
                }
            }
        }
    }

    if missing.is_empty() && stale.is_empty() {
        return Ok(());
    }
    let mut evidence: Vec<String> = Vec::new();
    if !missing.is_empty() {
        evidence.push(format!("missing: {}", missing.join(", ")));
    }
    if !stale.is_empty() {
        evidence.push(format!(
            "stale (the content changed since the stamp was issued): {}",
            stale.join(", ")
        ));
    }
    let fix = match project.is_empty() {
        true => "`apg plan stamp <project> <name>`".to_owned(),
        false => format!("`apg plan stamp {project} <name>`"),
    };
    anyhow::bail!(
        "refused: the predecessor stamp evidence is incomplete — {} — issue each predecessor with {fix} (a stale stamp must be re-issued)",
        evidence.join("; ")
    )
}

/// The records-injected twin of [`require_predecessor_with_log`]: refuses
/// unless every predecessor in `required` holds a present, current `review:`
/// stamp in `log`, recomputing each present name's content sha through
/// [`relevant_set::stamp_sha_with_records`] over the injected `content`,
/// `records` and `code_paths` alone.
///
/// Identical refusal semantics and wording to
/// [`require_predecessor_with_log`] — the same rendered names, the same
/// `missing`/`stale` evidence and the same fix line — but with no `apg_root`
/// parameter: no plan store, filesystem entry or repository is read here.
/// `records` are the plan records the caller supplies and `project` feeds
/// [`relevant_set::stamp_sha_with_records`] exactly as the issuer does.
pub fn require_predecessor_with_log_records(
    project: &str,
    required: &[StampName],
    log: &StampLog,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
    records: &[Record],
) -> anyhow::Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    // The exact inverse of `parse_name`'s vocabulary for the `review` kind.
    let render = |name: StampName| -> String {
        match name {
            StampName::Requirements => "review:requirements".to_owned(),
            StampName::Domain => "review:domain".to_owned(),
            StampName::Solution => "review:solution".to_owned(),
            StampName::Global => "review:global".to_owned(),
            StampName::PlanSkeleton => "review:plan-skeleton".to_owned(),
            StampName::PlanPhase(number) => format!("review:plan-phase-{number}"),
            StampName::PhasePreStart(number) => format!("review:phase-pre-start-{number}"),
            StampName::PlanHolistic => "review:plan-holistic".to_owned(),
            StampName::ImplementationPhase(number) => {
                format!("review:implementation-phase-{number}")
            }
            StampName::Implementation => unreachable!(
                "a predecessor name is a review name; `implementation` has no `<kind>:<scope>` spelling"
            ),
        }
    };

    let events = log.events();
    let mut missing: Vec<String> = Vec::new();
    let mut stale: Vec<String> = Vec::new();
    if events.is_empty() {
        missing.extend(required.iter().copied().map(render));
    } else {
        for name in required {
            match effective_stamp(events, (*name, "review")) {
                None => missing.push(render(*name)),
                Some(sha) => {
                    let expected = relevant_set::stamp_sha_with_records(
                        *name, project, content, records, code_paths,
                    )?;
                    if sha != expected {
                        stale.push(render(*name));
                    }
                }
            }
        }
    }

    if missing.is_empty() && stale.is_empty() {
        return Ok(());
    }
    let mut evidence: Vec<String> = Vec::new();
    if !missing.is_empty() {
        evidence.push(format!("missing: {}", missing.join(", ")));
    }
    if !stale.is_empty() {
        evidence.push(format!(
            "stale (the content changed since the stamp was issued): {}",
            stale.join(", ")
        ));
    }
    let fix = match project.is_empty() {
        true => "`apg plan stamp <project> <name>`".to_owned(),
        false => format!("`apg plan stamp {project} <name>`"),
    };
    anyhow::bail!(
        "refused: the predecessor stamp evidence is incomplete — {} — issue each predecessor with {fix} (a stale stamp must be re-issued)",
        evidence.join("; ")
    )
}

/// The log's current implementation-phase reviews: each phase number whose
/// effective `review:implementation-phase-<n>` stamp still matches a fresh
/// recomputation of that name's content sha, mapped to the sha.
///
/// This is the stamp-derived evidence the plan's completion verdict rests on: a
/// phase is complete only when it owns a non-empty task set, every task is
/// `done` or `cancelled`, its implementation-phase stamp is present and
/// current, and zero open Feedback reviews it or its tasks. The log is opened
/// read-only through [`StampStore::open`], so an
/// absent log is the empty map, as is a log recording no implementation-phase
/// name — nothing is hashed in either case. Every other recorded name is
/// ignored (the tier and plan names, and a `lint:` implementation-phase name,
/// which asserts something different).
///
/// The recomputation is [`relevant_set::stamp_sha`]'s
/// [`StampName::ImplementationPhase`] arm over exactly the [`WorktreeContent`]
/// the issuer built — one `RepoStatusSource::scan` capture over the repository
/// discovered at `apg_root` — whose `project` and code-path inputs are inert for
/// that name. A stamp whose recorded sha differs from that fresh sha is stale
/// and dropped: the evidence is the current content, never a recorded claim.
///
/// This wrapper gathers the store log and worktree content, then decides
/// through [`implementation_phase_stamps_with_log`].
///
/// Read-only: this issues no stamp, appends no event and takes no write lock.
pub fn implementation_phase_stamps(apg_root: &Path) -> anyhow::Result<BTreeMap<u32, String>> {
    let Some(store) = StampStore::open(apg_root)? else {
        return Ok(BTreeMap::new());
    };
    let log = StampLog::from_events(store.events()?);
    let has_review = log.events().iter().any(|(_, event)| {
        matches!(
            event,
            StampEvent::StampIssued { name, .. }
                if matches!(
                    relevant_set::parse_name(name),
                    Ok((StampName::ImplementationPhase(_), "review"))
                )
        )
    });
    if !has_review {
        return Ok(BTreeMap::new());
    }

    let repo = git2::Repository::discover(apg_root).with_context(|| {
        format!(
            "stamp: discovering the repository for `{}`",
            apg_root.display()
        )
    })?;
    let status = RepoStatusSource::scan(&repo)
        .capture()
        .context("stamp: capturing the worktree status")?;
    let content = WorktreeContent {
        repo: &repo,
        status: &status,
    };
    implementation_phase_stamps_with_log(apg_root, &log, &content)
}

/// The pure decision core of [`implementation_phase_stamps`]: the phase numbers
/// `log` records a `review:` implementation-phase stamp for whose effective
/// `sha` still matches a fresh recomputation over the injected `content`.
///
/// A log recording no such name hashes nothing and returns the empty map, as
/// does an empty log. Every other recorded name — the tier and plan names, and
/// a `lint:` implementation-phase name — is ignored. `relevant_set::stamp_sha`'s
/// [`StampName::ImplementationPhase`] arm ignores `apg_root` and `project`;
/// they are passed for the same identity the issuer stamps under. A recorded
/// sha differing from the fresh recomputation is stale and dropped: the
/// evidence is the current content, never a recorded claim. No repository,
/// status capture, redb log or session is opened here.
pub fn implementation_phase_stamps_with_log(
    apg_root: &Path,
    log: &StampLog,
    content: &impl ContentSource,
) -> anyhow::Result<BTreeMap<u32, String>> {
    let events = log.events();
    let mut phases: BTreeSet<u32> = BTreeSet::new();
    for (_, event) in events {
        if let StampEvent::StampIssued { name, .. } = event
            && let Ok((StampName::ImplementationPhase(number), "review")) =
                relevant_set::parse_name(name)
        {
            phases.insert(number);
        }
    }
    let code_paths = BTreeMap::new();
    let mut stamps = BTreeMap::new();
    for number in phases {
        let name = StampName::ImplementationPhase(number);
        let Some(sha) = effective_stamp(events, (name, "review")) else {
            continue;
        };
        let expected = relevant_set::stamp_sha(name, apg_root, "", content, &code_paths)?;
        if sha == expected {
            stamps.insert(number, sha.to_owned());
        }
    }
    Ok(stamps)
}

/// The log's current review stamps: every distinct `review:` name the log
/// records whose effective `stamp-issued` sha still matches a fresh
/// recomputation of that name's content sha.
///
/// This wrapper opens the stamp log read-only through [`StampStore::open`],
/// gathers the one [`RepoStatusSource::scan`] capture over the repository
/// discovered at `apg_root` and — only when the log records a plan review name
/// ([`StampName::PlanSkeleton`], [`StampName::PlanPhase`],
/// [`StampName::PhasePreStart`], [`StampName::PlanHolistic`]) — the branch
/// graph's FQN → path map through [`relevant_set::branch_code_paths_at`] over
/// the handle-free live session request (no `ArtifactDb::open_read_only`), then
/// decides through [`current_review_stamps_with_log`].
///
/// An absent log is the empty list, as is a log recording no review name —
/// nothing is gathered or hashed in either case. Read-only: this issues no
/// stamp, appends no event and takes no write lock.
pub fn current_review_stamps(apg_root: &Path, project: &str) -> anyhow::Result<Vec<StampName>> {
    let Some(store) = StampStore::open(apg_root)? else {
        return Ok(Vec::new());
    };
    let log = StampLog::from_events(store.events()?);

    let mut names: Vec<StampName> = Vec::new();
    for (_, event) in log.events() {
        if let StampEvent::StampIssued { name, .. } = event
            && let Ok((stamp, "review")) = relevant_set::parse_name(name)
            && !names.contains(&stamp)
        {
            names.push(stamp);
        }
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }

    let repo = git2::Repository::discover(apg_root).with_context(|| {
        format!(
            "stamp: discovering the repository for `{}`",
            apg_root.display()
        )
    })?;
    let status = RepoStatusSource::scan(&repo)
        .capture()
        .context("stamp: capturing the worktree status")?;
    let content = WorktreeContent {
        repo: &repo,
        status: &status,
    };
    let code_paths = if names.iter().any(|name| {
        matches!(
            name,
            StampName::PlanSkeleton
                | StampName::PlanPhase(_)
                | StampName::PhasePreStart(_)
                | StampName::PlanHolistic
        )
    }) {
        relevant_set::branch_code_paths_at(apg_root)?
    } else {
        BTreeMap::new()
    };

    current_review_stamps_with_log(apg_root, project, &log, &content, &code_paths)
}

/// The pure decision core of [`current_review_stamps`]: every distinct
/// `review:` stamp name `log` records whose effective `stamp-issued` sha still
/// matches a fresh recomputation of that name's content sha over the injected
/// `content` and `code_paths`.
///
/// `lint:` names and non-`stamp-issued` events are ignored: a review stamp is
/// the evidence the change-set's staged-flow stage is derived from. Each name
/// is matched through [`effective_stamp`] (the highest-`seq` log entry denoting
/// it under [`relevant_set::parse_name`], every accepted spelling alike) and
/// kept only when its recorded `sha` equals [`relevant_set::stamp_sha`]'s fresh
/// recomputation. A recorded name whose sha differs is stale and dropped: the
/// evidence is the current content, never a recorded claim.
///
/// Returned once per distinct [`StampName`] in the log's `seq` order of first
/// appearance. An empty log, or one recording no review name, hashes nothing
/// and returns the empty list. No repository, status capture, redb log or
/// session is opened here: the caller gathers those and hands them in.
/// `code_paths` is the branch graph's FQN → path map a plan review name's
/// touched files resolve through.
pub fn current_review_stamps_with_log(
    apg_root: &Path,
    project: &str,
    log: &StampLog,
    content: &impl ContentSource,
    code_paths: &BTreeMap<String, Vec<String>>,
) -> anyhow::Result<Vec<StampName>> {
    let events = log.events();
    let mut names: Vec<StampName> = Vec::new();
    for (_, event) in events {
        if let StampEvent::StampIssued { name, .. } = event
            && let Ok((stamp, "review")) = relevant_set::parse_name(name)
            && !names.contains(&stamp)
        {
            names.push(stamp);
        }
    }
    let mut current = Vec::new();
    for name in names {
        let Some(sha) = effective_stamp(events, (name, "review")) else {
            continue;
        };
        let expected = relevant_set::stamp_sha(name, apg_root, project, content, code_paths)?;
        if sha == expected {
            current.push(name);
        }
    }
    Ok(current)
}

/// Collect every `*.json` file under `dir` into `out`, keyed by its path
/// relative to `checkout_root`. A missing directory is an empty layer; any
/// other read failure is an error, never a silent absence.
fn collect_global_node_files(
    dir: &Path,
    checkout_root: &Path,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(anyhow::anyhow!("stamp: read {}: {e}", dir.display())),
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            collect_global_node_files(&path, checkout_root, out)?;
        } else if path.extension().is_some_and(|ext| ext == "json") {
            let key = path
                .strip_prefix(checkout_root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(key, std::fs::read(&path)?);
        }
    }
    Ok(())
}
