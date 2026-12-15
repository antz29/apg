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
use super::identity::WorktreeContent;
use super::relevant_set::{self, StampName};
use super::store::StampStore;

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
/// `apg_root` — and reads `db`'s FQN → path map only when the required set holds
/// a plan name, mirroring [`issue_stamp`](super::issue::issue_stamp); a
/// different assembly would make a valid stamp read stale.
///
/// Read-only: this issues no stamp, resolves no Feedback, appends no event and
/// takes no write lock, and it writes neither the log nor the plan store.
pub fn gate_refusal(
    apg_root: &Path,
    project: &str,
    records: &[Record],
    db: &ArtifactDb,
) -> anyhow::Result<GateRefusal> {
    let required = required_stamp_names(records, global_delta_touched(apg_root)?);

    let Some(store) = StampStore::open(apg_root)? else {
        return Ok(GateRefusal {
            missing: required.into_keys().collect(),
            stale: Vec::new(),
        });
    };
    let events: Vec<(u64, StampEvent)> = store.events()?;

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
        relevant_set::branch_code_paths(db)?
    } else {
        BTreeMap::new()
    };

    let mut refusal = GateRefusal {
        missing: Vec::new(),
        stale: Vec::new(),
    };
    for (rendered, name) in &required {
        let (_, kind) = relevant_set::parse_name(rendered).with_context(|| {
            format!("stamp: required name `{rendered}` is not a parsed stamp name")
        })?;
        match effective_stamp(&events, (*name, kind)) {
            None => refusal.missing.push(rendered.clone()),
            Some(sha) => {
                let expected =
                    relevant_set::stamp_sha(*name, apg_root, project, &content, &code_paths)?;
                if sha != expected {
                    refusal.stale.push(rendered.clone());
                }
            }
        }
    }
    Ok(refusal)
}

/// The log's current implementation-phase reviews: each phase number whose
/// effective `review:implementation-phase-<n>` stamp still matches a fresh
/// recomputation of that name's content sha, mapped to the sha.
///
/// This is the stamp-derived evidence the plan's completion verdict rests on: a
/// phase is review-valid only while its implementation-phase stamp is present
/// and current. The log is opened read-only through [`StampStore::open`], so an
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
/// Read-only: this issues no stamp, appends no event and takes no write lock.
pub fn implementation_phase_stamps(apg_root: &Path) -> anyhow::Result<BTreeMap<u32, String>> {
    let Some(store) = StampStore::open(apg_root)? else {
        return Ok(BTreeMap::new());
    };
    let events: Vec<(u64, StampEvent)> = store.events()?;

    let mut phases: BTreeSet<u32> = BTreeSet::new();
    for (_, event) in &events {
        if let StampEvent::StampIssued { name, .. } = event
            && let Ok((StampName::ImplementationPhase(number), "review")) =
                relevant_set::parse_name(name)
        {
            phases.insert(number);
        }
    }
    if phases.is_empty() {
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
    let code_paths = BTreeMap::new();

    let mut stamps = BTreeMap::new();
    for number in phases {
        let name = StampName::ImplementationPhase(number);
        let Some(sha) = effective_stamp(&events, (name, "review")) else {
            continue;
        };
        let expected = relevant_set::stamp_sha(name, apg_root, "", &content, &code_paths)?;
        if sha == expected {
            stamps.insert(number, sha.to_owned());
        }
    }
    Ok(stamps)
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
