//! The backlog type-definition store: one `apg/types/<stem>.md` file per item
//! kind.
//!
//! A definition is a small fenced block of front-matter naming whether an item
//! of that kind lands by `apg project merge`:
//!
//! ```text
//! ---
//! merge: true          (feature/defect/chore/theme)
//! ---
//! ```
//!
//! A definition may also carry an optional `emoji: <glyph>` line — the `theme`
//! default carries `emoji: 📁`. The file name is the identity — the stem an
//! item's `kind:` line names. A definition with no `merge:` line is refused.
//! [`seed_default_types`] writes the five defaults (feature, defect, chore and
//! theme merging with `theme` carrying `emoji: 📁`; spike non-merging),
//! preserving any existing definition byte-for-byte.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// One item kind, read from `apg/types/<stem>.md`: the stem, whether an item
/// of that kind lands by `apg project merge`, and its optional emoji glyph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklogType {
    /// The definition identity: the `apg/types/<stem>.md` file stem.
    pub stem: String,
    /// Whether an item of this kind lands by `apg project merge`. A `false`
    /// kind (a spike) reaches `done` only through `apg backlog complete`.
    pub merge: bool,
    /// The optional emoji glyph from the `emoji:` line, absent when the
    /// definition names none.
    pub emoji: Option<String>,
}

impl BacklogType {
    /// Parses one type definition from its `stem` and file `content`: the
    /// fenced front-matter's `merge: true|false` line and its optional
    /// `emoji: <glyph>` line. Refuses a definition with no `merge:` line and a
    /// non-boolean `merge` value — never panicking. An empty `emoji:` value
    /// names no glyph and parses as absent.
    pub fn parse(stem: &str, content: &str) -> Result<BacklogType> {
        let mut lines = content.split('\n');
        if lines.next() != Some("---") {
            bail!("the backlog type definition `{stem}` does not start with a `---` fence");
        }

        let mut merge = None;
        let mut emoji = None;
        for line in lines {
            if line == "---" {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            let (key, value) = line.split_once(':').with_context(|| {
                format!(
                    "the backlog type definition `{stem}` has a malformed metadata line `{line}`"
                )
            })?;
            match key.trim() {
                "merge" => {
                    merge = Some(match value.trim() {
                        "true" => true,
                        "false" => false,
                        other => bail!(
                            "the backlog type definition `{stem}` has a non-boolean `merge` value `{other}`"
                        ),
                    });
                }
                "emoji" => {
                    let glyph = value.trim();
                    emoji = if glyph.is_empty() {
                        None
                    } else {
                        Some(glyph.to_string())
                    };
                }
                _ => {}
            }
        }

        let merge = merge.with_context(|| {
            format!("the backlog type definition `{stem}` has no `merge:` line")
        })?;
        Ok(BacklogType {
            stem: stem.to_string(),
            merge,
            emoji,
        })
    }
}

/// Resolves a repository root to its `apg/types` definition directory. One
/// path helper: no I/O.
pub fn type_dir(root: &Path) -> PathBuf {
    root.join("apg").join("types")
}

/// Loads the single type definition `type_dir(root)/<stem>.md`, refusing a
/// missing file with an error naming the `apg/types/` directory and the stem.
pub fn load_type(root: &Path, stem: &str) -> Result<BacklogType> {
    let dir = type_dir(root);
    let path = dir.join(format!("{stem}.md"));
    let content = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "no `{stem}` type definition in the backlog types directory `{}`",
            dir.display()
        )
    })?;
    BacklogType::parse(stem, &content)
        .with_context(|| format!("reading the backlog type definition `{}`", path.display()))
}

/// Reads every `*.md` definition directly inside the definition directory
/// `dir` into the set of defined stems. A missing directory is an empty set,
/// matching [`super::load_dir`]'s missing-directory tolerance.
pub fn load_types(dir: &Path) -> Result<HashSet<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("reading the backlog types directory `{}`", dir.display())
            });
        }
    };

    let mut stems = HashSet::new();
    for entry in entries {
        let entry = entry
            .with_context(|| format!("walking the backlog types directory `{}`", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading the backlog type entry `{}`", path.display()))?;
        if !file_type.is_file() {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            stems.insert(stem.to_string());
        }
    }
    Ok(stems)
}

/// The default type definitions with whether each lands by project merge and
/// its optional emoji glyph: feature, defect, chore and theme merge (theme
/// carrying `emoji: 📁`); a spike does not.
const DEFAULT_TYPES: [(&str, bool, Option<&str>); 5] = [
    ("feature", true, None),
    ("defect", true, None),
    ("chore", true, None),
    ("theme", true, Some("📁")),
    ("spike", false, None),
];

/// Writes any missing default definitions under `type_dir(root)`, preserving
/// any existing definition byte-for-byte (a definition that already exists is
/// never rewritten), and returns the definition file paths this call created,
/// in default order. A preserved existing definition is skipped and not
/// returned.
pub fn seed_default_types(root: &Path) -> Result<Vec<PathBuf>> {
    let dir = type_dir(root);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating the backlog types directory `{}`", dir.display()))?;
    let mut written = Vec::new();
    for (stem, merge, emoji) in DEFAULT_TYPES {
        let path = dir.join(format!("{stem}.md"));
        if path.exists() {
            continue;
        }
        let mut content = format!("---\nmerge: {merge}\n");
        if let Some(glyph) = emoji {
            content.push_str(&format!("emoji: {glyph}\n"));
        }
        content.push_str("---\n");
        std::fs::write(&path, content)
            .with_context(|| format!("writing the backlog type definition `{}`", path.display()))?;
        written.push(path);
    }
    Ok(written)
}
