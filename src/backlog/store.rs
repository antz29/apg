//! The injectable backlog store seam.
//!
//! [`BacklogStore`] abstracts the queue's item files, git index staging and
//! queue lock, so the backlog command layer runs over a real filesystem/git
//! store or an in-memory one.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{BacklogItem, BacklogLock};

/// The queue I/O a backlog command needs: item reads, writes, deletes,
/// listing, git index staging and the queue lock.
pub trait BacklogStore {
    /// Reads and parses the item named `id`, refusing an absent item.
    fn load_item(&self, id: &str) -> Result<BacklogItem>;

    /// Loads every item in the queue, sorted by id.
    fn load_dir(&self) -> Result<Vec<BacklogItem>>;

    /// Lists every item id in the queue, sorted by id.
    fn list_ids(&self) -> Result<Vec<String>>;

    /// Writes `item` as its canonical markdown, replacing any item with the
    /// same id.
    fn write_item(&self, item: &BacklogItem) -> Result<()>;

    /// Removes the item named `id`, refusing an absent item.
    fn delete_item(&self, id: &str) -> Result<()>;

    /// Stages the file at `path` in the checkout's git index.
    fn index_add(&self, path: &Path) -> Result<()>;

    /// Removes the file at `path` from the checkout's git index when tracked.
    fn index_remove(&self, path: &Path) -> Result<()>;

    /// Takes the queue lock, releasing it when the returned guard is dropped.
    /// The in-memory store's lock is a no-op.
    fn lock(&self) -> Result<BacklogLock>;
}

/// The real backlog store: the item files under a checkout's `apg/backlog/`
/// directory.
pub struct FsBacklogStore {
    dir: PathBuf,
}

impl FsBacklogStore {
    /// A store over the backlog item directory `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
}

impl BacklogStore for FsBacklogStore {
    fn load_item(&self, id: &str) -> Result<BacklogItem> {
        if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
            bail!("invalid backlog item id `{id}`");
        }
        let path = self.dir.join(format!("{id}.md"));
        if !path.is_file() {
            bail!("backlog item `{id}` not found at {}", path.display());
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("reading the backlog item `{}`", path.display()))?;
        BacklogItem::parse(&path, &content)
            .with_context(|| format!("parsing the backlog item `{}`", path.display()))
    }

    fn load_dir(&self) -> Result<Vec<BacklogItem>> {
        super::load_dir(&self.dir)
    }

    fn list_ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in super::item_files(&self.dir)? {
            if let Some(id) = entry.path().file_stem().and_then(|stem| stem.to_str()) {
                ids.push(id.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }

    fn write_item(&self, item: &BacklogItem) -> Result<()> {
        if item.id.is_empty()
            || item.id == "."
            || item.id == ".."
            || item.id.contains('/')
            || item.id.contains('\\')
        {
            bail!("invalid backlog item id `{}`", item.id);
        }
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating the backlog directory `{}`", self.dir.display()))?;
        let path = self.dir.join(format!("{}.md", item.id));
        std::fs::write(&path, item.render())
            .with_context(|| format!("writing the backlog item `{}`", path.display()))
    }

    fn delete_item(&self, id: &str) -> Result<()> {
        if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
            bail!("invalid backlog item id `{id}`");
        }
        let path = self.dir.join(format!("{id}.md"));
        if !path.is_file() {
            bail!("backlog item `{id}` not found at {}", path.display());
        }
        std::fs::remove_file(&path)
            .with_context(|| format!("removing the backlog item `{}`", path.display()))
    }

    fn index_add(&self, path: &Path) -> Result<()> {
        let apg_root = self.dir.parent().unwrap_or(self.dir.as_path());
        let repo = git2::Repository::discover(apg_root).with_context(|| {
            format!(
                "opening the git repository at `{}` to stage `{}`",
                apg_root.display(),
                path.display()
            )
        })?;
        let base = crate::git::repo_rel(apg_root);
        let rel = crate::git::state::canonical_allow_missing(path);
        let rel = rel.strip_prefix(&base).map_err(|_| {
            anyhow::anyhow!(
                "`{}` is outside the checkout `{}`",
                path.display(),
                base.display()
            )
        })?;
        let mut index = repo.index().context("opening the git index")?;
        index
            .add_path(rel)
            .with_context(|| format!("staging `{}`", rel.display()))?;
        index.write().context("writing the git index")
    }

    fn index_remove(&self, path: &Path) -> Result<()> {
        let apg_root = self.dir.parent().unwrap_or(self.dir.as_path());
        let repo = git2::Repository::discover(apg_root).with_context(|| {
            format!(
                "opening the git repository at `{}` to unstage `{}`",
                apg_root.display(),
                path.display()
            )
        })?;
        let base = crate::git::repo_rel(apg_root);
        let rel = crate::git::state::canonical_allow_missing(path);
        let rel = rel.strip_prefix(&base).map_err(|_| {
            anyhow::anyhow!(
                "`{}` is outside the checkout `{}`",
                path.display(),
                base.display()
            )
        })?;
        let mut index = repo.index().context("opening the git index")?;
        if index.get_path(rel, 0).is_some() {
            index
                .remove_path(rel)
                .with_context(|| format!("unstaging `{}`", rel.display()))?;
        }
        index.write().context("writing the git index")
    }

    fn lock(&self) -> Result<BacklogLock> {
        let apg_root = self.dir.parent().unwrap_or(self.dir.as_path());
        let checkout_root = apg_root.parent().unwrap_or(apg_root);
        BacklogLock::acquire(&super::index_path(checkout_root))
    }
}

/// The in-memory backlog store: items held in a map keyed by id, so backlog
/// command decisions run with no filesystem, git or database I/O.
#[derive(Default)]
pub struct MemBacklogStore {
    items: RefCell<BTreeMap<String, BacklogItem>>,
}

impl MemBacklogStore {
    /// An empty in-memory store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl BacklogStore for MemBacklogStore {
    fn load_item(&self, id: &str) -> Result<BacklogItem> {
        self.items
            .borrow()
            .get(id)
            .cloned()
            .with_context(|| format!("backlog item `{id}` not found"))
    }

    fn load_dir(&self) -> Result<Vec<BacklogItem>> {
        let mut items: Vec<BacklogItem> = self.items.borrow().values().cloned().collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(items)
    }

    fn list_ids(&self) -> Result<Vec<String>> {
        Ok(self.items.borrow().keys().cloned().collect())
    }

    fn write_item(&self, item: &BacklogItem) -> Result<()> {
        if item.id.is_empty()
            || item.id == "."
            || item.id == ".."
            || item.id.contains('/')
            || item.id.contains('\\')
        {
            bail!("invalid backlog item id `{}`", item.id);
        }
        self.items
            .borrow_mut()
            .insert(item.id.clone(), item.clone());
        Ok(())
    }

    fn delete_item(&self, id: &str) -> Result<()> {
        self.items
            .borrow_mut()
            .remove(id)
            .map(|_| ())
            .with_context(|| format!("backlog item `{id}` not found"))
    }

    fn index_add(&self, _path: &Path) -> Result<()> {
        Ok(())
    }

    fn index_remove(&self, _path: &Path) -> Result<()> {
        Ok(())
    }

    fn lock(&self) -> Result<BacklogLock> {
        Ok(BacklogLock { file: None })
    }
}
