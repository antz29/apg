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

use std::path::Path;

use crate::layers::{LAYERS_DIR, NodeFile};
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

/// `apg spec conflicts` — print the unmerged durable node-file report. An
/// unmerged tree is a successful report, so this exits non-zero only on a real
/// read error; a clean tree prints a one-line all-clear.
pub fn cmd_conflicts() -> anyhow::Result<()> {
    let cwd = std::env::current_dir()
        .map_err(|e| anyhow::anyhow!("resolving the working directory: {e}"))?;
    let conflicts = unmerged_layer_files(&cwd)?;
    if conflicts.is_empty() {
        println!("spec conflicts: no unmerged durable node files");
        return Ok(());
    }
    println!(
        "spec conflicts: {} unmerged durable node file(s):",
        conflicts.len()
    );
    for conflict in &conflicts {
        print!("{}", conflict.render());
    }
    Ok(())
}
