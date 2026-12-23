//! The worktree identity a stamp's relevant set is resolved against.
//!
//! [`ContentSource`] is the injectable content seam the stamp identity computes
//! over: tracked paths, HEAD entries, working-tree bytes and the node-entry
//! parse a durable node file folds through.
//!
//! [`WorktreeContent`] is the scan's one status collection paired with the
//! repository it was captured from: the collection supplies the index paths,
//! the status-entry paths (untracked working-tree files included) and the
//! working-tree bytes the capture already read, and the repository supplies
//! the HEAD tree entries. Both are borrowed, so nothing here opens a repository,
//! walks status a second time, or reads a scanned file; the one set of files read
//! is the transient plan store's content files, through
//! [`WorktreeContent::plan_store_bytes`].
//!
//! [`MemoryContentSource`] is the in-memory implementation the pure
//! content-source matrices run over: working-tree bytes and HEAD entries in
//! path-keyed maps, with no filesystem, repository or process.

use std::collections::BTreeMap;
use std::path::Path;

use crate::git::state::StatusCollection;
use crate::layers::{LAYERS_DIR, Layer, NodeFile};
use crate::specs::LAYOUT;

use super::relevant_set::node_content_bytes;
use super::sha::ResolvedEntry;

/// The injectable content seam a stamp's relevant set and content sha compute
/// over: the worktree's tracked and status-side path sets, the HEAD-tree entry
/// for a path, the working-tree bytes for a path, and the node-entry parse a
/// durable node file folds through.
///
/// [`WorktreeContent`] is the git-backed implementation; [`MemoryContentSource`]
/// is the in-memory one that runs the pure content-source matrices with no
/// filesystem, repository or process. The trait is object-safe, so a caller may
/// hold `&dyn ContentSource`.
pub trait ContentSource {
    /// The worktree's **tracked** content path set: the status collection's
    /// index paths unioned with the HEAD tree's leaf paths, sorted and
    /// deduplicated, with the excluded trees
    /// ([`crate::git::state::is_backlog_path`]) dropped. Untracked
    /// working-tree files are excluded — they are in neither the index nor the
    /// HEAD tree. The HEAD half keeps a staged deletion, which leaves the index
    /// but still lives in the HEAD tree.
    fn tracked_paths(&self) -> Vec<String>;

    /// The **status-side** content path set
    /// [`crate::artifacts::stamp::relevant_set::relevant_paths`] selects from —
    /// the status-side counterpart of [`Self::tracked_paths`]: on the git
    /// source the status collection's index paths unioned with its status-entry
    /// paths (untracked working-tree files included, so an untracked
    /// `apg/layers/<layer>/<type>/<name>.json` node file is selected); on the
    /// in-memory source, its work ∪ head paths. Sorted and deduplicated, with
    /// the excluded trees ([`crate::git::state::is_backlog_path`]) dropped.
    ///
    /// Defaults to [`Self::tracked_paths`] so a source that has not split the
    /// two sets compiles unchanged and keeps its previous behaviour.
    fn status_paths(&self) -> Vec<String> {
        self.tracked_paths()
    }

    /// The HEAD-tree entry for the repo-relative `path`: its filemode and its
    /// blob oid as lowercase hex, or `Ok(None)` when nothing is committed at
    /// `path`. An unsupported (not repo-relative) path is a named `Err` naming
    /// it; an unreadable repository panics rather than folding into "not
    /// committed".
    fn head_entry(&self, path: &str) -> anyhow::Result<Option<(u32, String)>>;

    /// The working-tree bytes of `path`, paired with [`Self::head_entry`], or
    /// `Ok(None)` when the path is absent (a deletion or a never-committed
    /// path); `Some(vec![])` is a legitimately empty file, never a deletion. An
    /// unsupported path is a named `Err`; an unreadable repository panics.
    fn working_tree_bytes(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>>;

    /// The structured content entry for a durable node file at `path`, or
    /// `None` when `path` is not a real durable node file.
    ///
    /// `path` must be a repo-relative `apg/layers/<layer dir>/<declared node type>/<name>.json`
    /// with a durable layer and a node type that layer declares; its
    /// working-tree bytes (read through [`Self::working_tree_bytes`]) must parse
    /// as a [`NodeFile`] whose `layer`/`type`/`name` identity matches the path
    /// segments. The yielded entry folds [`node_content_bytes`], so a later
    /// tier's in-edge half written into the node does not move its bytes; every
    /// wrong shape, undeclared type, absent/unparsable content or identity
    /// mismatch yields `None`.
    fn node_entry(&self, path: &str) -> Option<ResolvedEntry> {
        let rest = path.strip_prefix(&format!("{LAYOUT}/{LAYERS_DIR}/"))?;
        let mut segments = rest.split('/');
        let (layer_dir, node_type, file) = match (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) {
            (Some(layer_dir), Some(node_type), Some(file), None) => (layer_dir, node_type, file),
            _ => return None,
        };
        let name = file.strip_suffix(".json")?;
        if name.is_empty() {
            return None;
        }
        let layer = Layer::ALL
            .iter()
            .copied()
            .find(|layer| *layer != Layer::Plans && layer.layer_dir() == layer_dir)?;
        if !layer.node_types().contains(&node_type) {
            return None;
        }
        let bytes = self.working_tree_bytes(path).ok()??;
        let text = std::str::from_utf8(&bytes).ok()?;
        let node: NodeFile = serde_json::from_str(text).ok()?;
        if node.layer != layer_dir || node.node_type != node_type || node.name != name {
            return None;
        }
        Some(ResolvedEntry {
            path: path.to_owned(),
            bytes: node_content_bytes(&node),
        })
    }
}

/// In-memory [`ContentSource`]: working-tree bytes and HEAD entries live in two
/// path-keyed maps.
///
/// `work` holds the working-tree file set (a path absent from it has no
/// working-tree file; an empty byte slice is an empty file), `head` holds the
/// committed entries (a path absent from it is uncommitted). Both path sets —
/// [`Self::tracked_paths`] and the status-side [`Self::status_paths`] — are
/// the same work ∪ head union of both key sets folded through
/// [`merge_tracked_paths`]: the in-memory source has no index/untracked split,
/// so the excluded trees are dropped and the order is the worktree one for
/// both. Every call is pure in-memory: no filesystem, repository or process.
#[derive(Default)]
pub struct MemoryContentSource {
    work: BTreeMap<String, Vec<u8>>,
    head: BTreeMap<String, (u32, String)>,
}

impl MemoryContentSource {
    /// Build a source from `work` — `(path, working-tree bytes)` pairs — and
    /// `head` — `(path, filemode, blob oid)` triples.
    pub fn new(work: &[(&str, &[u8])], head: &[(&str, u32, &str)]) -> Self {
        Self {
            work: work
                .iter()
                .map(|(path, bytes)| ((*path).to_string(), bytes.to_vec()))
                .collect(),
            head: head
                .iter()
                .map(|(path, mode, oid)| ((*path).to_string(), (*mode, (*oid).to_string())))
                .collect(),
        }
    }
}

impl ContentSource for MemoryContentSource {
    fn tracked_paths(&self) -> Vec<String> {
        let work: Vec<String> = self.work.keys().cloned().collect();
        let head: Vec<String> = self.head.keys().cloned().collect();
        merge_tracked_paths(&work, &head)
    }

    /// The status-side content path set on the in-memory source: the same
    /// work ∪ head union as [`Self::tracked_paths`] through
    /// [`merge_tracked_paths`] — the two maps are the whole in-memory content
    /// model, so both path sets coincide.
    fn status_paths(&self) -> Vec<String> {
        self.tracked_paths()
    }

    fn head_entry(&self, path: &str) -> anyhow::Result<Option<(u32, String)>> {
        if !super::relevant_set::is_repo_relative_path(path) {
            anyhow::bail!("stamp: HEAD tree entry for `{path}` is not a repo-relative path");
        }
        Ok(self.head.get(path).cloned())
    }

    fn working_tree_bytes(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        if !super::relevant_set::is_repo_relative_path(path) {
            anyhow::bail!("stamp: working tree bytes for `{path}` is not a repo-relative path");
        }
        Ok(self.work.get(path).cloned())
    }
}

/// The sorted, deduplicated union of the two path halves a caller hands it —
/// the status-side path set and the HEAD tree's leaf paths — with every
/// excluded path dropped.
///
/// The helper owns only the filter, sort and deduplication; which paths form
/// either half is the caller's. [`status_content_paths`] hands the status-side
/// set (the git index's paths unioned with the status entries' paths) with no
/// HEAD half, and the tracked set pairs the index paths with the HEAD tree's
/// leaves: [`StatusCollection::index`] enumerates the whole git index — every
/// tracked and staged path — but a **staged deletion** is removed from the
/// index while still living in the HEAD tree, so that path is missing from the
/// index alone; the union with the HEAD tree's leaves is what keeps it in the
/// tracked set.
///
/// Every path [`crate::git::state::is_backlog_path`] rejects is dropped, so
/// `apg/backlog/**` and `apg/logs/**` never enter the set — the one inert-path
/// predicate, reused rather than restated. Pure: reads the two slices and
/// nothing else, no repository and no filesystem.
pub fn merge_tracked_paths(status_paths: &[String], head_paths: &[String]) -> Vec<String> {
    let mut paths: Vec<String> = status_paths
        .iter()
        .chain(head_paths)
        .filter(|path| !crate::git::state::is_backlog_path(path))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The status-side content path set of one status collection: the sorted,
/// deduplicated union of the git index's paths and the status entries' paths,
/// with the excluded trees ([`crate::git::state::is_backlog_path`]) dropped.
///
/// An **untracked working-tree file** is in neither the index nor the HEAD tree
/// and arrives through the status entries' paths — an untracked
/// `apg/layers/<layer>/<type>/<name>.json` node file stays in the set. The
/// paths are passed through [`merge_tracked_paths`] as its status half with no
/// HEAD half, so filtering, sorting and deduplication stay there, never
/// restated here. Pure: reads the collection and nothing else, no repository
/// and no filesystem.
pub fn status_content_paths(status: &StatusCollection) -> Vec<String> {
    let status_paths: Vec<String> = status
        .index
        .iter()
        .map(|entry| entry.path.clone())
        .chain(status.entries.iter().map(|entry| entry.path.clone()))
        .collect();
    merge_tracked_paths(&status_paths, &[])
}

/// True for the libgit2 errors that mean "no such object here" — the absent
/// half of a lookup, never a repository failure.
fn is_absent(e: &git2::Error) -> bool {
    matches!(
        e.code(),
        git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
    )
}

/// The one worktree snapshot a relevant set is resolved from.
///
/// The pair is the whole input: `status` is the scan's single status capture
/// (its index enumerates the tracked paths the tracked set folds, its entries
/// add the status-side paths — untracked working-tree files included — and
/// carry the working-tree bytes read for each path), and `repo` is the same
/// checkout's handle, the source of the HEAD-tree entries a content identity
/// compares against. Fields are public — callers build the value by struct
/// literal.
pub struct WorktreeContent<'a> {
    /// The checkout's libgit2 handle, read for HEAD-tree entries.
    pub repo: &'a git2::Repository,
    /// The scan's one status collection: index paths, status-entry paths and
    /// working-tree bytes.
    pub status: &'a StatusCollection,
}

impl ContentSource for WorktreeContent<'_> {
    /// The worktree's **tracked** content path set: the status collection's
    /// index paths unioned with the HEAD tree's leaf paths, folded through
    /// [`merge_tracked_paths`]. Untracked working-tree files are excluded —
    /// they are in neither the index nor the HEAD tree; [`Self::status_paths`]
    /// is the status-side counterpart that carries them.
    ///
    /// The status half is the scan's own collection (no second index or status
    /// read): the index enumerates every tracked and staged path. The HEAD half
    /// is one pre-order `git2::Tree::walk` of the HEAD commit's tree,
    /// collecting every leaf — blobs, symlinks and gitlinks alike, since a
    /// gitlink is a tracked entry and its work-absent bytes come from
    /// [`Self::working_tree_bytes`]'s `None`. A staged deletion leaves the
    /// index while still living in the HEAD tree, so the union keeps it.
    ///
    /// An unborn or absent HEAD commits nothing, so it contributes no HEAD paths
    /// and the index paths are returned — the tracked set before a first commit
    /// exists. Any other failure — an unreadable HEAD, commit, tree or walk —
    /// panics with a named message rather than silently under-counting, exactly
    /// as [`Self::head_entry`] does: a short set would let a broken checkout
    /// share another worktree's stamp.
    ///
    /// Filtering, sorting and deduplication are [`merge_tracked_paths`]'s, never
    /// restated here.
    fn tracked_paths(&self) -> Vec<String> {
        let index_paths: Vec<String> = self
            .status
            .index
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let head_paths = match self.repo.head() {
            Ok(head) => match head.peel_to_commit() {
                Ok(commit) => {
                    let tree = commit
                        .tree()
                        .unwrap_or_else(|e| panic!("stamp: HEAD commit tree unreadable: {e}"));
                    let mut paths: Vec<String> = Vec::new();
                    tree.walk(git2::TreeWalkMode::PreOrder, |root, entry| {
                        if entry.kind() != Some(git2::ObjectType::Tree) {
                            let name = entry.name().unwrap_or_default();
                            paths.push(format!("{root}{name}"));
                        }
                        0
                    })
                    .unwrap_or_else(|e| panic!("stamp: HEAD tree walk unreadable: {e}"));
                    paths
                }
                Err(e) if is_absent(&e) => Vec::new(),
                Err(e) => panic!("stamp: HEAD commit unreadable: {e}"),
            },
            Err(e) if is_absent(&e) => Vec::new(),
            Err(e) => panic!("stamp: HEAD unreadable: {e}"),
        };
        merge_tracked_paths(&index_paths, &head_paths)
    }

    /// The worktree's **status-side** content path set: the status
    /// collection's index paths unioned with its status-entry paths —
    /// untracked working-tree files included — through
    /// [`status_content_paths`]. So an untracked
    /// `apg/layers/<layer>/<type>/<name>.json` node file stays selectable by
    /// `relevant_paths`, while the tracked set folded by an implementation sha
    /// excludes it.
    fn status_paths(&self) -> Vec<String> {
        status_content_paths(self.status)
    }

    /// The HEAD-tree entry for the repo-relative `path`: its filemode and its
    /// blob oid as lowercase hex, read from the HEAD commit's tree.
    ///
    /// `Ok(None)` when nothing is committed at `path` — the tree holds no such
    /// entry, HEAD is unborn or missing, or HEAD does not peel to a commit:
    /// every one of those means the same thing to a content identity, so none
    /// of them is an error. An absolute or otherwise unsupported path (not a
    /// repo-relative path) is refused with a named `Err` naming it, and a
    /// repository that cannot be read at all (a broken object store) panics
    /// rather than folding into "not committed" — a silently absent entry would
    /// let a broken checkout share another worktree's stamp.
    ///
    /// Reads only the HEAD tree: never `self.status`, never the working tree,
    /// never a second repository handle.
    fn head_entry(&self, path: &str) -> anyhow::Result<Option<(u32, String)>> {
        if !super::relevant_set::is_repo_relative_path(path) {
            anyhow::bail!("stamp: HEAD tree entry for `{path}` is not a repo-relative path");
        }
        let head = match self.repo.head() {
            Ok(head) => head,
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => panic!("stamp: HEAD unreadable: {e}"),
        };
        // A HEAD that does not peel to a commit has no tree to look the path up
        // in — an unborn branch's reference or a detached non-commit. That is
        // an absence only when the target object exists: a target the store
        // cannot produce is a read failure, never "nothing committed".
        let commit = match head.peel_to_commit() {
            Ok(commit) => commit,
            Err(e) => {
                let not_a_commit = head
                    .resolve()
                    .ok()
                    .and_then(|resolved| resolved.target())
                    .and_then(|oid| self.repo.find_object(oid, None).ok())
                    .is_some_and(|object| object.kind() != Some(git2::ObjectType::Commit));
                if not_a_commit {
                    return Ok(None);
                }
                panic!("stamp: HEAD commit unreadable: {e}");
            }
        };
        let tree = match commit.tree() {
            Ok(tree) => tree,
            Err(e) => panic!("stamp: HEAD commit tree unreadable: {e}"),
        };
        match tree.get_path(Path::new(path)) {
            Ok(entry) => Ok(Some((entry.filemode() as u32, entry.id().to_string()))),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) if e.code() == git2::ErrorCode::InvalidSpec => {
                anyhow::bail!("stamp: HEAD tree entry for `{path}` is unsupported: {e}")
            }
            Err(e) => panic!("stamp: HEAD tree entry for `{path}` unreadable: {e}"),
        }
    }

    /// The working-tree bytes of `path` — one half of a stamp's content
    /// identity, paired with [`Self::head_entry`].
    ///
    /// The scan's one status capture is the source. A path the capture recorded
    /// carries the bytes it already read for it, so an uncommitted edit yields
    /// the edited bytes and no file is read a second time. An unchanged tracked
    /// path has no status entry at all — the capture records changed paths only
    /// — so its working-tree content is its HEAD blob, read through the tree's
    /// own oid. A recorded path with no content is gone from the working tree
    /// (a deletion), and a path that is neither changed nor committed is absent;
    /// both are `None`. So `Some(vec![])` is a legitimately empty file, never a
    /// deletion, and a deletion is a HEAD entry with `None` bytes.
    ///
    /// Absence is `Ok(None)`; an unsupported path is a named `Err` and an
    /// unreadable repository panics with a named message rather than folding
    /// into "absent", exactly as [`Self::head_entry`] does.
    fn working_tree_bytes(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        if let Some(entry) = self.status.entries.iter().find(|entry| entry.path == path) {
            return Ok(entry.content.clone());
        }
        let Some((mode, oid)) = self.head_entry(path)? else {
            return Ok(None);
        };
        // A gitlink (a nested repository) holds no file content of its own.
        // `filemode()` reports the raw mode, not the enum's discriminant.
        if mode == u32::from(git2::FileMode::Commit) {
            return Ok(None);
        }
        let oid = git2::Oid::from_str(&oid)
            .unwrap_or_else(|e| panic!("stamp: HEAD tree entry oid for `{path}` unreadable: {e}"));
        let blob = self
            .repo
            .find_blob(oid)
            .unwrap_or_else(|e| panic!("stamp: HEAD blob for `{path}` unreadable: {e}"));
        Ok(Some(blob.content().to_vec()))
    }
}

impl WorktreeContent<'_> {
    /// The raw bytes of `project`'s transient plan store — the content files of
    /// [`crate::specs::plan_store_dir`] under `apg_root`, read through
    /// [`crate::specs::plan_files`] in projection order: every
    /// `phase-<n>.jsonl`, then every `tasks-<n>.jsonl`, then `planned.jsonl`,
    /// concatenated verbatim.
    ///
    /// `progress.jsonl` is excluded: a task's status is runtime progress, never
    /// plan content, so a status-only flip must move no plan name's content
    /// identity. What remains is the plan's definitions alone, which is exactly
    /// what [`crate::artifacts::stamp::relevant_set::parse_plan_records`] parses.
    ///
    /// An associated function, not a method: it reads the paths it is handed, not
    /// anything about this checkout. `project` is inert — a worktree holds exactly
    /// one plan, so the store directory is per-worktree — and is kept for the
    /// caller's identity to stay visible at the call site. The bytes come back
    /// unparsed: reading the store is this function's whole job; decoding it into
    /// records belongs to the resolver.
    ///
    /// `None` when the store directory is absent. Any other read failure —
    /// permissions, an I/O error, a path that is not a directory — panics with a
    /// named message rather than folding into "no store", exactly as
    /// [`Self::head_entry`] does: reporting a broken read as an absent store would
    /// let a plan name stamp against nothing.
    pub fn plan_store_bytes(apg_root: &Path, _project: &str) -> Option<Vec<u8>> {
        let dir = crate::specs::plan_store_dir(apg_root);
        match std::fs::metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => panic!("stamp: plan store `{}` is not a directory", dir.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("stamp: plan store `{}` unreadable: {e}", dir.display()),
        }
        let mut bytes = Vec::new();
        for path in crate::specs::plan_files(apg_root) {
            if path
                .file_name()
                .is_some_and(|name| name == "progress.jsonl")
            {
                continue;
            }
            match std::fs::read(&path) {
                Ok(file) => bytes.extend_from_slice(&file),
                Err(e) => panic!(
                    "stamp: plan store file `{}` unreadable: {e}",
                    path.display()
                ),
            }
        }
        Some(bytes)
    }
}
