//! Spec/plan serialization (SPEC R4/R5) and the `apg scan` re-ingest of the
//! transient `apg/.trans/` legs.
//!
//! Layout (a committed `apg/` dir at the repo root, gitignored `apg/.trans/`):
//! - `apg/layers/` — the durable node-file store (SPEC §4.1), ingested by
//!   `layers::ingest_tree`.
//! - `apg/.trans/plan` — the plan store of the checkout (gitignored).
//! - `apg/.trans/plans/<project>.jsonl` — the plans-tier transient file
//!   (gitignored) carrying feedback on plan nodes; not the plan.
//! - `apg/.trans/<tier>/<project>.jsonl` — the five feedback tier mirrors
//!   (requirements/domain/solution/implementation/global): review feedback
//!   sits in the tier dir of its attached node (SPEC §5).
//!
//! All records are the unified-JSONL `Record` enum: canonical FQNs, no opaque
//! ids. `apg scan` re-ingests the layers tree plus the transient plan leg and
//! the feedback mirrors into the DB.

use std::path::{Path, PathBuf};

use crate::layers::Layer;
use crate::schema::Record;

/// The committed `apg/` root layout.
pub const LAYOUT: &str = "apg";
/// The gitignored transient subdir.
pub const TRANS: &str = ".trans";
/// The gitignored scratch subdir; only markdown research results live there.
pub const SCRATCH: &str = ".scratch";

/// Walks up from `start` looking for the committed `apg/` layout root (a
/// directory named `apg` carrying the gitignored `apg/.trans/` subdir, which
/// `apg scan`/`apg init` create). The `apg/` name is shared, so the transient
/// marker disambiguates the repo's layout root from an unrelated dir.
pub fn find_apg_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start;
    loop {
        let cand = cur.join(LAYOUT);
        if cand.is_dir() && is_apg_layout_root(&cand) {
            return Some(cand);
        }
        cur = cur.parent()?;
    }
}

/// Finds the project's `apg/` layout root (walking up from `dir`) or creates
/// one at `<dir>/apg` (with `.trans/`) if none exists.
pub fn find_or_create_apg_root(dir: &Path) -> PathBuf {
    if let Some(apg) = find_apg_root(dir) {
        return apg;
    }
    let apg = dir.join(LAYOUT);
    std::fs::create_dir_all(apg.join(TRANS)).unwrap();
    apg
}

/// True when `dir` is the repo's committed `apg/` layout root (it carries the
/// gitignored transient subdir, created by `apg scan`/`apg init`).
pub fn is_apg_layout_root(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n == LAYOUT) && dir.join(TRANS).is_dir()
}

/// The plan-store directory of a checkout: `<apg_root>/.trans/plan`, the one
/// store every project's plan lives in — there is no per-project subdirectory
/// (`plans/<project>/` and `plan.jsonl` are never a store path). A pure path
/// join: it creates nothing, reads nothing and normalises nothing.
///
/// This is the store. [`plan_jsonl_path`] is not: that is the plans-tier
/// transient file `.trans/plans/<project>.jsonl`, which carries feedback on plan
/// nodes and is not the plan.
pub fn plan_store_dir(apg_root: &Path) -> PathBuf {
    apg_root.join(TRANS).join("plan")
}

/// Path of a project's plans-tier transient file under the gitignored
/// `apg/.trans/plans/` — the plans-tier feedback mirror carrying `Feedback`
/// and its `Reviews` edge for plan-phase and task targets, and the plan
/// store's companion. It is **not** the plan store: the store is the directory
/// [`plan_store_dir`] names, holding `phase-<n>.jsonl`, `tasks-<n>.jsonl`,
/// `planned.jsonl` and `progress.jsonl` ([`plan_files`]).
///
/// [`transient_feedback_path`] keeps returning this same path for
/// `Layer::Plans` by design. The plan-name stamp's reader
/// (`WorktreeContent::plan_store_bytes`) is repointed at those store content
/// files by this phase's sibling task (`plan.phase-02.task-17`), so this
/// companion is no longer a plan-content source.
pub fn plan_jsonl_path(apg_root: &Path, project: &str) -> PathBuf {
    apg_root
        .join(TRANS)
        .join("plans")
        .join(format!("{project}.jsonl"))
}

/// The transient JSONL a project's feedback on `tier` nodes lands in (SPEC
/// §5): `.trans/plans/<project>.jsonl` for plan nodes — the plans-tier
/// companion file ([`plan_jsonl_path`]) carrying feedback on plan-phase/task
/// targets, a mirror beside the plan store rather than the store itself (the
/// store is [`plan_store_dir`]) — and `.trans/<tier>/<project>.jsonl` for the
/// five tier mirrors. Both halves of a feedback relationship — the `Feedback`
/// record AND its `Reviews` edge — live in the file (committed node files
/// never hold transient references, §4.1).
pub fn transient_feedback_path(apg_root: &Path, project: &str, tier: Layer) -> PathBuf {
    apg_root
        .join(TRANS)
        .join(tier.layer_dir())
        .join(format!("{project}.jsonl"))
}

/// The plan-store record `type` tags a plan-store JSONL reader skips by name on
/// read, never deserializing them: `"plan"`, the plan-level record the
/// implicit-plan model retired, and `"satisfies"`, the retired plan phase →
/// requirement bridge — so an older binary's `satisfies` line is skipped by
/// name and a predecessor-written plan store degrades to skipped-by-name on
/// read with no migration. A plan-store kind the reader still understands is
/// never listed. This list is plan-store-only: the scanner spool (one strict
/// `serde_json::from_str::<Record>` per frontend line) and the durable
/// `apg/layers/**` node tree keep their own strict readers, so an unknown
/// *frontend* record type still fails loudly.
const RETIRED_PLAN_RECORD_TYPES: &[&str] = &["plan", "satisfies"];

/// Parses one trimmed, non-empty raw JSONL line into `T`, or `None` when the
/// line's `type` names a retired plan-store kind ([`RETIRED_PLAN_RECORD_TYPES`]).
///
/// The `type` is peeked as a raw `serde_json::Value`, never as a [`Record`]:
/// [`read_jsonl`] is generic over every `DeserializeOwned` line shape, so only
/// the line's `type` can decide the skip. A non-skipped line is deserialized
/// with the caller's `at` context, the same `{at}: bad record: {e}\n{line}`
/// loud error as before — never silently dropped.
pub(crate) fn parse_jsonl_line<T: serde::de::DeserializeOwned>(
    line: &str,
    at: &str,
) -> anyhow::Result<Option<T>> {
    if let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(line)
        && let Some(serde_json::Value::String(kind)) = fields.get("type")
        && RETIRED_PLAN_RECORD_TYPES.contains(&kind.as_str())
    {
        return Ok(None);
    }
    let rec = serde_json::from_str::<T>(line)
        .map_err(|e| anyhow::anyhow!("{at}: bad record: {e}\n{line}"))?;
    Ok(Some(rec))
}

/// Parses one JSONL file into records of `T` — `Record` for the plan/spec
/// streams, any `DeserializeOwned` type for a typed sidecar file. Empty lines
/// are skipped, and so is any line whose `type` names a retired plan-store
/// record kind (`RETIRED_PLAN_RECORD_TYPES` — `"plan"` and `"satisfies"`), so a
/// predecessor-written plan store degrades to skipped-by-name on read with no
/// migration. Every other line is deserialized strictly, and a malformed record
/// still fails loudly with its file and 1-based line number (never silently
/// dropped).
pub fn read_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Vec<T>> {
    let text = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let at = format!("{}:{}", path.display(), i + 1);
        if let Some(rec) = parse_jsonl_line::<T>(line, &at)? {
            out.push(rec);
        }
    }
    Ok(out)
}

/// Serializes records into a JSONL file — one `serde_json::to_string` per
/// record plus `\n` — creating parent dirs for a real write.
///
/// The write is change-only and empty-deleting, so a caller never pays for a
/// no-op:
/// - byte-identical content is left untouched (no rewrite, no mtime move, and
///   no projection churn above it);
/// - an empty record set removes `path` when it exists and creates nothing, so
///   a removed phase or a pruned feedback mirror leaves no zero-line `.jsonl`
///   behind (an absent path with an empty set is a silent no-op).
///
/// A real write writes the whole buffer to exactly `path`; callers that need an
/// atomic publish stage a sibling temp through this function and rename it over
/// the target (`artifacts::db::write_jsonl_and_reingest`).
pub fn write_jsonl(path: &Path, records: &[Record]) -> anyhow::Result<()> {
    let mut s = String::new();
    for r in records {
        s.push_str(&serde_json::to_string(r)?);
        s.push('\n');
    }
    if s.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }
    if std::fs::read(path).is_ok_and(|on_disk| on_disk == s.as_bytes()) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, s)?;
    Ok(())
}

/// Every `*.jsonl` directly under `dir`, in natural numeric order — or `[]`
/// when the dir is absent or unreadable. Only `.jsonl` extensions match and
/// nothing recurses.
///
/// The order is the store's phase order, so `phase-2.jsonl` precedes
/// `phase-10.jsonl` and `tasks-2.jsonl` precedes `tasks-10.jsonl`: sort by the
/// non-numeric filename prefix first, then by the first numeric run compared as
/// a number, then by the remaining bytes. A stem with no numeric run (a
/// feedback mirror's `<project>.jsonl`) compares by prefix alone, so those
/// names keep a stable order.
///
/// Every store reader depends on this ordering — the readers walk the returned
/// files to merge a plan's phases, so a reader never re-sorts by file mtime (or
/// any other key) to recover phase order.
pub fn jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    v.sort_by(|a, b| natural_cmp(a, b));
    v
}

/// Splits a file name's stem at its first numeric run into (prefix, digits,
/// remainder); `digits` is `None` where the stem carries no numeric run. A
/// non-UTF-8 stem falls back to an empty key, so its ordering is plain bytes.
fn natural_key(stem: &str) -> (&str, Option<&str>, &str) {
    match stem.char_indices().find(|(_, c)| c.is_ascii_digit()) {
        Some((start, _)) => {
            let end = stem[start..]
                .char_indices()
                .find(|(_, c)| !c.is_ascii_digit())
                .map_or(stem.len(), |(i, _)| start + i);
            (&stem[..start], Some(&stem[start..end]), &stem[end..])
        }
        None => (stem, None, ""),
    }
}

/// Compares two digit runs as numbers without parsing: strip leading zeros,
/// then fewer digits is smaller and equal lengths compare lexicographically.
fn cmp_digits(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// The natural order [`jsonl_files`] applies, ending in a plain byte compare so
/// the result is a total order whatever the names are.
fn natural_cmp(a: &Path, b: &Path) -> std::cmp::Ordering {
    let (ap, an, ar) = natural_key(a.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
    let (bp, bn, br) = natural_key(b.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
    ap.cmp(bp)
        .then_with(|| match (an, bn) {
            (Some(x), Some(y)) => cmp_digits(x, y),
            _ => an.is_some().cmp(&bn.is_some()),
        })
        .then_with(|| ar.cmp(br))
        .then_with(|| a.cmp(b))
}

/// Every file of the worktree's per-worktree plan store — [`plan_store_dir`]'s
/// `*.jsonl` files through [`jsonl_files`] (natural numeric order, so
/// `phase-2.jsonl` precedes `phase-10.jsonl`) — in the order a projection must
/// merge them: the `phase-<n>.jsonl`, `tasks-<n>.jsonl` and `planned.jsonl`
/// files first, `progress.jsonl` **last**, so a status-only line always lands
/// after the task definition it carries the status for. `[]` when the store
/// directory is absent.
///
/// It never returns a `.trans/plans/*.jsonl` file: that path is the plans-tier
/// feedback mirror, owned by [`trans_mirror_files`]. This one function is what
/// makes the scan re-ingest, the layer-write transient append
/// (`layers::write::append_transient_records`) and the authored digest
/// (`crate::artifacts::probe::tree_authored_identity`) read the split store instead of
/// `plans/<project>.jsonl`.
pub fn plan_files(apg_root: &Path) -> Vec<PathBuf> {
    let files = jsonl_files(&plan_store_dir(apg_root));
    let (status, mut definitions): (Vec<PathBuf>, Vec<PathBuf>) = files
        .into_iter()
        .partition(|p| p.file_name().is_some_and(|n| n == "progress.jsonl"));
    definitions.extend(status);
    definitions
}

/// Every `.trans/<tier>/*.jsonl` transient mirror file — the six tier mirrors
/// of `Layer::ALL` (requirements/domain/solution/plans/implementation/global)
/// — as one sorted union, or `[]` where a tier dir (or the whole `.trans`
/// root) is absent. Review feedback lands in the tier dir of its attached node
/// (SPEC §5).
///
/// `plans` is among them: `.trans/plans/<project>.jsonl` is the plans-tier
/// feedback mirror — one transient file per project carrying `Feedback` and
/// its `Reviews` edge for plan-phase and task targets — discovered exactly like
/// the other five. The plan store itself is [`plan_files`]' business: that
/// reads [`plan_store_dir`], never a `.trans/plans/*.jsonl` file.
///
/// A scan chains these after the plan leg so `.trans` Feedback + Reviews edges
/// pair against the durable nodes in the branch DB.
pub fn trans_mirror_files(apg_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for layer in Layer::ALL {
        out.extend(jsonl_files(&apg_root.join(TRANS).join(layer.layer_dir())));
    }
    out.sort();
    out
}

/// The project's whole transient set, in merge order: the split plan store's
/// files (every [`plan_files`] file of the worktree — its `phase-<n>.jsonl`,
/// `tasks-<n>.jsonl` and `planned.jsonl`, then `progress.jsonl` last), the
/// plans-tier companion [`plan_jsonl_path`], then the five non-plans feedback
/// tier mirrors `.trans/<tier>/<project>.jsonl` in [`Layer::ALL`] order. The
/// store resolves by `apg_root` alone — a worktree holds exactly one project's
/// plan — so no `<project>.jsonl` is prefixed inside it. Every file shares the
/// project's single `<project>/feedback-<n>` numbering, so a re-ingest after
/// ANY of them merges ALL of them and a write-through detaches every
/// `<project>/…` node first. This is the list `artifacts::project::
/// assembled_records` merges and `plan_cmd::authoring::persist_rm` sweeps.
pub fn project_transient_files(apg_root: &Path, project: &str) -> Vec<PathBuf> {
    let mut out = plan_files(apg_root);
    out.push(plan_jsonl_path(apg_root, project));
    for layer in Layer::ALL {
        if matches!(layer, Layer::Plans) {
            continue;
        }
        out.push(transient_feedback_path(apg_root, project, layer));
    }
    out
}
