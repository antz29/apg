//! The write-then-durable step of a session write: a validated change is
//! applied to the session's held lbug handle first so it is immediately
//! queryable, and its durable step (node-file serialisation and one git
//! commit) is returned as a [`PendingWrite`] for the caller to queue and
//! commit later.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::artifacts::ArtifactDb;
use crate::git;
use crate::layers::node_file::NodeFile;
use crate::layers::{ProjectionApply, fqn, layer_of, node_file_path};

/// The durable step queued for one applied write: the node files the write
/// changed and the node-file paths it removed, carrying the layout root so the
/// later commit can serialise those node files and make the one git commit.
#[derive(Debug, Clone)]
pub struct PendingWrite {
    /// The layout root whose `apg/layers/**` the durable step writes.
    pub apg_root: PathBuf,
    /// The full new content of every node file the write changed.
    pub writes: Vec<NodeFile>,
    /// The node-file paths the write removed.
    pub deletes: Vec<PathBuf>,
}

/// Validates a change over the session's applied durable node set, applies it
/// to the session's held lbug handle first, and returns the [`PendingWrite`]
/// whose durable step the caller queues.
///
/// Gathers the on-disk node base ([`read_existing_nodes`]), the handle's
/// scanned/planned code universes (`ArtifactDb::code_universes_from_db`) and
/// the worktree's transient record append, then delegates the validate →
/// assemble → ingest → apply sequence to [`apply_write_over`].
///
/// [`resolve`] canonicalises the layout root and queued delete paths through
/// the caller's seam (`SessionIo::canonical_path`), injected so
/// [`applied_base`] performs no disk access.
///
/// [`read_existing_nodes`]: crate::layers::read_existing_nodes
#[allow(clippy::too_many_arguments)]
pub fn apply_write_with_pending(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
    pending: &[PendingWrite],
    db: &ArtifactDb,
    apply: ProjectionApply<'_>,
    resolve: impl Fn(&Path) -> PathBuf,
) -> anyhow::Result<PendingWrite> {
    let disk_base = crate::layers::read_existing_nodes(apg_root)?;
    let (scanned, planned) = db.code_universes_from_db()?;
    apply_write_over(
        apg_root,
        &disk_base,
        writes,
        deletes,
        pending,
        &scanned,
        &planned,
        |records| crate::layers::write::append_transient_records(apg_root, records),
        apply,
        resolve,
    )
}

/// The pure core of [`apply_write_with_pending`] over its injected arguments:
/// the validate → assemble → ingest → apply sequence with no filesystem,
/// database or git access.
///
/// The base the change is validated and assembled over is
/// [`applied_base`]: `disk_base` overlaid with the queued `pending` writes, so
/// a write that has been applied to the handle but not yet committed to disk
/// is seen as part of the base.
///
/// Validation is the write path's `validate_change_over`: per-node uniqueness
/// and name/type rules, the out-edge matrix, the assembled post-change
/// property rules (acyclic `contains`, event-only `publishes`/`subscribes`),
/// in/out edge pairing over the assembled node set, the
/// `implemented-by`/`details` code-ref drift check against the supplied
/// scanned/planned code universes, and the constraint structure rules. A
/// refused change returns before anything is applied or queued.
///
/// The change is then applied to the held handle in one transaction through
/// `apply` (production: [`ArtifactDb::reingest_layers_on`]), before any node
/// file exists on disk: the assembled durable node set (the applied base
/// minus the deleted and overwritten files, plus the writes) is converted to
/// records by `ingest_nodes`, the transient records are re-merged through
/// `append_transient`, and exactly the written and deleted FQNs are detached
/// — so the write is immediately queryable and the projection converges to
/// the state the durable step will serialise.
#[allow(clippy::too_many_arguments)]
pub fn apply_write_over(
    apg_root: &Path,
    disk_base: &[NodeFile],
    writes: &[NodeFile],
    deletes: &[PathBuf],
    pending: &[PendingWrite],
    scanned: &BTreeSet<String>,
    planned: &BTreeSet<String>,
    append_transient: impl FnOnce(&mut Vec<crate::schema::Record>) -> anyhow::Result<()>,
    apply: ProjectionApply<'_>,
    resolve: impl Fn(&Path) -> PathBuf,
) -> anyhow::Result<PendingWrite> {
    let base = applied_base(apg_root, disk_base, pending, resolve);
    crate::layers::validate_change_over(apg_root, &base, writes, deletes, scanned, planned)?;

    let written: BTreeSet<String> = writes
        .iter()
        .map(|n| fqn(layer_of(&n.layer), &n.node_type, &n.name))
        .collect();
    let delete_paths: BTreeSet<&Path> = deletes.iter().map(PathBuf::as_path).collect();

    // The assembled post-change node set, the same set validate_change_over
    // checked: unchanged base nodes plus the writes, minus the deleted and
    // overwritten files.
    let mut assembled: BTreeMap<String, NodeFile> = BTreeMap::new();
    let mut base_fqns: BTreeSet<String> = BTreeSet::new();
    for node in &base {
        let layer = layer_of(&node.layer);
        let f = fqn(layer, &node.node_type, &node.name);
        base_fqns.insert(f.clone());
        let path = node_file_path(apg_root, layer, &node.node_type, &node.name);
        if written.contains(&f) || delete_paths.contains(path.as_path()) {
            continue;
        }
        assembled.insert(f, node.clone());
    }
    for node in writes {
        let f = fqn(layer_of(&node.layer), &node.node_type, &node.name);
        assembled.insert(f, node.clone());
    }

    // The exact delta applied to the held handle: every written FQN (its old
    // incident edges drop) plus every deleted FQN.
    let mut delete_fqns: BTreeSet<String> = written;
    for f in &base_fqns {
        if !assembled.contains_key(f) {
            delete_fqns.insert(f.clone());
        }
    }

    let assembled_nodes: Vec<NodeFile> = assembled.into_values().collect();
    let mut records = crate::layers::ingest_nodes(&assembled_nodes, scanned, planned)?;
    append_transient(&mut records)?;
    apply(&delete_fqns, &records)?;

    Ok(PendingWrite {
        apg_root: apg_root.to_path_buf(),
        writes: writes.to_vec(),
        deletes: deletes.to_vec(),
    })
}

/// [`apply_write_with_pending`] over the raw on-disk node set (no queued
/// pending writes).
pub fn apply_write(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
    db: &ArtifactDb,
    apply: ProjectionApply<'_>,
    resolve: impl Fn(&Path) -> PathBuf,
) -> anyhow::Result<PendingWrite> {
    apply_write_with_pending(apg_root, writes, deletes, &[], db, apply, resolve)
}

/// The session's applied durable node set: `disk_base` overlaid with the queued
/// pending writes in apply order. Within one pending write its deletes drop the
/// nodes whose node-file path under the layout root they name, then its writes
/// replace any node with the same identity (a full node file per identity);
/// across pending writes later entries win.
///
/// [`resolve`] canonicalises the layout root and each queued delete path so a
/// symlinked or alias spelling on either side still agrees. It is injected at
/// the session boundary (`SessionIo::canonical_path`), so this helper performs
/// no disk access of its own.
pub fn applied_base(
    apg_root: &Path,
    disk_base: &[NodeFile],
    pending: &[PendingWrite],
    resolve: impl Fn(&Path) -> PathBuf,
) -> Vec<NodeFile> {
    let apg_root = resolve(apg_root);
    let mut applied: BTreeMap<String, NodeFile> = disk_base
        .iter()
        .map(|n| (fqn(layer_of(&n.layer), &n.node_type, &n.name), n.clone()))
        .collect();
    for p in pending {
        let delete_paths: BTreeSet<PathBuf> = p.deletes.iter().map(|path| resolve(path)).collect();
        applied.retain(|_, node| {
            let layer = layer_of(&node.layer);
            !delete_paths.contains(&node_file_path(
                &apg_root,
                layer,
                &node.node_type,
                &node.name,
            ))
        });
        for node in &p.writes {
            let f = fqn(layer_of(&node.layer), &node.node_type, &node.name);
            applied.insert(f, node.clone());
        }
    }
    applied.into_values().collect()
}

/// Serialise one pending write's changed node files and make exactly one git
/// commit for its durable step (through the shared atomic [`write_set`]), then
/// capture the post-commit git state and refresh the session's held handle's
/// `Scan` row to it.
///
/// A `Scan`-row refresh failure degrades to a warning — the durable write has
/// already landed and the next scan rebuilds. When there is nothing to commit
/// (`write_set` made no commit: unchanged tree, or outside a repo) the same
/// post-step git state is still captured and reconciled, exactly as
/// `write_project_with` does.
///
/// [`write_set`]: crate::layers::write::write_set
pub fn commit_pending(pending: &PendingWrite, db: &ArtifactDb) -> anyhow::Result<()> {
    crate::layers::write::write_set(&pending.apg_root, &pending.writes, &pending.deletes)?;

    let state = git::git_state(&pending.apg_root);
    if let Err(e) = db.refresh_scan_row(
        state.sha.as_deref(),
        state.sha.as_ref().map(|_| state.clean),
        state.content_key.as_deref(),
    ) {
        eprintln!("apg: warning: could not refresh the DB Scan row after node-file commit: {e:#}");
    }
    Ok(())
}

/// Makes every queued applied write durable, in apply order, through the
/// injected commit closure: commits each pending write and removes it from the
/// queue once its commit has landed, so the queue is empty on success.
///
/// This is the durable-step drain for the durable arms of session dispatch
/// (the `query`, `nodes`, `write`, `transient` and `reproject` arms when
/// `request.durable` is true) and for the closing and rebuilding-scan drains,
/// not the non-durable transient path: a non-durable `transient` request leaves
/// earlier pending durable steps queued.
///
/// The first failed commit stops the drain and returns its error; that write
/// and every later one stay queued, in order, so a caller that retries resumes
/// where the drain stopped rather than silently dropping an applied write.
pub fn drain_pending_with<F>(pending: &mut Vec<PendingWrite>, mut commit: F) -> anyhow::Result<()>
where
    F: FnMut(&PendingWrite) -> anyhow::Result<()>,
{
    while let Some(next) = pending.first() {
        commit(next)?;
        pending.remove(0);
    }
    Ok(())
}

/// Makes every queued applied write durable, in apply order, committing each
/// pending write through [`commit_pending`] (delegating the loop to
/// [`drain_pending_with`]).
pub fn drain_pending(pending: &mut Vec<PendingWrite>, db: &ArtifactDb) -> anyhow::Result<()> {
    drain_pending_with(pending, |p| commit_pending(p, db))
}
