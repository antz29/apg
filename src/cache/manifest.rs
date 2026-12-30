//! The snapshot file-map builder: a `path -> git blob OID` manifest of a
//! checkout's working tree (`Manifest`, built by `Manifest::build` or
//! `Manifest::from_status`), plus the content-identity helpers the fact store
//! compares scans with (`blob_oid_of_bytes`, `blob_oid_of_file`, `walk_files`,
//! `digest_str`). Re-exported by [`crate::cache`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::git::StatusCollection;

/// A `path -> git blob OID` manifest of a checkout's working tree. Paths are
/// **checkout-relative** with `/` separators so the manifest is portable across
/// worktrees of the same repository (cross-worktree fact sharing).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The (canonical) absolute scan root the manifest was built from — the
    /// base a reading worktree re-bases stored relative paths onto.
    #[serde(default)]
    pub root: String,
    pub entries: BTreeMap<String, String>,
}

/// The git blob OID of a byte slice — git's own content hash
/// (`Oid::hash_object(ObjectType::Blob, …)`), so a manifest OID is exactly the
/// OID git would assign the same bytes.
pub fn blob_oid_of_bytes(bytes: &[u8]) -> String {
    git2::Oid::hash_object(git2::ObjectType::Blob, bytes)
        .map(|o| o.to_string())
        .unwrap_or_default()
}

/// The git blob OID of a file's current bytes, or `None` when it cannot be
/// read (missing, a directory, an unreadable symlink target).
pub fn blob_oid_of_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(blob_oid_of_bytes(&bytes))
}

/// The resolved git tree both manifest builders assemble entries against: the
/// checkout's canonical workdir, the scan root's workdir-relative prefix, and
/// the repo handle the gitlink walk needs. Sharing it is what keeps the
/// standalone [`Manifest::build`] and the collection-fed
/// [`Manifest::from_status`] from drifting on path rebasing and per-entry
/// resolution.
struct GitTree<'a> {
    repo: &'a git2::Repository,
    base: &'a Path,
    workdir: PathBuf,
    base_rel: PathBuf,
}

impl<'a> GitTree<'a> {
    /// Resolves the tree identity, or `None` when the checkout has no workdir or
    /// the scan root lies outside it (the caller then walks the tree).
    fn resolve(repo: &'a git2::Repository, base: &'a Path) -> Option<GitTree<'a>> {
        let workdir = repo.workdir()?;
        let workdir = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        let base_rel = base.strip_prefix(&workdir).ok()?.to_path_buf();
        Some(GitTree {
            repo,
            base,
            workdir,
            base_rel,
        })
    }

    /// Re-bases a workdir-relative path onto the scan root (dropping any path
    /// outside it) and applies the same exclusions the tree walk applies: a
    /// `SKIP_DIRS` directory component and a linked worktree's `.git` file never
    /// enter.
    fn scan_rel(&self, path: &str) -> Option<String> {
        let rel = Path::new(path).strip_prefix(&self.base_rel).ok()?;
        let text = rel.to_string_lossy().replace('\\', "/");
        let mut parts = text.split('/');
        let name = parts.next_back()?;
        if name.is_empty() || name == ".git" || parts.any(|c| SKIP_DIRS.contains(&c)) {
            return None;
        }
        Some(text)
    }

    /// One stage-0 index row's manifest contribution: a regular tracked entry is
    /// its index blob oid, a symlink is its target's content hash (the old
    /// whole-tree value), and a gitlink (submodule) is the walk of the submodule
    /// directory rather than its commit-pointer path.
    fn insert_index(
        &self,
        entries: &mut BTreeMap<String, String>,
        path: &str,
        mode: u32,
        oid: &str,
    ) {
        if mode == u32::from(git2::FileMode::Commit) {
            if self.scan_rel(path).is_some() {
                walk_files(
                    self.base,
                    &self.workdir.join(path),
                    Some(self.repo),
                    entries,
                );
            }
            return;
        }
        let Some(rel) = self.scan_rel(path) else {
            return;
        };
        if mode == u32::from(git2::FileMode::Link) {
            if let Some(oid) = blob_oid_of_file(&self.workdir.join(path)) {
                entries.insert(rel, oid);
            }
        } else {
            entries.insert(rel, oid.to_string());
        }
    }
}

/// One reported working-tree path's manifest contribution: the current bytes'
/// blob oid, or a removal when the path no longer has a readable file (a
/// deletion). Both builders resolve every status entry through this, so a
/// deletion drops the entry while an addition or edit carries the worktree
/// content identity identically.
fn apply_worktree_entry(entries: &mut BTreeMap<String, String>, rel: String, bytes: Option<&[u8]>) {
    match bytes {
        Some(bytes) => {
            entries.insert(rel, blob_oid_of_bytes(bytes));
        }
        None => {
            entries.remove(&rel);
        }
    }
}

/// Directories never walked when building a manifest: git's own store, linked
/// worktrees, and the build/dependency trees the scanner excludes. The
/// gitignore check additionally drops `apg/.trans/` and any other ignored
/// content.
const SKIP_DIRS: &[&str] = &[".git", ".worktrees", "target", "node_modules"];

impl Manifest {
    /// Builds the manifest for the scan root `root` (the scanned directory, an
    /// absolute path). In a git checkout the identity is read, not walked: each
    /// tracked stage-0 index entry contributes its index blob OID — except a
    /// symlink, whose old whole-tree value was its target's content hash, and a
    /// gitlink (submodule), whose old whole-tree value was the walk of the
    /// submodule directory's files, both reproduced here — and only the paths
    /// `statuses()` reports (modified, staged, untracked) are re-hashed from
    /// their working-tree bytes — a deleted path simply does not appear.
    /// Every workdir-relative path is re-based onto the canonical scan root
    /// (dropping paths outside it) with the same `/`-separated, scan-root-
    /// relative keys the walk produced, so a reading worktree keeps seeing
    /// them. Outside a repository — or when git cannot
    /// read the index/status — the whole tree is walked and hashed via
    /// [`walk_files`], so the manifest is never silently empty. The root itself
    /// is recorded (`root`) so a reading worktree can re-base stored paths.
    /// Gitignored content (the scan's own `apg/.trans/` outputs, `.worktrees/`)
    /// never enters — the manifest is a content identity of the *scanned* tree,
    /// so a scan's own writes cannot invalidate it.
    ///
    /// This is the standalone reference: it captures the index and status walk
    /// itself. [`Manifest::from_status`] assembles identical entries from an
    /// already-captured [`StatusCollection`], sharing every per-entry rule.
    pub fn build(root: &Path) -> Manifest {
        let base = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let repo = git2::Repository::discover(&base).ok();
        let mut entries = BTreeMap::new();
        let mut from_repo = false;
        if let Some(tree) = repo.as_ref().and_then(|repo| GitTree::resolve(repo, &base))
            && let Ok(index) = tree.repo.index()
        {
            for entry in index.iter() {
                // Only stage-0 entries are tracked.
                if entry.flags & 0x3000 != 0 {
                    continue;
                }
                tree.insert_index(
                    &mut entries,
                    &String::from_utf8_lossy(&entry.path),
                    entry.mode,
                    &entry.id.to_string(),
                );
            }
            let mut opts = git2::StatusOptions::new();
            opts.include_untracked(true)
                .recurse_untracked_dirs(true)
                .include_ignored(false);
            if let Ok(statuses) = tree.repo.statuses(Some(&mut opts)) {
                for entry in statuses.iter() {
                    let Some(path) = entry.path() else {
                        continue;
                    };
                    let Some(rel) = tree.scan_rel(path) else {
                        continue;
                    };
                    // A reported path with no readable working-tree file is a
                    // deletion: it simply does not appear.
                    let bytes = std::fs::read(tree.workdir.join(path)).ok();
                    apply_worktree_entry(&mut entries, rel, bytes.as_deref());
                }
                from_repo = true;
            }
        }
        if !from_repo {
            entries.clear();
            walk_files(&base, &base, repo.as_ref(), &mut entries);
        }
        Manifest {
            root: base.to_string_lossy().into_owned(),
            entries,
        }
    }

    /// Builds the manifest from one already-captured [`StatusCollection`] plus
    /// the index rows it carries, without walking every file: an unchanged
    /// tracked path is its stage-0 index row (`mode`/`oid`, no worktree read),
    /// and only the collection's status entries (modified, staged, untracked,
    /// deleted) are resolved against the worktree bytes they carry. A deletion
    /// drops its entry; an untracked addition appears; a modified file carries
    /// the same worktree content identity [`Manifest::build`] assigns it. Both
    /// builders share [`GitTree`] and [`apply_worktree_entry`], so their output
    /// cannot drift on path rebasing, gitlink/symlink arms or content hashing.
    /// Falls back to [`walk_files`] exactly when [`Manifest::build`] does — no
    /// workdir, or a scan root outside it.
    pub fn from_status(root: &Path, collection: &StatusCollection) -> Manifest {
        let base = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let repo = git2::Repository::discover(&base).ok();
        let mut entries = BTreeMap::new();
        let mut from_repo = false;
        if let Some(tree) = repo.as_ref().and_then(|repo| GitTree::resolve(repo, &base)) {
            for entry in &collection.index {
                // Only stage-0 entries are tracked.
                if entry.flags & 0x3000 != 0 {
                    continue;
                }
                tree.insert_index(&mut entries, &entry.path, entry.mode, &entry.oid);
            }
            for entry in &collection.entries {
                let Some(rel) = tree.scan_rel(&entry.path) else {
                    continue;
                };
                apply_worktree_entry(&mut entries, rel, entry.content.as_deref());
            }
            from_repo = true;
        }
        if !from_repo {
            entries.clear();
            walk_files(&base, &base, repo.as_ref(), &mut entries);
        }
        Manifest {
            root: base.to_string_lossy().into_owned(),
            entries,
        }
    }
}

/// Recursively hashes every non-ignored regular file under `dir` into `out`,
/// keyed by its `/`-separated path relative to `base`.
pub fn walk_files(
    base: &Path,
    dir: &Path,
    repo: Option<&git2::Repository>,
    out: &mut BTreeMap<String, String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            if SKIP_DIRS.contains(&name) {
                continue;
            }
            // Ignored directories (`apg/.trans/`, `.worktrees/` when ignored)
            // never enter the manifest.
            if repo.is_some_and(|r| r.status_should_ignore(&p).unwrap_or(false)) {
                continue;
            }
            walk_files(base, &p, repo, out);
        } else {
            // `.git` is the metadata DIR in a primary checkout (already pruned
            // by `SKIP_DIRS`) but a FILE in a linked worktree; skip exactly that
            // entry. A tracked `.gitignore`/`.gitattributes`/`.gitmodules` is
            // ordinary scanned content — the structural `misc` stream graphs it
            // — so it MUST stay in the manifest, or the full-store assembly
            // drops its File fact and the `misc.` scaffolding.
            if name == ".git" {
                continue;
            }
            if repo.is_some_and(|r| r.status_should_ignore(&p).unwrap_or(false)) {
                continue;
            }
            if let Some(oid) = blob_oid_of_file(&p)
                && let Ok(rel) = p.strip_prefix(base)
            {
                out.insert(rel.to_string_lossy().replace('\\', "/"), oid);
            }
        }
    }
}

/// A stable, dependency-free 128-bit FNV-1a hex digest of a string. Equal bytes
/// always give equal digests across processes; it is only ever compared within
/// the same binary's rule.
pub fn digest_str(s: &str) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x9e37_79b9_7f4a_7c15;
    for (i, b) in s.bytes().enumerate() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= b as u64 ^ (i as u64);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3).rotate_left(5);
    }
    format!("{h1:016x}{h2:016x}")
}
