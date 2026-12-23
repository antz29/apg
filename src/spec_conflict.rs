//! `apg spec conflicts` — the unmerged durable-node-file report, and the
//! crate-wide refuse-if-unmerged guard every graph read tool runs before it
//! opens `apg/.trans/db.lbug`.
//!
//! A git merge or rebase can leave `apg/layers/**` node files unmerged while
//! the worktree's database still holds the pre-merge graph. A read then answers
//! for a tree the caller no longer has. This module reads the repository index
//! through git2 (never the git CLI), parses each conflicted node file's
//! base/ours/theirs stage through the [`NodeFile`] schema, and renders the
//! report. [`cmd_conflicts`] prints it; [`refuse_if_unmerged`] returns the same
//! report from the graph-open seam so every read tool surfaces the conflict
//! before it serves a stale database.
//!
//! [`cmd_resolve`] is the conflict-scoped resolution verb: it applies a chosen
//! side, field, or edge resolution to one unmerged node file on the default
//! branch, gates it with the resolution-scoped deterministic lint, and stages
//! the resolved file (clearing that path's conflict stages). The ordinary
//! `apg node`/`apg edge` mutations keep refusing on the default branch.

use std::collections::BTreeSet;
use std::path::Path;

use crate::backlog::BacklogItem;
use crate::layers::{
    LAYERS_DIR, Layer, NodeFile, node_file_path, parse_fqn, validate_edges, validate_node,
    write_node,
};
use crate::specs;

/// One unmerged `apg/layers/**` node file with each of its three git stages
/// parsed through the node-file schema. A stage is `None` for an add/add
/// conflict, where git has no merge base.
#[derive(Debug, Clone, PartialEq)]
pub struct UnmergedLayerFile {
    /// The repo-relative path git reports the conflict at
    /// (`apg/layers/<layer>/<type>/<name>.json`).
    pub path: String,
    /// The merge-base stage (`:1:`), absent for an add/add conflict.
    pub base: Option<NodeFile>,
    /// The current branch's stage (`:2:`).
    pub ours: Option<NodeFile>,
    /// The merged branch's stage (`:3:`).
    pub theirs: Option<NodeFile>,
}

impl UnmergedLayerFile {
    /// The human-readable block for this conflict: the path, then one line per
    /// stage. The `base`/`ours`/`theirs` labels are fixed so a reader (and the
    /// e2e scenarios) can key on them.
    pub fn render(&self) -> String {
        let mut out = format!("{}\n", self.path);
        for (label, side) in [
            ("base", &self.base),
            ("ours", &self.ours),
            ("theirs", &self.theirs),
        ] {
            match side {
                None => out.push_str(&format!("  {label}: (absent)\n")),
                Some(node) => {
                    let fqn = crate::layers::fqn(
                        crate::layers::layer_of(&node.layer),
                        &node.node_type,
                        &node.name,
                    );
                    let out_edges: Vec<String> = node
                        .out
                        .iter()
                        .map(|e| format!("{} -> {}", e.kind, e.target))
                        .collect();
                    let in_edges: Vec<String> = node
                        .in_edges
                        .iter()
                        .map(|e| format!("{} <- {}", e.kind, e.source))
                        .collect();
                    out.push_str(&format!(
                        "  {label}: {fqn} — body {:?}; properties {:?}; out [{}]; in [{}]\n",
                        node.body,
                        node.properties,
                        out_edges.join(", "),
                        in_edges.join(", "),
                    ));
                }
            }
        }
        out
    }
}

/// Collect every unmerged `apg/layers/**` node file in the repository
/// enclosing `dir`, sorted by path. A directory outside any git repository (or
/// a bare repo with no index) has no index to be unmerged and yields an empty
/// report — the guard must never turn a non-repo read into a failure.
pub fn unmerged_layer_files(dir: &Path) -> anyhow::Result<Vec<UnmergedLayerFile>> {
    let Ok(repo) = crate::git::discover_repo(dir) else {
        return Ok(Vec::new());
    };
    let index = repo.index().map_err(|e| {
        anyhow::anyhow!(
            "reading the git index of the repository enclosing {}: {e}",
            dir.display()
        )
    })?;
    if !index.has_conflicts() {
        return Ok(Vec::new());
    }

    let prefix = format!("{}/{LAYERS_DIR}/", specs::LAYOUT);
    let mut out = Vec::new();
    for conflict in index.conflicts()? {
        let conflict = conflict?;
        // Every stage carries the same path; a missing base still has ours or
        // theirs.
        let path = conflict
            .ancestor
            .as_ref()
            .or(conflict.our.as_ref())
            .or(conflict.their.as_ref())
            .map(|entry| String::from_utf8_lossy(&entry.path).into_owned())
            .unwrap_or_default();
        if !path.starts_with(&prefix) {
            continue;
        }
        out.push(UnmergedLayerFile {
            path: path.clone(),
            base: parse_stage(&repo, &conflict.ancestor, &path, "base")?,
            ours: parse_stage(&repo, &conflict.our, &path, "ours")?,
            theirs: parse_stage(&repo, &conflict.their, &path, "theirs")?,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Parse one conflict stage's blob as a node file. `None` means git holds no
/// such stage (an add/add conflict's missing base).
fn parse_stage(
    repo: &git2::Repository,
    entry: &Option<git2::IndexEntry>,
    path: &str,
    label: &str,
) -> anyhow::Result<Option<NodeFile>> {
    let Some(entry) = entry else {
        return Ok(None);
    };
    let blob = repo
        .find_blob(entry.id)
        .map_err(|e| anyhow::anyhow!("{path}: reading the {label} node-file blob: {e}"))?;
    let node = serde_json::from_slice::<NodeFile>(blob.content())
        .map_err(|e| anyhow::anyhow!("{path}: parsing the {label} node file: {e}"))?;
    Ok(Some(node))
}

/// One unmerged `apg/backlog/**` item file with each of its three git stages
/// parsed through the backlog item parser. A stage is `None` for an add/add
/// conflict, where git has no merge base.
#[derive(Debug, Clone, PartialEq)]
pub struct UnmergedBacklogFile {
    /// The repo-relative path git reports the conflict at
    /// (`apg/backlog/<id>.md`).
    pub path: String,
    /// The merge-base stage (`:1:`), absent for an add/add conflict.
    pub base: Option<BacklogItem>,
    /// The current branch's stage (`:2:`).
    pub ours: Option<BacklogItem>,
    /// The merged branch's stage (`:3:`).
    pub theirs: Option<BacklogItem>,
}

impl UnmergedBacklogFile {
    /// The human-readable block for this conflict: the path, then one line per
    /// stage, keyed on the fixed `base`/`ours`/`theirs` labels.
    pub fn render(&self) -> String {
        let mut out = format!("{}\n", self.path);
        for (label, side) in [
            ("base", &self.base),
            ("ours", &self.ours),
            ("theirs", &self.theirs),
        ] {
            match side {
                None => out.push_str(&format!("  {label}: (absent)\n")),
                Some(item) => {
                    let mut extras = String::new();
                    if let Some(kind) = item.kind.as_deref() {
                        extras.push_str(&format!("; kind {kind}"));
                    }
                    if let Some(reason) = item.reason {
                        extras.push_str(&format!("; reason {}", reason.as_str()));
                    }
                    out.push_str(&format!(
                        "  {label}: state {}; rank {}{}; body {:?}\n",
                        item.state.as_str(),
                        item.rank,
                        extras,
                        item.body,
                    ));
                }
            }
        }
        out
    }
}

/// Collect every unmerged `apg/backlog/**` item file in the repository
/// enclosing `dir`, sorted by path. A directory outside any git repository (or
/// a bare repo with no index) yields an empty report. These are report-only:
/// the graph-read guard [`refuse_if_unmerged`] refuses on unmerged
/// `apg/layers/**` node files alone, so a backlog-only conflict never blocks a
/// read.
pub fn unmerged_backlog_files(dir: &Path) -> anyhow::Result<Vec<UnmergedBacklogFile>> {
    let Ok(repo) = crate::git::discover_repo(dir) else {
        return Ok(Vec::new());
    };
    let index = repo.index().map_err(|e| {
        anyhow::anyhow!(
            "reading the git index of the repository enclosing {}: {e}",
            dir.display()
        )
    })?;
    if !index.has_conflicts() {
        return Ok(Vec::new());
    }

    let prefix = format!("{}/backlog/", specs::LAYOUT);
    let mut out = Vec::new();
    for conflict in index.conflicts()? {
        let conflict = conflict?;
        let path = conflict
            .ancestor
            .as_ref()
            .or(conflict.our.as_ref())
            .or(conflict.their.as_ref())
            .map(|entry| String::from_utf8_lossy(&entry.path).into_owned())
            .unwrap_or_default();
        if !path.starts_with(&prefix) {
            continue;
        }
        out.push(UnmergedBacklogFile {
            path: path.clone(),
            base: parse_backlog_stage(&repo, &conflict.ancestor, &path, "base")?,
            ours: parse_backlog_stage(&repo, &conflict.our, &path, "ours")?,
            theirs: parse_backlog_stage(&repo, &conflict.their, &path, "theirs")?,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Parse one conflict stage's blob as a backlog item. `None` means git holds no
/// such stage (an add/add conflict's missing base).
fn parse_backlog_stage(
    repo: &git2::Repository,
    entry: &Option<git2::IndexEntry>,
    path: &str,
    label: &str,
) -> anyhow::Result<Option<BacklogItem>> {
    let Some(entry) = entry else {
        return Ok(None);
    };
    let blob = repo
        .find_blob(entry.id)
        .map_err(|e| anyhow::anyhow!("{path}: reading the {label} backlog-item blob: {e}"))?;
    let text = std::str::from_utf8(blob.content())
        .map_err(|e| anyhow::anyhow!("{path}: the {label} backlog item is not UTF-8: {e}"))?;
    let item = BacklogItem::parse(Path::new(path), text)
        .map_err(|e| anyhow::anyhow!("{path}: parsing the {label} backlog item: {e}"))?;
    Ok(Some(item))
}

/// Refuse a graph read while the repository enclosing `dir` has unmerged
/// `apg/layers/**` node files. The error carries the same base/ours/theirs
/// report [`unmerged_layer_files`] collects (rendered by
/// [`UnmergedLayerFile::render`]). `Ok(())` when the tree is clean, or when
/// `dir` is not inside a git repository — there is no index to be unmerged.
pub fn refuse_if_unmerged(dir: &Path) -> anyhow::Result<()> {
    let conflicts = unmerged_layer_files(dir)?;
    if conflicts.is_empty() {
        return Ok(());
    }
    let report: String = conflicts.iter().map(UnmergedLayerFile::render).collect();
    anyhow::bail!(
        "refused: the durable node-file tree is unmerged — {} apg/layers/** file(s) carry conflict stages. Resolve them (run `apg spec conflicts` for the base/ours/theirs report) before a graph read:\n{report}",
        conflicts.len()
    )
}

/// `apg spec conflicts` — print the unmerged durable node-file and backlog
/// item-file report. An unmerged tree is a successful report, so this exits
/// non-zero only on a real read error; a clean tree prints a one-line all-clear.
pub fn cmd_conflicts() -> anyhow::Result<()> {
    let cwd = std::env::current_dir()
        .map_err(|e| anyhow::anyhow!("resolving the working directory: {e}"))?;
    let layer_conflicts = unmerged_layer_files(&cwd)?;
    let backlog_conflicts = unmerged_backlog_files(&cwd)?;
    if layer_conflicts.is_empty() && backlog_conflicts.is_empty() {
        println!("spec conflicts: no unmerged durable node files or backlog items");
        return Ok(());
    }
    if !layer_conflicts.is_empty() {
        println!(
            "spec conflicts: {} unmerged durable node file(s):",
            layer_conflicts.len()
        );
        for conflict in &layer_conflicts {
            print!("{}", conflict.render());
        }
    }
    if !backlog_conflicts.is_empty() {
        println!(
            "spec conflicts: {} unmerged backlog item file(s):",
            backlog_conflicts.len()
        );
        for conflict in &backlog_conflicts {
            print!("{}", conflict.render());
        }
    }
    Ok(())
}

/// Apply a chosen side, field and edge resolution to one unmerged node file —
/// the pure decision half of [`cmd_resolve`], with no filesystem, git, process
/// or database access.
///
/// The resolution starts from `side` (default `ours` — the current branch's
/// stage, the one git expects the result in); an absent chosen stage is an
/// error naming the conflict's path. The resolved node's identity is pinned to
/// the requested `(layer, node_type, name)` so a mangled stage can never ferry
/// the resolution to a different file. Each `fields` selection then replaces
/// `body` or one `properties.<key>` with the named stage's value — a key the
/// named stage lacks is removed; and each `edges` selection replaces that one
/// `out`/`in` edge `(kind, other)` with the named stage's matching edge —
/// when the named stage holds none, the edge is removed.
pub fn apply_resolution(
    conflict: &UnmergedLayerFile,
    side: Option<&str>,
    fields: &[(&str, &str)],
    edges: &[(&str, &str, &str, &str)],
    layer: Layer,
    node_type: &str,
    name: &str,
) -> anyhow::Result<NodeFile> {
    let stage = |s: &str| -> Option<&NodeFile> {
        match s {
            "base" => conflict.base.as_ref(),
            "ours" => conflict.ours.as_ref(),
            "theirs" => conflict.theirs.as_ref(),
            _ => None,
        }
    };

    let chosen = side.unwrap_or("ours");
    let mut resolved = stage(chosen)
        .ok_or_else(|| anyhow::anyhow!("`{}` has no `{chosen}` stage", conflict.path))?
        .clone();
    // The path is the identity; the chosen stage's own fields can only agree,
    // but pin them to the requested FQN so a mangled stage can never ferry the
    // resolution to a different file.
    resolved.layer = layer.layer_dir().to_string();
    resolved.node_type = node_type.to_string();
    resolved.name = name.to_string();

    for (field, chosen) in fields {
        let source = stage(chosen)
            .ok_or_else(|| anyhow::anyhow!("`{}` has no `{chosen}` stage", conflict.path))?;
        if *field == "body" {
            resolved.body = source.body.clone();
        } else if let Some(key) = field.strip_prefix("properties.") {
            if key.is_empty() {
                anyhow::bail!(
                    "--field `{field}`: a properties field needs a key (`properties.<key>`)"
                );
            }
            match source.properties.get(key) {
                Some(value) => {
                    resolved.properties.insert(key.to_string(), value.clone());
                }
                None => {
                    resolved.properties.remove(key);
                }
            }
        } else {
            anyhow::bail!("--field `{field}` must be `body` or `properties.<key>`");
        }
    }

    for (dir, kind, other, chosen) in edges {
        let source = stage(chosen)
            .ok_or_else(|| anyhow::anyhow!("`{}` has no `{chosen}` stage", conflict.path))?;
        match *dir {
            "out" => {
                let replacement = source
                    .out
                    .iter()
                    .find(|e| e.kind == *kind && e.target == *other)
                    .cloned();
                resolved
                    .out
                    .retain(|e| !(e.kind == *kind && e.target == *other));
                if let Some(edge) = replacement {
                    resolved.out.push(edge);
                }
            }
            "in" => {
                let replacement = source
                    .in_edges
                    .iter()
                    .find(|e| e.kind == *kind && e.source == *other)
                    .cloned();
                resolved
                    .in_edges
                    .retain(|e| !(e.kind == *kind && e.source == *other));
                if let Some(edge) = replacement {
                    resolved.in_edges.push(edge);
                }
            }
            _ => unreachable!("--edge direction is validated above"),
        }
    }

    Ok(resolved)
}

/// `apg spec resolve <fqn> [--side base|ours|theirs]
/// [--field body=<side>]... [--field properties.<key>=<side>]...
/// [--edge out|in:<kind>:<other>=<side>]...` — apply a chosen side, field, or
/// edge resolution to the unmerged node file for `<fqn>`.
///
/// The resolution starts from the chosen `--side` (default `ours` — the current
/// branch's stage, the one git expects the result in), then each `--field` and
/// `--edge` selection replaces that one dimension with the named stage's value.
/// An `--edge` the named stage does not hold is removed; a
/// `properties.<key>` the named stage does not hold is removed. At least one of
/// `--side`, `--field`, or `--edge` is required — a resolution is chosen, never
/// guessed.
///
/// The resolved node is validated with the same shared durable-spec per-node
/// and per-out-edge validators the write path and merge driver use, written
/// through the canonical [`write_node`] serializer, and gated by
/// [`lint_resolution_scoped`](crate::spec_lint::lint_resolution_scoped) over the
/// tree **with the resolution applied** (the other still-unmerged node files
/// carry conflict markers and are skipped). A real violation restores the
/// conflicted working file and exits non-zero, so nothing invalid lands. On
/// success the path is staged in the git index, clearing its conflict stages.
///
/// This is the conflict-scoped carve-out: it works on the default branch, while
/// the ordinary `apg node`/`apg edge` mutations keep refusing there. Its write
/// is [`write_node`] alone — a pure single-file writer that never opens the
/// database — under the worktree `.trans/specs.lock` flock.
pub fn cmd_resolve(args: &[String]) -> anyhow::Result<()> {
    const USAGE: &str = "usage: apg spec resolve <fqn> [--side base|ours|theirs] \
[--field body|properties.<key>=base|ours|theirs]... \
[--edge out|in:<kind>:<other>=base|ours|theirs]...";

    let mut fqn: Option<&str> = None;
    let mut side: Option<&str> = None;
    let mut fields: Vec<(&str, &str)> = Vec::new();
    // (direction, kind, other endpoint, chosen side)
    let mut edges: Vec<(&str, &str, &str, &str)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--side" => {
                i += 1;
                side =
                    Some(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("--side expects base|ours|theirs: {USAGE}")
                    })?);
            }
            "--field" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--field expects <field>=<side>: {USAGE}"))?;
                let (field, chosen) = value
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("--field expects <field>=<side>: {USAGE}"))?;
                fields.push((field, chosen));
            }
            "--edge" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| {
                    anyhow::anyhow!("--edge expects <out|in>:<kind>:<other>=<side>: {USAGE}")
                })?;
                let (spec, chosen) = value.rsplit_once('=').ok_or_else(|| {
                    anyhow::anyhow!("--edge expects <out|in>:<kind>:<other>=<side>: {USAGE}")
                })?;
                let mut parts = spec.splitn(3, ':');
                let (Some(dir), Some(kind), Some(other), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    anyhow::bail!("--edge expects <out|in>:<kind>:<other>=<side>: {USAGE}");
                };
                if !matches!(dir, "out" | "in") {
                    anyhow::bail!("--edge direction `{dir}` must be `out` or `in`: {USAGE}");
                }
                edges.push((dir, kind, other, chosen));
            }
            other if other.starts_with("--") => {
                anyhow::bail!("unknown flag `{other}`: {USAGE}");
            }
            other => {
                if fqn.is_some() {
                    anyhow::bail!("unexpected argument `{other}`: {USAGE}");
                }
                fqn = Some(other);
            }
        }
        i += 1;
    }

    let fqn = fqn.ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
    let valid_side = |s: &str| matches!(s, "base" | "ours" | "theirs");
    if let Some(s) = side
        && !valid_side(s)
    {
        anyhow::bail!("--side `{s}` must be base, ours, or theirs");
    }
    for (field, chosen) in &fields {
        if !valid_side(chosen) {
            anyhow::bail!(
                "--field `{field}={chosen}`: side `{chosen}` must be base, ours, or theirs"
            );
        }
    }
    for (_, _, _, chosen) in &edges {
        if !valid_side(chosen) {
            anyhow::bail!("--edge side `{chosen}` must be base, ours, or theirs");
        }
    }
    if side.is_none() && fields.is_empty() && edges.is_empty() {
        anyhow::bail!("choose a resolution — one of --side, --field, or --edge: {USAGE}");
    }

    let (layer, node_type, name) = parse_fqn(fqn)?;
    let cwd = std::env::current_dir()
        .map_err(|e| anyhow::anyhow!("resolving the working directory: {e}"))?;
    let apg_root = crate::plan_cmd::require_apg_root()?;
    let _lock = crate::artifacts::db::acquire_spec_lock(&apg_root)?;

    let repo = crate::git::discover_repo(&cwd)?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| {
            anyhow::anyhow!("the repository enclosing {} has no worktree", cwd.display())
        })?
        .to_path_buf();
    let workdir = std::fs::canonicalize(&workdir).unwrap_or(workdir);
    let target = node_file_path(&apg_root, layer, &node_type, &name);
    let target_canon = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
    let index_path = target_canon
        .strip_prefix(&workdir)
        .map_err(|_| anyhow::anyhow!("`{}` is outside the repository worktree", target.display()))?
        .to_path_buf();

    let conflicts = unmerged_layer_files(&cwd)?;
    let conflict = conflicts
        .iter()
        .find(|c| Path::new(&c.path) == index_path.as_path())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no unmerged durable node file for `{fqn}` at {} — run `apg spec conflicts`",
                index_path.display()
            )
        })?;

    let chosen = side.unwrap_or("ours");
    let resolved = apply_resolution(conflict, side, &fields, &edges, layer, &node_type, &name)?;

    // The same shared durable-spec validators the write path and merge driver
    // run, so a malformed resolved node never reaches the writer.
    validate_node(
        layer,
        &resolved.node_type,
        &resolved.name,
        &resolved.properties,
        &BTreeSet::new(),
    )?;
    let from = crate::layers::fqn(layer, &resolved.node_type, &resolved.name);
    let resolved_edges: Vec<(&str, &str, &str)> = resolved
        .out
        .iter()
        .map(|e| (e.kind.as_str(), from.as_str(), e.target.as_str()))
        .collect();
    validate_edges(&resolved_edges)?;

    // Gate before the resolution lands: write the resolved node, run the
    // resolution-scoped lint over the tree with the resolution applied (the
    // other still-unmerged files are skipped), then roll the working file back
    // to its conflicted bytes and refuse if a real violation appears.
    let conflicted = match std::fs::read(&target) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", target.display())),
    };
    let restore = |bytes: Option<&[u8]>| -> anyhow::Result<()> {
        match bytes {
            Some(bytes) => std::fs::write(&target, bytes).map_err(|e| {
                anyhow::anyhow!("{}: restoring the conflicted file: {e}", target.display())
            }),
            None => {
                let _ = std::fs::remove_file(&target);
                Ok(())
            }
        }
    };
    write_node(&apg_root, &resolved)?;
    let errors = match crate::spec_lint::lint_resolution_scoped(&apg_root) {
        Ok(errors) if errors.is_empty() => None,
        Ok(errors) => {
            restore(conflicted.as_deref())?;
            Some(errors)
        }
        Err(error) => {
            restore(conflicted.as_deref())?;
            return Err(error);
        }
    };
    if let Some(errors) = &errors {
        for error in errors {
            eprintln!("apg: spec resolve: {error}");
        }
        anyhow::bail!(
            "spec resolve: {} violation(s) — the resolution for `{fqn}` was not landed",
            errors.len()
        );
    }

    // Land the resolution: stage the resolved file, clearing its conflict
    // stages. Nothing else is staged, committed, or projected.
    let mut index = repo
        .index()
        .map_err(|e| anyhow::anyhow!("opening the git index: {e}"))?;
    index
        .add_path(&index_path)
        .map_err(|e| anyhow::anyhow!("staging {}: {e}", index_path.display()))?;
    index
        .write()
        .map_err(|e| anyhow::anyhow!("writing the git index: {e}"))?;

    println!(
        "spec resolve: resolved `{fqn}` from `{chosen}` and staged {}",
        index_path.display()
    );
    Ok(())
}
