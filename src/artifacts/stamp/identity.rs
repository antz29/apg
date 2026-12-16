//! The worktree identity a stamp's relevant set is resolved against.
//!
//! [`WorktreeContent`] is the scan's one status collection paired with the
//! repository it was captured from: the collection supplies the index paths and
//! the working-tree bytes the capture already read, and the repository supplies
//! the HEAD tree entries. Both are borrowed, so nothing here opens a repository,
//! walks status a second time, or reads a scanned file; the one set of files read
//! is the transient plan store's content files, through
//! [`WorktreeContent::plan_store_bytes`].

use std::path::Path;

use crate::git::state::StatusCollection;

/// The worktree's complete tracked path set: the sorted, deduplicated union of
/// the git index's paths and the HEAD tree's leaf paths.
///
/// Either list alone under-counts. [`StatusCollection::index`] enumerates the
/// whole git index — every tracked and staged path — but a **staged deletion**
/// is removed from the index while still living in the HEAD tree, so that path
/// is missing from the index alone; the union with the HEAD tree's leaves is
/// what keeps it in the set.
///
/// Every path [`crate::git::state::is_backlog_path`] rejects is dropped, so
/// `apg/backlog/**` and `apg/logs/**` never enter the set — the one inert-path
/// predicate, reused rather than restated. Pure: reads the two slices and
/// nothing else, no repository and no filesystem.
pub fn merge_tracked_paths(index_paths: &[String], head_paths: &[String]) -> Vec<String> {
    let mut paths: Vec<String> = index_paths
        .iter()
        .chain(head_paths)
        .filter(|path| !crate::git::state::is_backlog_path(path))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    paths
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
/// (its index enumerates the tracked paths and each status entry carries the
/// working-tree bytes read for it), and `repo` is the same checkout's handle,
/// the source of the HEAD-tree entries a content identity compares against.
/// Fields are public — callers build the value by struct literal.
pub struct WorktreeContent<'a> {
    /// The checkout's libgit2 handle, read for HEAD-tree entries.
    pub repo: &'a git2::Repository,
    /// The scan's one status collection: index paths and working-tree bytes.
    pub status: &'a StatusCollection,
}

impl WorktreeContent<'_> {
    /// The worktree's complete tracked path set: the index's paths unioned with
    /// the HEAD tree's leaf paths, folded through [`merge_tracked_paths`].
    ///
    /// The index half is the status collection's own index (no second index
    /// read). The HEAD half is one pre-order `git2::Tree::walk` of the HEAD
    /// commit's tree, collecting every leaf — blobs, symlinks and gitlinks
    /// alike, since a gitlink is a tracked entry and its work-absent bytes come
    /// from [`Self::working_tree_bytes`]'s `None`.
    ///
    /// An unborn or absent HEAD commits nothing, so it contributes no HEAD paths
    /// and the index-side set is returned — the index is the whole tracked set
    /// before a first commit exists. Any other failure — an unreadable HEAD,
    /// commit, tree or walk —
    /// panics with a named message rather than silently under-counting, exactly
    /// as [`Self::head_entry`] does: a short set would let a broken checkout
    /// share another worktree's stamp.
    ///
    /// Filtering, sorting and deduplication are [`merge_tracked_paths`]'s, never
    /// restated here.
    pub fn tracked_paths(&self) -> Vec<String> {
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
    pub fn head_entry(&self, path: &str) -> anyhow::Result<Option<(u32, String)>> {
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
    pub fn working_tree_bytes(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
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
