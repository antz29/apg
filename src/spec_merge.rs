//! `apg spec merge-driver` — git's custom merge driver for the durable
//! `apg/layers/**` node files (SPEC §4.1) and the `apg/backlog/**` item files.
//!
//! Git invokes the registered driver with the three paths `%O` (merge base),
//! `%A` (ours/current — the temporary file git expects the result in) and `%B`
//! (theirs), plus the optional `%P` (the real working-tree path). Under a real
//! merge `%A` is a temporary file, so the driver routes on `%P` when present and
//! falls back to `%A` for a direct invocation; the `apg/` root is derived from
//! that routing path. An `apg/layers/**` node file is three-way-merged with
//! [`crate::layers::merge::merge`], validated with the same durable-spec
//! validators the write path uses, and then serialized into `%A` with
//! [`crate::layers::node_file::render_node`] (the canonical serializer);
//! an `apg/backlog/**` item file has its `%O`/`%A`/`%B` paths read and parsed
//! here into backlog items (synthesizing the empty base for an add/add merge)
//! and is merged structurally by the pure [`merge_backlog_item`] decision.
//! Either branch writes `%A` — the file git reads back. Any conflict or invalid result
//! is an error — a non-zero exit leaves the path conflicted rather than landing
//! a conflicting or invalid file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::artifacts::db::acquire_spec_lock;
use crate::backlog::{BacklogItem, BacklogState};
use crate::layers::merge::{MergeOutcome, merge};
use crate::layers::node_file::{NodeFile, node_file_path, render_node};
use crate::layers::{Layer, NodeProperties, fqn, validate_edges, validate_node};
use crate::specs;

/// `apg spec merge-driver <base> <ours> <theirs> [<path>]` — the argv handler
/// for git's registered node-file merge driver. `args` are git's `%O`, `%A`,
/// `%B` paths in that order, plus the optional `%P` (the real repo-relative
/// path). Under a real merge `%A` is a temporary file, so the driver routes on
/// `%P` when present; a direct invocation passes the real path as `%A` and
/// omits `%P`. Either way the merged result is written back to `%A`, the file
/// git reads. A backlog item file's paths are read and parsed here into
/// [`BacklogItem`] values and decided by the pure [`merge_backlog_item`]; a
/// node file is merged and validated in place.
pub fn cmd_merge_driver(args: &[String]) -> anyhow::Result<()> {
    let (base_path, ours_path, theirs_path, route_path) = match args {
        [base, ours, theirs] => {
            let ours = PathBuf::from(ours);
            (
                PathBuf::from(base),
                ours.clone(),
                PathBuf::from(theirs),
                ours,
            )
        }
        [base, ours, theirs, path] => (
            PathBuf::from(base),
            PathBuf::from(ours),
            PathBuf::from(theirs),
            // Git runs the driver at the top of the working tree, so a
            // repo-relative `%P` resolves against the current directory.
            std::env::current_dir()?.join(path.as_str()),
        ),
        _ => anyhow::bail!("usage: apg spec merge-driver <base> <ours> <theirs> [<path>]"),
    };

    // Route by the real path: a backlog item file is merged structurally
    // through the item parser/serializer; anything else is a durable node file.
    if let Some(apg_root) = apg_root_from_backlog_file(&route_path) {
        // Hold the same worktree spec flock across the backlog read-merge-write
        // as a durable node merge does.
        let _lock = acquire_spec_lock(&apg_root)?;
        let ours = read_backlog_item(&ours_path)?;
        let theirs = read_backlog_item(&theirs_path)?;
        let base = read_backlog_base(&base_path, &ours)?;

        let (merged, conflicts) = merge_backlog_item(&base, &ours, &theirs);

        if !conflicts.is_empty() {
            anyhow::bail!(
                "`{}`: conflicting backlog field(s) {} — leaving the path conflicted",
                ours_path.display(),
                conflicts.join(", ")
            );
        }

        std::fs::write(&ours_path, merged.render()).map_err(|e| {
            anyhow::anyhow!("{}: writing the merged item: {e}", ours_path.display())
        })?;
        return Ok(());
    }

    let apg_root = apg_root_from_node_file(&route_path)?;
    // Hold the worktree spec flock across the read-merge-validate-write, so the
    // git-invoked driver and a session's durable write cannot overlap.
    let _lock = acquire_spec_lock(&apg_root)?;

    let ours = read_node_file(&ours_path)?;
    let theirs = read_node_file(&theirs_path)?;
    let base = read_base(&base_path, &ours)?;

    let merged = match merge(&base, &ours, &theirs) {
        MergeOutcome::Merged(node) => node,
        MergeOutcome::Conflict(fields) => anyhow::bail!(
            "`{}`: conflicting field(s) {} — leaving the path conflicted",
            route_path.display(),
            fields.join(", ")
        ),
    };

    // The durable-spec per-node and per-out-edge validators the write path
    // runs (`validate_change_over`): the file name IS the identity, so the
    // merged file replaces its own entry and the uniqueness universe is empty.
    let layer = Layer::ALL
        .iter()
        .find(|l| l.layer_dir() == merged.layer)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("unknown layer `{}`", merged.layer))?;
    validate_node(
        layer,
        &merged.node_type,
        &merged.name,
        &merged.properties,
        &BTreeSet::new(),
    )?;
    let from = fqn(layer, &merged.node_type, &merged.name);
    let edges: Vec<(&str, &str, &str)> = merged
        .out
        .iter()
        .map(|e| (e.kind.as_str(), from.as_str(), e.target.as_str()))
        .collect();
    validate_edges(&edges)?;

    // Pin the merged identity to the routing path (`%P` under a real merge, the
    // direct `%A` otherwise) so a mangled identity can never resolve a
    // different file while git believes this one is resolved.
    if node_file_path(&apg_root, layer, &merged.node_type, &merged.name) != route_path {
        anyhow::bail!(
            "`{}`: merged identity `{from}` does not match its path — leaving the path conflicted",
            route_path.display()
        );
    }

    // Write the merged result to `%A` — the file git reads back — never the
    // canonical path: under a real merge `%A` is a temporary file and the
    // working-tree path still holds git's conflict markers. `%A` is the real
    // path only for a direct invocation.
    std::fs::write(&ours_path, render_node(&merged)?)
        .map_err(|e| anyhow::anyhow!("{}: writing the merged node: {e}", ours_path.display()))?;
    Ok(())
}

/// Read one node file from a path.
fn read_node_file(path: &Path) -> anyhow::Result<NodeFile> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{}: bad node file: {e}", path.display()))
}

/// Read the merge-base node file, synthesizing an empty same-identity base when
/// `%O` is git's empty file for an add/add merge.
fn read_base(path: &Path, ours: &NodeFile) -> anyhow::Result<NodeFile> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(NodeFile {
            layer: ours.layer.clone(),
            node_type: ours.node_type.clone(),
            name: ours.name.clone(),
            body: String::new(),
            properties: NodeProperties::new(),
            out: Vec::new(),
            in_edges: Vec::new(),
        });
    }
    serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{}: bad node file: {e}", path.display()))
}

/// Derive the `apg/` layout root from a node-file path
/// (`<apg_root>/layers/<layer>/<type>/<name>.json`) — independent of the
/// current directory and of the transient `.trans/` marker, which a fresh
/// clone may not have yet.
fn apg_root_from_node_file(path: &Path) -> anyhow::Result<PathBuf> {
    let layers = path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|p| p.file_name().is_some_and(|n| n == "layers"))
        .ok_or_else(|| anyhow::anyhow!("`{}` is not an apg/layers node file", path.display()))?;
    Ok(layers
        .parent()
        .ok_or_else(|| anyhow::anyhow!("`{}` has no apg/ layout root", path.display()))?
        .to_path_buf())
}

/// The `apg/` layout root of a backlog item path
/// (`<apg_root>/backlog/<id>.md` or `<apg_root>/backlog/archive/<id>.md`), or
/// `None` when the path is not one.
fn apg_root_from_backlog_file(path: &Path) -> Option<PathBuf> {
    let mut backlog = path.parent()?;
    if backlog.file_name()? == "archive" {
        backlog = backlog.parent()?;
    }
    if backlog.file_name()? != "backlog" {
        return None;
    }
    let apg_root = backlog.parent()?;
    if apg_root.file_name()? != specs::LAYOUT {
        return None;
    }
    Some(apg_root.to_path_buf())
}

/// Pure three-way merge decision for one `apg/backlog/<id>.md` item — the
/// whole-item merge the merge driver applies after reading and parsing `%O`
/// (base), `%A` (ours) and `%B` (theirs) into [`BacklogItem`] values and before
/// writing `%A`.
///
/// Returns the merged item plus the sorted whole-item conflict list; it does no
/// file I/O, so the caller decides how to fail (leaving `%A` untouched) and how
/// to write the result.
pub fn merge_backlog_item(
    base: &BacklogItem,
    ours: &BacklogItem,
    theirs: &BacklogItem,
) -> (BacklogItem, Vec<String>) {
    merge_backlog_content(base, ours, theirs)
}

/// Pure three-way merge of one backlog item's content — the whole-item decision
/// [`merge_backlog_item`] delegates to.
///
/// The metadata fields (`state`, `rank`, `reason`, `kind`, `depends-on`,
/// `substate`, `blocked`) merge per field via [`merge_backlog_fields`]; the
/// body resolves by an identical change agreeing, a one-sided change winning,
/// else a line-level diff3 merge where disjoint changed regions combine and
/// overlapping regions conflict (`"body"`). Returns the merged item plus the
/// sorted whole-item conflict list; it does no file I/O, so the caller decides
/// how to fail.
pub fn merge_backlog_content(
    base: &BacklogItem,
    ours: &BacklogItem,
    theirs: &BacklogItem,
) -> (BacklogItem, Vec<String>) {
    let (mut merged, mut conflicts) = merge_backlog_fields(base, ours, theirs);

    if ours.body == theirs.body {
        merged.body = ours.body.clone();
    } else if ours.body == base.body {
        merged.body = theirs.body.clone();
    } else if theirs.body == base.body {
        merged.body = ours.body.clone();
    } else {
        match merge_body_lines(&base.body, &ours.body, &theirs.body) {
            Ok(body) => merged.body = body,
            Err(()) => conflicts.push("body".to_string()),
        }
    }

    conflicts.sort();
    (merged, conflicts)
}

/// Pure per-field three-way merge decision for one backlog item's metadata
/// fields (`state`, `rank`, `reason`, `kind`, `depends-on`, `substate`,
/// `blocked`), starting from a clone of `ours`. Each field resolves with
/// [`three_way`]; conflicting field names are collected in `conflicts`
/// (`substate` for the doing sub-state, `blocked` for the blocked record). It
/// does no file I/O, so the caller decides how to fail and how to write the
/// result.
pub fn merge_backlog_fields(
    base: &BacklogItem,
    ours: &BacklogItem,
    theirs: &BacklogItem,
) -> (BacklogItem, Vec<String>) {
    let mut conflicts = Vec::new();
    let mut merged = ours.clone();
    merged.state = three_way(
        "state",
        &base.state,
        &ours.state,
        &theirs.state,
        &mut conflicts,
    );
    merged.rank = three_way("rank", &base.rank, &ours.rank, &theirs.rank, &mut conflicts);
    merged.reason = three_way(
        "reason",
        &base.reason,
        &ours.reason,
        &theirs.reason,
        &mut conflicts,
    );
    merged.kind = three_way("kind", &base.kind, &ours.kind, &theirs.kind, &mut conflicts);
    // The id list compares as the item file carries it — file order preserved,
    // so a reordered-but-equal row set is a change (the rendered line differs).
    // Never a union: both sides changing differently conflicts the field.
    merged.depends_on = three_way(
        "depends-on",
        &base.depends_on,
        &ours.depends_on,
        &theirs.depends_on,
        &mut conflicts,
    );
    merged.substate = three_way(
        "substate",
        &base.substate,
        &ours.substate,
        &theirs.substate,
        &mut conflicts,
    );
    merged.blocked_reason = three_way(
        "blocked",
        &base.blocked_reason,
        &ours.blocked_reason,
        &theirs.blocked_reason,
        &mut conflicts,
    );
    (merged, conflicts)
}

/// Read one backlog item file.
fn read_backlog_item(path: &Path) -> anyhow::Result<BacklogItem> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    BacklogItem::parse(path, &text)
        .map_err(|e| anyhow::anyhow!("{}: bad backlog item: {e}", path.display()))
}

/// Read the merge-base backlog item, synthesizing an empty base for an add/add
/// merge (git's empty `%O`), so a field both sides set differently conflicts
/// and one side alone wins.
fn read_backlog_base(path: &Path, ours: &BacklogItem) -> anyhow::Result<BacklogItem> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(BacklogItem {
            id: ours.id.clone(),
            state: BacklogState::Later,
            rank: 0,
            body: String::new(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        });
    }
    let mut item = BacklogItem::parse(path, &text)
        .map_err(|e| anyhow::anyhow!("{}: bad backlog item: {e}", path.display()))?;
    item.id = ours.id.clone();
    Ok(item)
}

/// The three-way choice for one item field: the side that changed wins,
/// identical changes agree, and two different changes are reported to
/// `conflicts` under `field` (the returned `ours` value is then discarded).
fn three_way<T: Clone + PartialEq>(
    field: &str,
    base: &T,
    ours: &T,
    theirs: &T,
    conflicts: &mut Vec<String>,
) -> T {
    if ours == theirs {
        ours.clone()
    } else if ours == base {
        theirs.clone()
    } else if theirs == base {
        ours.clone()
    } else {
        conflicts.push(field.to_string());
        ours.clone()
    }
}

/// One changed region diffed from the base body: base lines `start..end`
/// become `lines`.
#[derive(Debug, PartialEq, Eq)]
struct Hunk {
    start: usize,
    end: usize,
    lines: Vec<String>,
}

/// Which side a hunk came from, so an identical change made by both sides is
/// de-duplicated rather than applied twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Ours,
    Theirs,
}

/// Line-level three-way merge (diff3-style): disjoint changed regions combine
/// into one body, overlapping changed regions are an error.
pub(crate) fn merge_body_lines(base: &str, ours: &str, theirs: &str) -> Result<String, ()> {
    let base_lines: Vec<&str> = base.split('\n').collect();
    let ours_lines: Vec<&str> = ours.split('\n').collect();
    let theirs_lines: Vec<&str> = theirs.split('\n').collect();

    let mut hunks: Vec<(Hunk, Side)> = diff_hunks(&base_lines, &ours_lines)
        .into_iter()
        .map(|h| (h, Side::Ours))
        .chain(
            diff_hunks(&base_lines, &theirs_lines)
                .into_iter()
                .map(|h| (h, Side::Theirs)),
        )
        .collect();
    // Base order; an insertion (start == end) sorts before a replacement that
    // starts at the same base line.
    hunks.sort_by_key(|(h, _)| (h.start, h.end));

    // Keep one copy of an identical change both sides made; any other cross-side
    // overlap is a conflict.
    let mut kept: Vec<(Hunk, Side)> = Vec::new();
    for (h, side) in hunks {
        let mut duplicate = false;
        for (existing, existing_side) in &kept {
            if *existing_side == side {
                continue;
            }
            if overlaps(existing, &h) {
                if *existing == h {
                    duplicate = true;
                    break;
                }
                return Err(());
            }
        }
        if !duplicate {
            kept.push((h, side));
        }
    }

    let mut out: Vec<&str> = Vec::new();
    let mut pos = 0;
    for (h, _) in &kept {
        if h.start < pos {
            return Err(());
        }
        out.extend_from_slice(&base_lines[pos..h.start]);
        out.extend(h.lines.iter().map(String::as_str));
        pos = h.end;
    }
    out.extend_from_slice(&base_lines[pos..]);
    Ok(out.join("\n"))
}

/// Whether two changed regions conflict. Non-empty regions overlap when they
/// share a base line; an insertion conflicts with another insertion at the same
/// base point, or when it falls strictly inside the other region's span.
fn overlaps(a: &Hunk, b: &Hunk) -> bool {
    match (a.start == a.end, b.start == b.end) {
        (true, true) => a.start == b.start,
        (true, false) => b.start < a.start && a.start < b.end,
        (false, true) => a.start < b.start && b.start < a.end,
        (false, false) => a.start < b.end && b.start < a.end,
    }
}

/// Diff `side` against `base` at line granularity (LCS), returning the maximal
/// changed regions in base order.
fn diff_hunks(base: &[&str], side: &[&str]) -> Vec<Hunk> {
    let n = base.len();
    let m = side.len();
    // `dp[i][j]` is the LCS length of `base[i..]` and `side[j..]`.
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if base[i] == side[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut matches = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if base[i] == side[j] {
            matches.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }

    let mut hunks = Vec::new();
    let (mut bi, mut si) = (0, 0);
    for &(mb, ms) in &matches {
        if mb > bi || ms > si {
            hunks.push(Hunk {
                start: bi,
                end: mb,
                lines: side[si..ms].iter().map(|l| l.to_string()).collect(),
            });
        }
        bi = mb + 1;
        si = ms + 1;
    }
    if bi < n || si < m {
        hunks.push(Hunk {
            start: bi,
            end: n,
            lines: side[si..m].iter().map(|l| l.to_string()).collect(),
        });
    }
    hunks
}

#[cfg(test)]
mod tests;
