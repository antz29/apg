//! The atomic multi-file write-through and the durable-mutation orchestrator
//! (SPEC §2.2/§4.1/§4.2): validate the complete change, apply the exact delta
//! to the worktree database first, and then write every affected node file
//! (and delete the removed ones) in one commit.
//!
//! Durable `apg node` / `apg edge` mutations run as one critical section: the
//! per-invocation [`crate::session::Session`] holds the blocking worktree lock,
//! and [`write_project`] validate-and-applies the change through that session's
//! held write handle, then serialises every affected node file (and deletes the
//! removed ones) in one commit. [`write_set`] is the shared atomic step: one
//! logical mutation's writes and deletes, plus exactly ONE git commit.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::artifacts;
use crate::artifacts::stamp::{gate, relevant_set::StampName};
use crate::git;
use crate::schema::Record;

use super::catalog::{LAYERS_DIR, LAYERS_TREE, Layer, StoragePolicy, TRANS_DIR};
use super::code_refs::validate_code_refs;
use super::node_file::{NodeFile, fqn, node_file_path};
use super::validate::{
    check_edge_pairing, eval_constraint, parse_fqn, valid_name, validate_edges, validate_node,
};
use super::{layer_of, validate_assembled_rules};

// ---------------------------------------------------------------------------
// SPEC §4.1 — the injectable write sink
// ---------------------------------------------------------------------------

/// The injectable seam under the layers write path: node-file reads, staging
/// writes/deletes with rollback, the one git commit, the projection apply, the
/// write-gate probes and guards, session requests, and the mutation-hook slot.
/// The real filesystem/git/session implementation is [`FsWriteSink`]; an
/// in-memory sink can implement the same trait so write decisions run without
/// filesystem, git or database I/O.
pub trait WriteSink {
    /// Read every durable node file under `apg/layers/` into a [`NodeFile`]
    /// vector (no validation). The FQN is derived from the path, never read.
    fn read_existing_nodes(&self, apg_root: &Path) -> anyhow::Result<Vec<NodeFile>>;

    /// Snapshot the prior bytes of `path` before it is written or deleted
    /// (`None` when it does not exist).
    fn read_prior(&self, path: &Path) -> Option<Vec<u8>>;

    /// Stage one node file's bytes at `path`, creating its parent directories.
    fn write_file(&self, path: &Path, bytes: &[u8]) -> anyhow::Result<()>;

    /// Remove one node file; an already-absent path is success.
    fn delete_file(&self, path: &Path) -> anyhow::Result<()>;

    /// Restore one path after a failed write, delete or commit: write back its
    /// prior bytes, or remove the file when it did not previously exist
    /// (best-effort).
    fn restore_file(&self, path: &Path, prior: Option<&[u8]>);

    /// Commit the staged writes and deletes in exactly one commit, returning
    /// whether a commit landed (`Ok(false)` when there was nothing to commit or
    /// outside a git repo).
    fn commit(&self, apg_root: &Path, writes: &[&Path], deletes: &[&Path]) -> anyhow::Result<bool>;

    /// Re-anchor the recorded scan_meta after a node-file commit.
    fn reanchor_scan_meta(&self, apg_root: &Path) -> anyhow::Result<()>;

    /// Apply the exact projection delta — the delete FQN set and the records —
    /// through `project`.
    fn apply_projection(
        &self,
        delete_fqns: &BTreeSet<String>,
        records: &[Record],
        project: ProjectionApply<'_>,
    ) -> anyhow::Result<()>;

    /// The caller's [`gate::global_delta_touched`] answer.
    fn global_delta_touched(&self, apg_root: &Path) -> anyhow::Result<bool>;

    /// Require every predecessor review stamp in `required` to be current.
    fn require_predecessor(&self, apg_root: &Path, required: &[StampName]) -> anyhow::Result<()>;

    /// Whether a `db.lbug` exists under `apg/.trans/`.
    fn db_present(&self, apg_root: &Path) -> bool;

    /// The stale-graph refusal message, or `None` when the graph is fresh.
    fn refusal_message(&self, apg_root: &Path) -> Option<String>;

    /// The project-context membership guard.
    fn require_project_context(&self, apg_root: &Path) -> anyhow::Result<()>;

    /// Send one request to the worktree's live session.
    fn request(
        &self,
        apg_root: &Path,
        request: &crate::session::protocol::Request,
    ) -> anyhow::Result<Vec<crate::session::protocol::Response>>;

    /// Install the one-shot mutation hook for `point` in this sink's slot.
    fn install_mutation_hook(
        &self,
        point: MutationBoundary,
        hook: Box<dyn FnOnce() -> anyhow::Result<()>>,
    );

    /// Fire the one-shot mutation hook installed for `point`, if any.
    fn fire_mutation_hook(&self, point: MutationBoundary) -> anyhow::Result<()>;
}

// ---------------------------------------------------------------------------
// SPEC §4.1 — atomic multi-file write-through
// ---------------------------------------------------------------------------

/// Write a SET of node files atomically (SPEC §4.1 "renames / deletions are
/// atomic write-throughs"): one logical mutation updates ALL affected files —
/// the moved/removed file plus every referencing file whose edges/FQNs change
/// — and commits once. `writes` is the complete set of affected node files
/// (full new content for each); each path is derived from its own
/// layer/type/name, exactly as [`write_node`] derives it
/// (`<apg_root>/layers/<layer>/<type>/<name>.json`).
///
/// The complete proposed change is validated BEFORE anything is written, and
/// on any failure the previous state is restored — never leave mismatched
/// endpoint files. The pre-check here is **structural**, not semantic:
///
/// - a plans-layer node is refused (plans is transient — `.trans/plans/` only
///   — never a durable node-file layer);
/// - an allowlist-violating name is refused (reuse [`valid_name`] — never
///   sanitized);
/// - two `writes` entries colliding on the same path/FQN are refused.
///
/// The FULL semantic validation — [`validate_node`] uniqueness against the
/// whole store, [`validate_edges`]' edge matrix, and
/// [`check_edge_pairing`](super::validate::check_edge_pairing) over the
/// assembled post-mutation node set —
/// is the caller's job: `write_project` runs all three through
/// [`validate_change_over`] before this, and the ingest-side pairing check
/// stays the whole-store structural backstop.
///
/// Atomicity: for every path, the pre-existing bytes are recorded
/// (`None` when the file did not exist) BEFORE any write; then all files are
/// written (parent dirs created). If ANY write fails, every path is restored —
/// write back the recorded bytes, or delete the file if it did not previously
/// exist — and the error is returned. After all writes succeed, the affected
/// paths are committed in a single commit; a commit failure rolls the writes
/// back too. Outside a git repo there is no commit — the mutation still lands
/// on disk (keeps non-git temp-dir tests working; real mutations run in a
/// project worktree).
pub fn write_through(apg_root: &Path, writes: &[NodeFile]) -> anyhow::Result<()> {
    write_through_with(&FsWriteSink, apg_root, writes)
}

/// [`write_through`] over a caller-supplied [`WriteSink`]: the real sink keeps
/// the filesystem/git behaviour, while an in-memory sink keeps the whole
/// write-through (staging, one commit, the `scan_meta` re-anchor) pure.
pub fn write_through_with(
    sink: &dyn WriteSink,
    apg_root: &Path,
    writes: &[NodeFile],
) -> anyhow::Result<()> {
    if write_set_with(sink, apg_root, writes, &[])? {
        // Re-anchor the staleness gate's recorded scan_meta (mirrors the JSONL
        // funnel's commit path — DB and tree in sync by construction). A
        // re-anchor failure degrades to a warning.
        if let Err(e) = sink.reanchor_scan_meta(apg_root) {
            eprintln!("apg: warning: could not re-anchor scan_meta after node-file commit: {e:#}");
        }
    }
    Ok(())
}

/// Restore the previous state of every path after a failed write through
/// `sink`: write back the recorded bytes, or delete the file when it did not
/// previously exist. Best-effort — the caller returns the primary failure; a
/// rollback step that cannot be applied (e.g. a path blocked by a directory)
/// is left as-is.
fn rollback(sink: &dyn WriteSink, paths: &[PathBuf], prior: &[Option<Vec<u8>>]) {
    for (path, prev) in paths.iter().zip(prior.iter()) {
        sink.restore_file(path, prev.as_deref());
    }
}

// ---------------------------------------------------------------------------
// SPEC §4.1/§4.2 — the durable mutation orchestrator
// ---------------------------------------------------------------------------

/// Read every durable node file under `apg/layers/` into a [`NodeFile`] vector
/// (no validation) — the identity universe `validate_change` and `write_project`
/// resolve writes against. The FQN is derived from the path, never read.
///
/// Public so the e2e integration crates reach it as
/// `apg::layers::read_existing_nodes` (e.g. the `testutil` crash-durability
/// test pairs the read store with
/// [`check_edge_pairing`](super::validate::check_edge_pairing)).
pub fn read_existing_nodes(apg_root: &Path) -> anyhow::Result<Vec<NodeFile>> {
    FsWriteSink.read_existing_nodes(apg_root)
}

/// The real filesystem/git/session [`WriteSink`] behind the public write
/// helpers.
pub struct FsWriteSink;

impl WriteSink for FsWriteSink {
    fn read_existing_nodes(&self, apg_root: &Path) -> anyhow::Result<Vec<NodeFile>> {
        let mut nodes: Vec<NodeFile> = Vec::new();
        for (layer_dir, types) in LAYERS_TREE {
            for node_type in *types {
                let dir = apg_root.join(LAYERS_DIR).join(layer_dir).join(node_type);
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.extension().is_some_and(|e| e == "json") {
                        continue;
                    }
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_string();
                    let text = std::fs::read_to_string(&path)
                        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
                    let nf: NodeFile = serde_json::from_str(&text)
                        .map_err(|e| anyhow::anyhow!("{}: bad node file: {e}", path.display()))?;
                    if nf.layer != *layer_dir || nf.node_type != *node_type || nf.name != name {
                        anyhow::bail!(
                            "node file {}: layer/type/name fields must match the path segments",
                            path.display()
                        );
                    }
                    nodes.push(nf);
                }
            }
        }
        nodes.sort_by(|a, b| {
            (&a.layer, &a.node_type, &a.name).cmp(&(&b.layer, &b.node_type, &b.name))
        });
        Ok(nodes)
    }

    fn read_prior(&self, path: &Path) -> Option<Vec<u8>> {
        std::fs::read(path).ok()
    }

    fn write_file(&self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Err(anyhow::anyhow!(
                "create_dir_all {} failed: {e}",
                parent.display()
            ));
        }
        std::fs::write(path, bytes)
            .map_err(|e| anyhow::anyhow!("write {} failed: {e}", path.display()))
    }

    fn delete_file(&self, path: &Path) -> anyhow::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(anyhow::anyhow!("delete {} failed: {e}", path.display())),
        }
    }

    fn restore_file(&self, path: &Path, prior: Option<&[u8]>) {
        match prior {
            Some(bytes) => {
                let _ = std::fs::write(path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn commit(&self, apg_root: &Path, writes: &[&Path], deletes: &[&Path]) -> anyhow::Result<bool> {
        if !git::in_repo(apg_root) {
            return Ok(false);
        }
        let all_refs: Vec<&Path> = writes.iter().chain(deletes.iter()).copied().collect();
        let msg = git::graph_mutation_message(apg_root, &all_refs);
        match git::commit_files(apg_root, writes, deletes, &msg) {
            Ok(Some(_)) => Ok(true),
            Ok(None) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn reanchor_scan_meta(&self, apg_root: &Path) -> anyhow::Result<()> {
        git::reanchor_scan_meta(apg_root, &git::git_state(apg_root))
    }

    fn apply_projection(
        &self,
        delete_fqns: &BTreeSet<String>,
        records: &[Record],
        project: ProjectionApply<'_>,
    ) -> anyhow::Result<()> {
        project(delete_fqns, records)
    }

    fn global_delta_touched(&self, apg_root: &Path) -> anyhow::Result<bool> {
        gate::global_delta_touched(apg_root)
    }

    fn require_predecessor(&self, apg_root: &Path, required: &[StampName]) -> anyhow::Result<()> {
        gate::require_predecessor(apg_root, "", required)
    }

    fn db_present(&self, apg_root: &Path) -> bool {
        apg_root.join(TRANS_DIR).join("db.lbug").exists()
    }

    fn refusal_message(&self, apg_root: &Path) -> Option<String> {
        // The write gate renders from the digest-free write-path snapshot.
        git::refusal_message_from_snapshot(git::freshness_snapshot(apg_root))
    }

    fn require_project_context(&self, apg_root: &Path) -> anyhow::Result<()> {
        git::require_project_context(apg_root)
    }

    fn request(
        &self,
        apg_root: &Path,
        request: &crate::session::protocol::Request,
    ) -> anyhow::Result<Vec<crate::session::protocol::Response>> {
        crate::session::request(apg_root, request)
    }

    fn install_mutation_hook(
        &self,
        point: MutationBoundary,
        hook: Box<dyn FnOnce() -> anyhow::Result<()>>,
    ) {
        MUTATION_HOOK.with(|cell| *cell.borrow_mut() = Some((point, hook)));
    }

    fn fire_mutation_hook(&self, point: MutationBoundary) -> anyhow::Result<()> {
        fire_mutation_hook(point)
    }
}

/// An in-memory [`WriteSink`] over a path-to-bytes node-file map: the seam's
/// test double. It records every write, delete, commit, restore, projection
/// apply, predecessor check, re-anchor and session request, and answers the
/// gate/guard probes from injected values. No filesystem, git or database I/O.
pub struct MemWriteSink {
    files: RefCell<BTreeMap<PathBuf, Vec<u8>>>,
    writes: RefCell<Vec<(PathBuf, Vec<u8>)>>,
    deletes: RefCell<Vec<PathBuf>>,
    commits: RefCell<Vec<(Vec<PathBuf>, Vec<PathBuf>)>>,
    restores: RefCell<Vec<PathBuf>>,
    reanchors: Cell<usize>,
    projection_calls: RefCell<Vec<(BTreeSet<String>, Vec<Record>)>>,
    predecessor_checks: RefCell<Vec<Vec<StampName>>>,
    requests: RefCell<Vec<crate::session::protocol::Request>>,
    request_responses: RefCell<Vec<crate::session::protocol::Response>>,
    global_delta_touched: Cell<bool>,
    db_present: Cell<bool>,
    refusal_message: RefCell<Option<String>>,
    predecessor_failure: RefCell<Option<String>>,
    project_context_failure: RefCell<Option<String>>,
    projection_failure: RefCell<Option<String>>,
    commit_failure: RefCell<Option<String>>,
    reanchor_failure: RefCell<Option<String>>,
    request_failure: RefCell<Option<String>>,
    write_failure: RefCell<Option<PathBuf>>,
    delete_failure: RefCell<Option<PathBuf>>,
    mutation_hook: RefCell<Option<MutationHook>>,
}

impl Default for MemWriteSink {
    fn default() -> Self {
        Self::new()
    }
}

impl MemWriteSink {
    /// An empty in-memory sink: no node files, every gate/guard probe
    /// permissive (`db_present` false, no refusal message, no failures).
    pub fn new() -> Self {
        Self {
            files: RefCell::new(BTreeMap::new()),
            writes: RefCell::new(Vec::new()),
            deletes: RefCell::new(Vec::new()),
            commits: RefCell::new(Vec::new()),
            restores: RefCell::new(Vec::new()),
            reanchors: Cell::new(0),
            projection_calls: RefCell::new(Vec::new()),
            predecessor_checks: RefCell::new(Vec::new()),
            requests: RefCell::new(Vec::new()),
            request_responses: RefCell::new(Vec::new()),
            global_delta_touched: Cell::new(false),
            db_present: Cell::new(false),
            refusal_message: RefCell::new(None),
            predecessor_failure: RefCell::new(None),
            project_context_failure: RefCell::new(None),
            projection_failure: RefCell::new(None),
            commit_failure: RefCell::new(None),
            reanchor_failure: RefCell::new(None),
            request_failure: RefCell::new(None),
            write_failure: RefCell::new(None),
            delete_failure: RefCell::new(None),
            mutation_hook: RefCell::new(None),
        }
    }

    /// Seed one node file's bytes in the map without recording a write.
    pub fn seed_file(&self, path: impl Into<PathBuf>, bytes: impl Into<Vec<u8>>) {
        self.files.borrow_mut().insert(path.into(), bytes.into());
    }

    /// Seed one [`NodeFile`] at its derived path (pretty JSON) without
    /// recording a write.
    pub fn seed_node(&self, apg_root: &Path, node: &NodeFile) -> anyhow::Result<()> {
        let path = node_file_path(apg_root, layer_of(&node.layer), &node.node_type, &node.name);
        let bytes = serde_json::to_string_pretty(node)?;
        self.seed_file(path, bytes.into_bytes());
        Ok(())
    }

    /// One file's current bytes.
    pub fn file(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.borrow().get(path).cloned()
    }

    /// The whole path-to-bytes map.
    pub fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        self.files.borrow().clone()
    }

    /// Recorded writes, in order.
    pub fn writes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        self.writes.borrow().clone()
    }

    /// Recorded deletes, in order.
    pub fn deletes(&self) -> Vec<PathBuf> {
        self.deletes.borrow().clone()
    }

    /// Recorded commits: `(write paths, delete paths)` per commit call.
    pub fn commits(&self) -> Vec<(Vec<PathBuf>, Vec<PathBuf>)> {
        self.commits.borrow().clone()
    }

    /// Recorded rollback restores, in order.
    pub fn restores(&self) -> Vec<PathBuf> {
        self.restores.borrow().clone()
    }

    /// Recorded projection applies: `(delete FQNs, records)` per call.
    pub fn projection_calls(&self) -> Vec<(BTreeSet<String>, Vec<Record>)> {
        self.projection_calls.borrow().clone()
    }

    /// Recorded predecessor-stamp checks: the required stamp names per call.
    pub fn predecessor_checks(&self) -> Vec<Vec<StampName>> {
        self.predecessor_checks.borrow().clone()
    }

    /// Recorded session requests, in order.
    pub fn requests(&self) -> Vec<crate::session::protocol::Request> {
        self.requests.borrow().clone()
    }

    /// How many times the scan_meta re-anchor was requested.
    pub fn reanchor_count(&self) -> usize {
        self.reanchors.get()
    }

    /// The injected [`WriteSink::global_delta_touched`] answer.
    pub fn set_global_delta_touched(&self, touched: bool) {
        self.global_delta_touched.set(touched);
    }

    /// The injected [`WriteSink::db_present`] answer.
    pub fn set_db_present(&self, present: bool) {
        self.db_present.set(present);
    }

    /// The injected [`WriteSink::refusal_message`] answer.
    pub fn set_refusal_message(&self, message: Option<&str>) {
        *self.refusal_message.borrow_mut() = message.map(str::to_string);
    }

    /// One-shot failure for the next [`WriteSink::write_file`] call.
    pub fn set_write_failure(&self, path: Option<&Path>) {
        *self.write_failure.borrow_mut() = path.map(Path::to_path_buf);
    }

    /// One-shot failure for the next [`WriteSink::delete_file`] call.
    pub fn set_delete_failure(&self, path: Option<&Path>) {
        *self.delete_failure.borrow_mut() = path.map(Path::to_path_buf);
    }

    /// One-shot failure for the next [`WriteSink::commit`] call.
    pub fn set_commit_failure(&self, message: Option<&str>) {
        *self.commit_failure.borrow_mut() = message.map(str::to_string);
    }

    /// One-shot failure for the next [`WriteSink::apply_projection`] call.
    pub fn set_projection_failure(&self, message: Option<&str>) {
        *self.projection_failure.borrow_mut() = message.map(str::to_string);
    }

    /// One-shot failure for the next [`WriteSink::reanchor_scan_meta`] call.
    pub fn set_reanchor_failure(&self, message: Option<&str>) {
        *self.reanchor_failure.borrow_mut() = message.map(str::to_string);
    }

    /// One-shot failure for the next [`WriteSink::require_predecessor`] call.
    pub fn set_predecessor_failure(&self, message: Option<&str>) {
        *self.predecessor_failure.borrow_mut() = message.map(str::to_string);
    }

    /// One-shot failure for the next [`WriteSink::require_project_context`] call.
    pub fn set_project_context_failure(&self, message: Option<&str>) {
        *self.project_context_failure.borrow_mut() = message.map(str::to_string);
    }

    /// One-shot failure for the next [`WriteSink::request`] call.
    pub fn set_request_failure(&self, message: Option<&str>) {
        *self.request_failure.borrow_mut() = message.map(str::to_string);
    }

    /// The responses every [`WriteSink::request`] call answers with.
    pub fn set_request_responses(&self, responses: Vec<crate::session::protocol::Response>) {
        *self.request_responses.borrow_mut() = responses;
    }
}

impl WriteSink for MemWriteSink {
    fn read_existing_nodes(&self, apg_root: &Path) -> anyhow::Result<Vec<NodeFile>> {
        let files = self.files.borrow();
        let mut nodes: Vec<NodeFile> = Vec::new();
        for (layer_dir, types) in LAYERS_TREE {
            for node_type in *types {
                let dir = apg_root.join(LAYERS_DIR).join(layer_dir).join(node_type);
                for (path, bytes) in files.iter() {
                    if path.parent() != Some(dir.as_path()) {
                        continue;
                    }
                    if !path.extension().is_some_and(|e| e == "json") {
                        continue;
                    }
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_string();
                    let text = std::str::from_utf8(bytes)
                        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
                    let nf: NodeFile = serde_json::from_str(text)
                        .map_err(|e| anyhow::anyhow!("{}: bad node file: {e}", path.display()))?;
                    if nf.layer != *layer_dir || nf.node_type != *node_type || nf.name != name {
                        anyhow::bail!(
                            "node file {}: layer/type/name fields must match the path segments",
                            path.display()
                        );
                    }
                    nodes.push(nf);
                }
            }
        }
        nodes.sort_by(|a, b| {
            (&a.layer, &a.node_type, &a.name).cmp(&(&b.layer, &b.node_type, &b.name))
        });
        Ok(nodes)
    }

    fn read_prior(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.borrow().get(path).cloned()
    }

    fn write_file(&self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        if self.write_failure.borrow().as_deref() == Some(path) {
            self.write_failure.borrow_mut().take();
            return Err(anyhow::anyhow!("mem sink: write {} failed", path.display()));
        }
        self.files
            .borrow_mut()
            .insert(path.to_path_buf(), bytes.to_vec());
        self.writes
            .borrow_mut()
            .push((path.to_path_buf(), bytes.to_vec()));
        Ok(())
    }

    fn delete_file(&self, path: &Path) -> anyhow::Result<()> {
        if self.delete_failure.borrow().as_deref() == Some(path) {
            self.delete_failure.borrow_mut().take();
            return Err(anyhow::anyhow!(
                "mem sink: delete {} failed",
                path.display()
            ));
        }
        self.files.borrow_mut().remove(path);
        self.deletes.borrow_mut().push(path.to_path_buf());
        Ok(())
    }

    fn restore_file(&self, path: &Path, prior: Option<&[u8]>) {
        self.restores.borrow_mut().push(path.to_path_buf());
        match prior {
            Some(bytes) => {
                self.files
                    .borrow_mut()
                    .insert(path.to_path_buf(), bytes.to_vec());
            }
            None => {
                self.files.borrow_mut().remove(path);
            }
        }
    }

    fn commit(
        &self,
        _apg_root: &Path,
        writes: &[&Path],
        deletes: &[&Path],
    ) -> anyhow::Result<bool> {
        self.commits.borrow_mut().push((
            writes.iter().map(|p| p.to_path_buf()).collect(),
            deletes.iter().map(|p| p.to_path_buf()).collect(),
        ));
        if let Some(msg) = self.commit_failure.borrow_mut().take() {
            return Err(anyhow::anyhow!(msg));
        }
        Ok(true)
    }

    fn reanchor_scan_meta(&self, _apg_root: &Path) -> anyhow::Result<()> {
        self.reanchors.set(self.reanchors.get() + 1);
        if let Some(msg) = self.reanchor_failure.borrow_mut().take() {
            return Err(anyhow::anyhow!(msg));
        }
        Ok(())
    }

    fn apply_projection(
        &self,
        delete_fqns: &BTreeSet<String>,
        records: &[Record],
        project: ProjectionApply<'_>,
    ) -> anyhow::Result<()> {
        self.projection_calls
            .borrow_mut()
            .push((delete_fqns.clone(), records.to_vec()));
        if let Some(msg) = self.projection_failure.borrow_mut().take() {
            return Err(anyhow::anyhow!(msg));
        }
        project(delete_fqns, records)
    }

    fn global_delta_touched(&self, _apg_root: &Path) -> anyhow::Result<bool> {
        Ok(self.global_delta_touched.get())
    }

    fn require_predecessor(&self, _apg_root: &Path, required: &[StampName]) -> anyhow::Result<()> {
        self.predecessor_checks.borrow_mut().push(required.to_vec());
        if let Some(msg) = self.predecessor_failure.borrow_mut().take() {
            return Err(anyhow::anyhow!(msg));
        }
        Ok(())
    }

    fn db_present(&self, _apg_root: &Path) -> bool {
        self.db_present.get()
    }

    fn refusal_message(&self, _apg_root: &Path) -> Option<String> {
        self.refusal_message.borrow().clone()
    }

    fn require_project_context(&self, _apg_root: &Path) -> anyhow::Result<()> {
        if let Some(msg) = self.project_context_failure.borrow_mut().take() {
            return Err(anyhow::anyhow!(msg));
        }
        Ok(())
    }

    fn request(
        &self,
        _apg_root: &Path,
        request: &crate::session::protocol::Request,
    ) -> anyhow::Result<Vec<crate::session::protocol::Response>> {
        self.requests.borrow_mut().push(request.clone());
        if let Some(msg) = self.request_failure.borrow_mut().take() {
            return Err(anyhow::anyhow!(msg));
        }
        Ok(self.request_responses.borrow().clone())
    }

    fn install_mutation_hook(
        &self,
        point: MutationBoundary,
        hook: Box<dyn FnOnce() -> anyhow::Result<()>>,
    ) {
        *self.mutation_hook.borrow_mut() = Some((point, hook));
    }

    fn fire_mutation_hook(&self, point: MutationBoundary) -> anyhow::Result<()> {
        let hook = {
            let mut slot = self.mutation_hook.borrow_mut();
            match slot.as_ref() {
                Some((p, _)) if *p == point => slot.take().map(|(_, hook)| hook),
                _ => None,
            }
        };
        match hook {
            Some(hook) => hook(),
            None => Ok(()),
        }
    }
}

/// Derive the (layer, type, name) identity of a node file path under
/// `apg/layers/` (the inverse of [`write_node`]'s path derivation). Pure
/// lexical path identity: the path is stripped against `apg_root`'s
/// `layers/` directory with no filesystem canonicalisation, so a delete path
/// resolves without I/O; a symlinked or alias root spelling is canonicalised
/// at the session boundary before it reaches here.
fn identity_from_path(apg_root: &Path, path: &Path) -> Option<(Layer, String, String)> {
    let root = apg_root.join(LAYERS_DIR);
    let rel = path.strip_prefix(&root).ok()?;
    let mut comps = rel.components();
    let layer_dir = comps.next()?.as_os_str().to_str()?.to_string();
    let node_type = comps.next()?.as_os_str().to_str()?.to_string();
    let name = comps.next()?.as_os_str().to_str()?.to_string();
    let name = name.strip_suffix(".json")?.to_string();
    let layer = Layer::ALL.iter().find(|l| l.layer_dir() == layer_dir)?;
    Some((*layer, node_type, name))
}

/// Validate a complete proposed mutation BEFORE anything is written (SPEC
/// §4.1 "the complete proposed change is validated before anything is
/// written"): every written node passes [`validate_node`], every written node's
/// out-edge passes [`validate_edges`], the assembled post-mutation set
/// (existing nodes minus deleted/overwritten, plus the writes) satisfies the
/// property-aware §4 rules ([`validate_assembled_rules`]: acyclic
/// contains trees; `Entity (kind: event)` publishes/subscribes
/// targets) and [`check_edge_pairing`](super::validate::check_edge_pairing),
/// every written constraint passes
/// [`eval_constraint`]'s structure rules (a constraint's scope is its layer,
/// and an implementation-layer constraint may narrow tier 4 with one
/// `applies-to` edge per Language it binds), and every assembled
/// `implemented-by` target is Real or Pending against the worktree database's
/// scanned/planned code universes
/// ([`code_universes`](crate::artifacts::code_universes), which reads over the
/// handle-free [`crate::session::request`] to the worktree's live session and
/// opens no database handle itself;
/// [`validate_code_refs`]; a Drift target aborts before the write). The
/// database is the one code-identity source: an absent database refuses the
/// write with its own `run \`apg scan\` first` error rather than recording the
/// refs unvalidated. Pure read — no write.
pub fn validate_change(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
) -> anyhow::Result<()> {
    // The effective base is the on-disk store, read through the write sink;
    // the validation body is shared with the base-supplied variant via
    // [`validate_change_over`].
    let base = FsWriteSink.read_existing_nodes(apg_root)?;

    // The code-identity source is the worktree database
    // ([`artifacts::code_universes`]).
    let (scanned, planned) = artifacts::code_universes(apg_root)?;

    validate_change_over(apg_root, &base, writes, deletes, &scanned, &planned)
}

/// Validate a complete proposed mutation against a caller-supplied **effective
/// base node set** instead of re-reading `apg/layers/**`. `base` is the
/// cumulative state the proposed `writes`/`deletes` apply over: the on-disk node
/// set (`read_existing_nodes(apg_root)`).
/// `scanned`/`planned` are the two code-FQN universes the `implemented-by`
/// drift check resolves against, supplied by the caller so this entry point
/// performs no filesystem, git or database I/O: the caller resolves them from
/// the worktree database's [`code_universes`](crate::artifacts::code_universes)
/// — no database handle is opened and `apg/.trans/graph.jsonl` is never read.
/// `apg_root` is used only for the lexical delete-path identity
/// ([`identity_from_path`]). Every
/// check is otherwise identical to [`validate_change`] — per-node uniqueness,
/// the out-edge matrix ([`validate_edges`]), the assembled §4 rules
/// ([`validate_assembled_rules`]), in/out edge pairing over the assembled set
/// ([`check_edge_pairing`](super::validate::check_edge_pairing)), the
/// code-ref drift check over `implemented-by` and `details` targets
/// ([`validate_code_refs`]), and the constraint structure rules
/// ([`eval_constraint`]) — so a change validates against the base the caller
/// supplies: an edge to a node the same change adds
/// is accepted rather than rejected because it is absent on disk. Edge pairing
/// is checked here over the assembled post-mutation set, so an edge whose
/// authored counterpart no node file supplies is refused before anything is
/// written and committed; the ingest-side pairing check stays the whole-store
/// structural backstop. Pure read — no write.
pub fn validate_change_over(
    apg_root: &Path,
    base: &[NodeFile],
    writes: &[NodeFile],
    deletes: &[PathBuf],
    scanned: &BTreeSet<String>,
    planned: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let mut existing: BTreeMap<String, NodeFile> = BTreeMap::new();
    for n in base {
        let f = fqn(layer_of(&n.layer), &n.node_type, &n.name);
        existing.insert(f, n.clone());
    }

    // Remove the deleted files and the overwritten files from the current set.
    let mut deleted_fqns: BTreeSet<String> = BTreeSet::new();
    for path in deletes {
        if let Some((layer, node_type, name)) = identity_from_path(apg_root, path) {
            deleted_fqns.insert(fqn(layer, &node_type, &name));
        }
    }
    let written_fqns: BTreeSet<String> = writes
        .iter()
        .map(|n| fqn(layer_of(&n.layer), &n.node_type, &n.name))
        .collect();
    existing.retain(|f, _| !deleted_fqns.contains(f) && !written_fqns.contains(f));

    // The uniqueness universe: everything currently present EXCEPT the nodes
    // this change (re)writes — so an overwrite does not trip its own uniqueness.
    let mut universe: BTreeSet<(Layer, String, String)> = existing
        .keys()
        .map(|f| {
            let (l, t, n) = parse_fqn(f).expect("existing FQN must parse");
            (l, t, n)
        })
        .collect();

    // Per-node + per-edge validation over the written set. Delete FQNs are
    // resolved by the pure lexical `identity_from_path`; a write/delete path
    // overlap is refused upstream by `write_set`, not here.
    for n in writes {
        let layer = layer_of(&n.layer);
        validate_node(layer, &n.node_type, &n.name, &n.properties, &universe)?;
        universe.insert((layer, n.node_type.clone(), n.name.clone()));
    }
    for n in writes {
        let from = fqn(layer_of(&n.layer), &n.node_type, &n.name);
        let edges: Vec<(&str, &str, &str)> = n
            .out
            .iter()
            .map(|oe| (oe.kind.as_str(), from.as_str(), oe.target.as_str()))
            .collect();
        validate_edges(&edges)?;
    }

    // The assembled post-mutation node set, FQN → node file (a write overrides
    // the current file) — the property-aware §3.3 rules and the code-ref drift
    // check need the full set, not just the writes.
    let mut assembled: BTreeMap<String, &NodeFile> =
        existing.iter().map(|(f, n)| (f.clone(), n)).collect();
    for n in writes {
        assembled.insert(fqn(layer_of(&n.layer), &n.node_type, &n.name), n);
    }

    // SPEC §4.1 in/out edge pairing over the assembled post-mutation set: an
    // out/in edge whose authored counterpart no node file supplies is refused
    // BEFORE the write and its one commit, so a bad mutation never lands a
    // dangling half (the ingest-side check stays the whole-store backstop).
    // `check_edge_pairing` takes an owned slice; the assembled values are
    // borrowed.
    let assembled_nodes: Vec<NodeFile> = assembled.values().map(|n| (*n).clone()).collect();
    check_edge_pairing(&assembled_nodes)?;

    // SPEC §4 property rules over the assembled set: `contains` trees acyclic,
    // and publishes/subscribes targets are Entity (kind: event).
    // Both abort before anything is written.
    validate_assembled_rules(&assembled, &universe)?;

    // Code-ref drift (SPEC §4.1): an `implemented-by` or `details` target gone
    // from the scanned graph, written by THIS change, must abort BEFORE
    // anything is written — otherwise the file lands and commits and only the
    // step-5 re-merge fails (a committed partial mutation). Only the written
    // nodes' out edges are checked: an untouched dangling claim in the base
    // must not block a change that drops it (the scan tolerates and drops
    // gone claims). The code-identity source is the caller-supplied
    // `scanned`/`planned` universes — resolved from the worktree database's
    // handle, which the write-through critical section already holds — so
    // this admission check performs NO file I/O and never opens `db.lbug`.
    let refs: Vec<&str> = writes
        .iter()
        .flat_map(|n| n.out.iter())
        .filter(|oe| matches!(oe.kind.as_str(), "implemented-by" | "details"))
        .map(|oe| oe.target.as_str())
        .collect();
    validate_code_refs(&refs, scanned, planned)?;

    // Constraint validation (SPEC §7.1): [`eval_constraint`] owns the
    // structural rules (name allowlist, type-in-layer, uniqueness). A
    // constraint's scope is its layer: an implementation constraint binds all
    // of tier 4 unless it narrows that scope with one `applies-to` edge per
    // Language it binds — those edges passed the out-edge matrix above
    // (implementation constraint → Language identity), the write funnel's
    // acceptance point.
    for n in writes {
        if n.node_type != "constraint" {
            continue;
        }
        let layer = layer_of(&n.layer);
        let mut own_universe = universe.clone();
        own_universe.remove(&(layer, n.node_type.clone(), n.name.clone()));
        eval_constraint(layer, &n.name, &n.properties, &own_universe)?;
    }

    Ok(())
}

/// The shared atomic write step: write a SET of node files, delete a SET of
/// node-file paths, and commit the whole mutation exactly once (SPEC §4.1
/// "renames / deletions are atomic write-throughs"). Snapshot the prior state
/// of every affected path, write the writes, remove the deletes, and on any
/// failure restore every path — never leave mismatched endpoint files.
/// [`write_through`] (the write-only primitive) passes an empty delete list;
/// the durable-mutation orchestrator ([`write_project_with`]) and the
/// session durable step (`session::durable::commit_pending`) pass one logical
/// mutation's writes and deletes — one call, one commit.
///
/// An already-absent delete path is success, not a failure (a retried write or
/// a partial earlier write), so the removal stays idempotent.
///
/// Returns whether a git commit landed (`Ok(false)` outside a repo, or when the
/// staged tree already matched HEAD).
pub(crate) fn write_set(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
) -> anyhow::Result<bool> {
    write_set_with(&FsWriteSink, apg_root, writes, deletes)
}

/// [`write_set`] over a caller-supplied [`WriteSink`].
pub(crate) fn write_set_with(
    sink: &dyn WriteSink,
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
) -> anyhow::Result<bool> {
    // Structural pre-check: no plans layer, valid names, no duplicate write
    // path, and a path may not be both written and deleted.
    let mut write_paths: Vec<PathBuf> = Vec::with_capacity(writes.len());
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for node in writes {
        let layer = Layer::ALL
            .iter()
            .find(|l| l.layer_dir() == node.layer)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("unknown layer `{}`", node.layer))?;
        if layer.storage() == StoragePolicy::TransientPlans {
            anyhow::bail!(
                "layer `plans` is transient (apg/.trans/plans/) — not a durable node-file layer"
            );
        }
        if !valid_name(&node.name) {
            anyhow::bail!(
                "node name `{}` is invalid — the name allowlist is [a-z0-9][a-z0-9-]* (refused, never sanitized)",
                node.name
            );
        }
        let path = apg_root
            .join(LAYERS_DIR)
            .join(layer.layer_dir())
            .join(&node.node_type)
            .join(format!("{}.json", node.name));
        if !seen.insert(path.clone()) {
            anyhow::bail!(
                "duplicate write: two entries target `{}` — one logical mutation touches each node file once",
                path.display()
            );
        }
        write_paths.push(path);
    }
    for d in deletes {
        if write_paths.contains(d) {
            anyhow::bail!(
                "a path cannot be both written and deleted in one mutation: {}",
                d.display()
            );
        }
    }

    // Serialize up front — a serialization failure is caught before any write.
    let serialized: Vec<String> = writes
        .iter()
        .map(serde_json::to_string_pretty)
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("serialize node file failed: {e}"))?;

    // Snapshot the prior state of every affected path (writes and deletes).
    let mut paths: Vec<PathBuf> = write_paths.clone();
    paths.extend(deletes.iter().cloned());
    let mut prior: Vec<Option<Vec<u8>>> = Vec::with_capacity(paths.len());
    for path in &paths {
        prior.push(sink.read_prior(path));
    }

    // Apply: write the writes, remove the deletes; restore everything on the
    // first failure.
    for (i, path) in write_paths.iter().enumerate() {
        if let Err(e) = sink.write_file(path, serialized[i].as_bytes()) {
            rollback(sink, &paths, &prior);
            return Err(e);
        }
    }
    for path in deletes {
        // Already gone: a retried write, or an earlier partial write removed
        // it. The prior snapshot recorded `None`, so rollback of this path
        // stays a no-op.
        if let Err(e) = sink.delete_file(path) {
            rollback(sink, &paths, &prior);
            return Err(e);
        }
    }

    // Commit once. Outside a git repo there is no commit; a commit failure
    // rolls back so a failed mutation never leaves mismatched files.
    let write_refs: Vec<&Path> = write_paths.iter().map(|p| p.as_path()).collect();
    let delete_refs: Vec<&Path> = deletes.iter().map(|p| p.as_path()).collect();
    match sink.commit(apg_root, &write_refs, &delete_refs) {
        // The durable write is now committed — the durability point of the
        // write-then-durable sequence (the projection apply already happened
        // first). The `Scan`-row refresh is the caller's
        // (`session::durable::commit_pending`).
        Ok(committed) => Ok(committed),
        Err(e) => {
            rollback(sink, &paths, &prior);
            Err(e)
        }
    }
}

/// A test-only failure-injection point on the durable mutation path, at the
/// write-then-durable boundaries. The validated change is applied to lbug
/// FIRST; the durable step (node-file serialisation + single commit) follows.
/// A test installs a one-shot hook to force a failure at exactly one boundary —
/// not a normal projection error path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MutationBoundary {
    /// BEFORE the durable step (after the lbug apply): a failure here leaves the
    /// change applied to lbug while the durable store keeps its prior state.
    BeforeCommit,
    /// BEFORE the projection apply (the first step): a failure here leaves the
    /// mutation in neither the durable store nor the projection.
    BeforeProject,
}

type MutationHook = (MutationBoundary, Box<dyn FnOnce() -> anyhow::Result<()>>);

thread_local! {
    static MUTATION_HOOK: std::cell::RefCell<Option<MutationHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a one-shot hook that fires at `point` on the next `write_project`
/// in THIS thread (tests run one per thread, so a hook never leaks across
/// tests). A returned `Err` stands in for a crash at the boundary. A
/// source-compatible wrapper forwarding the slot onto [`FsWriteSink`]'s
/// [`WriteSink::install_mutation_hook`] slot.
pub fn install_mutation_hook(
    point: MutationBoundary,
    hook: impl FnOnce() -> anyhow::Result<()> + 'static,
) {
    FsWriteSink.install_mutation_hook(point, Box::new(hook));
}

fn fire_mutation_hook(point: MutationBoundary) -> anyhow::Result<()> {
    let hook = MUTATION_HOOK.with(|cell| {
        let mut slot = cell.borrow_mut();
        match slot.as_ref() {
            Some((p, _)) if *p == point => slot.take().map(|(_, hook)| hook),
            _ => None,
        }
    });
    match hook {
        Some(hook) => hook(),
        None => Ok(()),
    }
}

/// The injectable projection apply `write_project_with` threads through: given
/// the exact FQN delete set (removed ∪ changed) and the source records, apply
/// them to `db.lbug` in one transaction.
pub type ProjectionApply<'a> = &'a dyn Fn(&BTreeSet<String>, &[Record]) -> anyhow::Result<()>;

/// The typed predecessor reviews a write's **authored** layers require — the
/// union, deduplicated, of each authored layer's
/// [`gate::predecessor_requirements`] slice, mapped through the one shared
/// table, never a restated one: the layers the mutation authors (the added,
/// updated or removed node's own layer; for an edge write both authored
/// endpoint layers), never a referencing file's edge-cleanup rewrite. So an
/// `apg edge` write whose halves sit in different layers satisfies both
/// endpoint layers, while a requirements-tier retirement that only strips
/// incident edge halves from a later-tier file does not demand that tier's
/// predecessor review. `global_touched` is the caller's
/// [`gate::global_delta_touched`] answer, so the git probe stays in the caller
/// and this map stays pure.
///
/// `pub(super)` so the sibling unit tests reach it as `super::write::…`.
pub(super) fn required_predecessors(
    authored_layers: &BTreeSet<Layer>,
    global_touched: bool,
) -> Vec<StampName> {
    let mut names: Vec<StampName> = Vec::new();
    for layer in authored_layers {
        for name in gate::predecessor_requirements(gate::Stage::LayerWrite(*layer), global_touched)
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// The write-path admission gates, shared by the durable-mutation orchestrator
/// and the session write path: every authored layer's predecessor review must
/// be current, then a stale worktree graph refuses the write (only when a
/// `db.lbug` exists). The predecessor set derives from the authored layers,
/// not from the written/deleted paths — a later-tier file rewritten only to
/// strip an incident edge half does not demand that tier's review. The write
/// path holds no project name, and the `LayerWrite` arms yield only tier names
/// — project-inert shas that open no `ArtifactDb` — so the empty project is
/// correct rather than a placeholder.
pub fn require_write_gates(
    apg_root: &Path,
    authored_layers: &BTreeSet<Layer>,
) -> anyhow::Result<()> {
    require_write_gates_with(&FsWriteSink, apg_root, authored_layers)
}

/// [`write_project`]'s durable-synchronous return — its only caller, not a
/// write-gate step: a `durable: true` read request the live session answers
/// only after every earlier pending write's durable step (node-file
/// serialisation and its commit) has completed, performing no write step. The
/// write gate ([`require_write_gates_with`]) consults the stale-graph refusal
/// on the content key with no session request.
fn durable_barrier(sink: &dyn WriteSink, apg_root: &Path) -> anyhow::Result<()> {
    let barrier = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
        caller: serde_json::Value::Null,
        durable: true,
    };
    for response in sink.request(apg_root, &barrier)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "durable barrier failed".to_string())
            );
        }
    }
    Ok(())
}

/// [`require_write_gates`] over a caller-supplied [`WriteSink`]: the sink
/// answers the global-delta probe, the predecessor-stamp gate and the
/// stale-graph refusal (`db_present`, then `refusal_message`), with no
/// session request.
pub fn require_write_gates_with(
    sink: &dyn WriteSink,
    apg_root: &Path,
    authored_layers: &BTreeSet<Layer>,
) -> anyhow::Result<()> {
    let required = required_predecessors(authored_layers, sink.global_delta_touched(apg_root)?);
    sink.require_predecessor(apg_root, &required)?;
    if sink.db_present(apg_root)
        && let Some(msg) = sink.refusal_message(apg_root)
    {
        anyhow::bail!("{msg}");
    }
    Ok(())
}

/// The durable-mutation orchestrator (SPEC §2.2/§4.1/§4.2): one logical
/// node/edge mutation — the full set of affected node files `writes` plus the
/// paths `deletes` to remove — for in-process fixture callers.
///
/// The membership guard ([`git::require_project_context`]), the write gates
/// ([`require_write_gates`]: predecessor review stamps, then refuse-on-stale
/// when a `db.lbug` exists) and the session `write` request — which validates
/// and applies the change to the session's held database handle and queues its
/// durable step (node-file serialisation and one git commit) — belong to
/// [`write_project_authored`] and the session server. This entry opens no
/// database handle and takes no lock.
///
/// This 3-arg fixture entry point delegates to [`write_project_authored`] with
/// the authored layers derived from its `writes` and `deletes` (a written
/// node's layer, a deleted path's layer when it parses), so existing callers
/// keep the same sequence and predecessor gate. It then requests the durable
/// barrier (a `durable: true` read request): the session commits every earlier
/// pending write — node-file serialisation and the single git commit — before
/// replying, so this entry stays durable-synchronous for in-process callers.
pub fn write_project(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
) -> anyhow::Result<()> {
    let mut authored_layers: BTreeSet<Layer> = BTreeSet::new();
    for write in writes {
        authored_layers.insert(layer_of(&write.layer));
    }
    for path in deletes {
        if let Some((layer, _, _)) = identity_from_path(apg_root, path) {
            authored_layers.insert(layer);
        }
    }
    write_project_authored(apg_root, writes, deletes, &authored_layers)?;
    durable_barrier(&FsWriteSink, apg_root)
}

/// The durable-mutation orchestrator for a mutation whose authored layers are
/// known: the same session-routed write as the `apg node`/`apg edge` commands,
/// but the predecessor gate derives from `authored_layers` (the layers the
/// mutation authors) rather than every written/deleted path's layer — so a
/// later-tier node file rewritten only to strip an incident edge half does not
/// demand that tier's predecessor review. [`write_project`]'s fixture path
/// delegates here with the layers derived from its writes and deletes.
///
/// Membership guard → write gates (predecessor stamps, then refuse-on-stale) →
/// the session `write` operation carrying `writes` and `deletes`. The session
/// validates and applies the change to its held handle and queues its durable
/// step (node-file serialisation and one commit); this client opens no write
/// handle and takes no lock.
pub fn write_project_authored(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
    authored_layers: &BTreeSet<Layer>,
) -> anyhow::Result<()> {
    write_project_authored_with(&FsWriteSink, apg_root, writes, deletes, authored_layers)
}

/// [`write_project_authored`] over a caller-supplied [`WriteSink`]: the sink
/// answers the membership guard, the write-gate probes and the session `write`
/// request, so the sequence stays pure over `MemWriteSink`.
pub fn write_project_authored_with(
    sink: &dyn WriteSink,
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
    authored_layers: &BTreeSet<Layer>,
) -> anyhow::Result<()> {
    // The membership guard precedes the session request, so a write from the
    // default branch refuses with the project-context wording even on a
    // checkout with no `db.lbug`.
    sink.require_project_context(apg_root)?;
    // Admit the write on the layers the change authors before sending the
    // session write request: a missing or superseded predecessor review stamp,
    // or a stale graph, refuses the mutation before anything is applied.
    require_write_gates_with(sink, apg_root, authored_layers)?;
    let request = crate::session::protocol::Request {
        operation: "write".to_string(),
        args: serde_json::json!({
            "writes": writes,
            "deletes": deletes,
        }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    for response in sink.request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "layer write failed".to_string())
            );
        }
    }
    Ok(())
}

/// [`write_project`]'s shared sequence with an injectable projection apply and
/// the caller's **held write handle**. [`Session::write_through`] passes both:
/// the closure applies the delta through the same handle, and every database
/// read the sequence needs — the `implemented-by` code universes and the final
/// `Scan`-row refresh — runs on that handle too, so the whole write-then-durable
/// sequence happens inside the one blocking-worktree-lock critical section
/// without opening a second `db.lbug`. `authored_layers` are the layers the
/// mutation authors; the predecessor gate derives from them, not from the
/// written/deleted files.
///
/// Order: membership guard → write gates (predecessor gate, then staleness
/// gate) → `BeforeProject` hook → the validated change applied to lbug first
/// ([`crate::session::durable::apply_write_with_pending`], with an empty
/// pending queue so the base is the on-disk node set; its projection apply
/// routes through the sink) → `BeforeCommit` hook → the durable step (the
/// node-file writes, deletes and one git commit through the sink) → the held
/// handle's `Scan`-row refresh. The mutation hooks fire `BeforeProject`
/// before the lbug apply and `BeforeCommit` before the durable step.
///
/// [`write_project_with_sink`] is the sink-routed core.
pub fn write_project_with(
    apg_root: &Path,
    writes: &[NodeFile],
    deletes: &[PathBuf],
    authored_layers: &BTreeSet<Layer>,
    db: &artifacts::ArtifactDb,
    project: ProjectionApply<'_>,
) -> anyhow::Result<()> {
    let pending = write_project_with_sink(&FsWriteSink, apg_root, authored_layers, |sink| {
        let project_over_sink = |delete_fqns: &BTreeSet<String>, records: &[Record]| {
            sink.apply_projection(delete_fqns, records, project)
        };
        crate::session::durable::apply_write_with_pending(
            apg_root,
            writes,
            deletes,
            &[],
            db,
            &project_over_sink,
            crate::git::state::canonical_allow_missing,
        )
    })?;

    // Capture the post-commit git state and reconcile the handle's `Scan` row
    // to it (warning on refresh failure — the durable write has landed).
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

/// The `WriteSink`-routed core of [`write_project_with`]: membership guard →
/// write gates → `MutationBoundary::BeforeProject` → the caller's validated
/// projection apply over the held handle → `MutationBoundary::BeforeCommit` →
/// the durable commit step (`write_set_with`: node-file serialisation,
/// writes/deletes and one git commit) — all through `sink`. `apply` receives
/// the sink so an in-memory test can record its projection apply there and
/// return the pending write to commit.
pub fn write_project_with_sink(
    sink: &dyn WriteSink,
    apg_root: &Path,
    authored_layers: &BTreeSet<Layer>,
    apply: impl FnOnce(&dyn WriteSink) -> anyhow::Result<crate::session::durable::PendingWrite>,
) -> anyhow::Result<crate::session::durable::PendingWrite> {
    // 1. Membership guard (writes only happen inside a project context).
    sink.require_project_context(apg_root)?;

    // 1b. Stage preconditions: predecessor review stamps, then refuse-on-stale
    //     when a DB exists — before any projection row, node file or commit.
    require_write_gates_with(sink, apg_root, authored_layers)?;

    // Test-only injection at the BEFORE-PROJECT boundary: not yet applied to
    // lbug nor durable, so a failure leaves the prior complete state.
    sink.fire_mutation_hook(MutationBoundary::BeforeProject)?;

    // 3. Validate the complete change and apply it to the held lbug handle
    //    FIRST (the caller's `apply`). Nothing is durable yet: no node file,
    //    no commit.
    let pending = apply(sink)?;

    // Test-only injection at the BEFORE-COMMIT boundary: the change is queryable
    // in lbug, while the node files and their one commit have not landed.
    sink.fire_mutation_hook(MutationBoundary::BeforeCommit)?;

    // 4. Durable step through the sink: serialise the changed node files, delete
    //    the removed ones and make the one git commit (rolling back on failure;
    //    the applied projection stays authoritative until the next scan).
    write_set_with(sink, &pending.apg_root, &pending.writes, &pending.deletes)?;
    Ok(pending)
}

/// The projection-only seam a caller applies a partial delta through.
///
/// Callers supply `records` — a **partial** record set: the changed identities'
/// node+out-edge records (via
/// [`records_for_nodes`](crate::layers::tree::records_for_nodes)), extended with
/// the incident in-edge records read from the held database — and `delete_fqns`
/// — exactly the identities **THIS** mutation touched. It applies that delta
/// through the caller-supplied projection closure — with NO atomic node-file
/// write, NO git commit, and NO staleness re-check (the write-through
/// orchestration has already validated and applied).
///
/// It performs NO file I/O of its own: it never reads `.trans`
/// (the [`append_transient_records`] append it used to do is no longer called
/// here), never probes `db.lbug`, never reads `apg/.trans/graph.jsonl`, and
/// never re-reads `apg/layers/**`. Validation over the full base and the record
/// build are the caller's: the caller validates with [`validate_change_over`]
/// and builds the records with
/// [`records_for_nodes`](crate::layers::tree::records_for_nodes).
///
/// The caller owns the code-identity source and the projection closure:
/// [`write_project_with`] passes the worktree database's code universe and the
/// handle its critical section already holds. It is the general partial-delta
/// projection seam, not authoring-mutation-specific.
///
/// `delete_fqns` carries the write's exact delete set: every written FQN
/// (removed ∪ changed — a DETACH drops its vanished incident edges) plus every
/// deleted FQN, never a whole layer-dir prefix.
pub fn project_only(
    delete_fqns: &BTreeSet<String>,
    records: &[Record],
    project: ProjectionApply<'_>,
) -> anyhow::Result<()> {
    FsWriteSink.apply_projection(delete_fqns, records, project)
}

/// The shared **plan-store-plus-tier-mirror** transient reader: appends the
/// worktree's transient record set to `records` — the plan store
/// (`.trans/plans/*.jsonl`) plus the five feedback tier mirrors
/// (`.trans/<tier>/*.jsonl`) — via the public enumerators
/// [`specs::plan_files`](crate::specs::plan_files) /
/// [`specs::trans_mirror_files`](crate::specs::trans_mirror_files).
///
/// It reads at most the file paths those enumerators return, and those
/// enumerate only **existing** files: an absent `.trans` is a benign no-op (an
/// empty append), while a present-but-malformed file is a **loud** error via
/// [`specs::read_jsonl`](crate::specs::read_jsonl) (never a silent skip). Every
/// file's records are collected before it returns, so a caller that re-ingests
/// only after this returns `Ok` gets all-or-nothing (nothing applied on any
/// malformed file).
///
/// One caller: [`crate::session::durable::apply_write`]'s projection assembly
/// (it re-merges the transient set so a changed-FQN DETACH cannot drop a
/// `Feedback -[:Reviews]-> <node>` pairing). It runs inside the write's blocking
/// critical section and never seeds a standalone session.
pub(crate) fn append_transient_records(
    apg_root: &Path,
    records: &mut Vec<Record>,
) -> anyhow::Result<()> {
    for path in crate::specs::plan_files(apg_root)
        .into_iter()
        .chain(crate::specs::trans_mirror_files(apg_root))
    {
        records.extend(crate::specs::read_jsonl(&path)?);
    }
    Ok(())
}
