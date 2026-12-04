//! `apg spec merge-driver` — git's custom merge driver for the durable
//! `apg/layers/**` node files (SPEC §4.1).
//!
//! Git invokes the registered driver with the three paths `%O` (merge base),
//! `%A` (ours/current — the file git expects the result in) and `%B` (theirs).
//! The driver three-way-merges the one node file with
//! [`crate::layers::merge::merge`], validates the merged node with the same
//! durable-spec validators the write path uses, and only then writes it back
//! through [`crate::layers::node_file::write_node`] (the canonical serializer).
//! Any conflict or invalid result is an error — a non-zero exit leaves the path
//! conflicted rather than landing a conflicting or invalid node file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::artifacts::db::acquire_spec_lock;
use crate::layers::merge::{MergeOutcome, merge};
use crate::layers::node_file::{NodeFile, node_file_path, write_node};
use crate::layers::{Layer, NodeProperties, fqn, validate_edges, validate_node};

/// `apg spec merge-driver <base> <ours> <theirs>` — the argv handler for git's
/// registered node-file merge driver. `args` are git's `%O`, `%A`, `%B` paths
/// in that order (the driver is passed `%O %A %B` by its registered command).
pub fn cmd_merge_driver(args: &[String]) -> anyhow::Result<()> {
    let [base_path, ours_path, theirs_path] = args else {
        anyhow::bail!("usage: apg spec merge-driver <base> <ours> <theirs>");
    };
    let base_path = Path::new(base_path);
    let ours_path = Path::new(ours_path);
    let theirs_path = Path::new(theirs_path);

    let apg_root = apg_root_from_node_file(ours_path)?;
    // Hold the worktree spec flock across the read-merge-validate-write, so the
    // git-invoked driver and a session's durable write cannot overlap.
    let _lock = acquire_spec_lock(&apg_root)?;

    let ours = read_node_file(ours_path)?;
    let theirs = read_node_file(theirs_path)?;
    let base = read_base(base_path, &ours)?;

    let merged = match merge(&base, &ours, &theirs) {
        MergeOutcome::Merged(node) => node,
        MergeOutcome::Conflict(fields) => anyhow::bail!(
            "`{}`: conflicting field(s) {} — leaving the path conflicted",
            ours_path.display(),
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

    // `write_node` derives its path from the identity; pin that derivation to
    // `%A` so a mangled identity can never write a different file while git
    // believes the path is resolved.
    if node_file_path(&apg_root, layer, &merged.node_type, &merged.name) != ours_path {
        anyhow::bail!(
            "`{}`: merged identity `{from}` does not match its path — leaving the path conflicted",
            ours_path.display()
        );
    }

    write_node(&apg_root, &merged)?;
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
