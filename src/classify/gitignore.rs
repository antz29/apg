//! A dedicated gitignore-grammar parser, independent of the simple
//! [`matches_glob`](super::matches_glob) used by config scope and
//! `--exclude-path`.
//!
//! The `apg/config.json` `ignore` list is one root-level ignore file: its
//! entries are matched against repository-relative paths in declared order,
//! the last matching pattern deciding. This module parses the grammar into the
//! ordered pattern list and matches a path against it.

// The parser and matcher join the scan in a later plan task; until then no
// production caller reaches this private module, so the staged items stay
// allow-listed. Every parsed field is read by `Gitignore::is_ignored`.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::Path;

/// One parsed gitignore entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    /// The glob body: the entry with its `!`, leading-`/` and trailing-`/`
    /// markers removed.
    glob: String,
    /// A leading `!`: this entry re-includes a path a previous entry excluded.
    negated: bool,
    /// A trailing `/`: this entry matches directories only.
    dir_only: bool,
    /// A leading `/` or an internal `/`: this entry matches from the identity
    /// base. A slash-free entry matches at any depth.
    anchored: bool,
}

/// The parsed `ignore` list, in declared order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gitignore {
    patterns: Vec<Pattern>,
}

impl Gitignore {
    /// Parses the `apg/config.json` `ignore` entries as one root-level
    /// gitignore file. Blank lines and `#` comments yield no pattern; the
    /// remaining entries keep their declared order and carry their `!`
    /// (negated), trailing-`/` (directory-only) and anchoring flags.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Gitignore {
        let patterns = entries
            .iter()
            .filter_map(|entry| Pattern::parse(entry.as_ref()))
            .collect();
        Gitignore { patterns }
    }

    /// True when `path` — a repository-relative path, never absolute — is
    /// excluded. A slash-free entry matches at any depth, an anchored one
    /// from the identity base, and the last matching entry decides. A trailing
    /// `/` marks `path` a directory (a module or an observed directory), so a
    /// directory-only entry can match it; without one the path is treated as a
    /// file. A directory an entry excludes stays excluded whatever a later
    /// negated entry says, as does everything beneath it.
    pub fn is_ignored(&self, path: &str) -> bool {
        let is_dir = path.ends_with('/');
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for i in 0..components.len() {
            let prefix = components[..=i].join("/");
            // Every component but the last is a directory by construction.
            let prefix_is_dir = i + 1 < components.len() || is_dir;
            let verdict = self
                .patterns
                .iter()
                .rev()
                .find(|pattern| pattern.matches(&prefix, prefix_is_dir));
            if verdict.is_some_and(|pattern| !pattern.negated) {
                return true;
            }
        }
        false
    }
}

/// The directories no frontend scans, so the expansion never walks them: the
/// git store, the project-worktree store, cargo/build output, the package
/// manager's tree and Terraform's downloaded modules. The top-level `apg/`
/// layout is pruned in [`walk_ignored`] because it is the project's own
/// derived/durable state at the identity base, not authored content.
const PRUNED_DIRS: &[&str] = &[".git", ".worktrees", "target", "node_modules", ".terraform"];

/// Expands the `apg/config.json` `ignore` list into the concrete
/// repository-relative paths it covers, sorted and deduplicated for a
/// deterministic argv.
///
/// The walk starts at `identity_base` (the git toplevel, or the scan root
/// outside a repository) and renders each path `/`-separated and
/// repo-relative, the same identity as a `File` FQN. A matched directory is
/// emitted with the matcher's trailing-`/` directory convention and is never
/// descended, so nothing beneath it is emitted or re-opened — matching
/// gitignore's directory rule; a matched file is emitted without one. The
/// trailing `/` also keeps a substring-style `--exclude-path` consumer from
/// matching a prefix sibling (`build/` does not match `build2/`). Symlinked
/// entries are tested as files and never descended, so a cycle cannot hang the
/// walk. An absent or comment-only list returns an empty set without touching
/// the filesystem.
pub fn expand_ignored_paths(ignore: &[String], identity_base: &Path) -> Vec<String> {
    if ignore.is_empty() {
        return Vec::new();
    }
    let matcher = Gitignore::parse(ignore);
    if matcher.patterns.is_empty() {
        return Vec::new();
    }
    let mut paths = BTreeSet::new();
    walk_ignored(&matcher, identity_base, identity_base, &mut paths);
    paths.into_iter().collect()
}

/// Recursively collects the concrete paths `matcher` covers below `dir`,
/// pruning a matched directory and every never-scanned tree.
fn walk_ignored(matcher: &Gitignore, base: &Path, dir: &Path, paths: &mut BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(base) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !file_type.is_dir() {
            // A symlink (to a directory or a file) is matched as a file and
            // never descended, so the walk cannot cycle.
            if matcher.is_ignored(&rel) {
                paths.insert(rel);
            }
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if PRUNED_DIRS.contains(&name.as_str()) || (dir == base && name == "apg") {
            continue;
        }
        let identity = format!("{rel}/");
        if matcher.is_ignored(&identity) {
            paths.insert(identity);
        } else {
            walk_ignored(matcher, base, &path, paths);
        }
    }
}

impl Pattern {
    fn parse(line: &str) -> Option<Pattern> {
        // Trailing spaces are insignificant unless escaped with a backslash.
        let line = trim_trailing_spaces(line);
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (negated, glob) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let (dir_only, mut glob) = match glob.strip_suffix('/') {
            Some(rest) => (true, rest),
            None => (false, glob),
        };
        let leading_slash = glob.starts_with('/');
        if leading_slash {
            glob = &glob[1..];
        }
        let anchored = leading_slash || glob.contains('/');
        if glob.is_empty() {
            return None;
        }
        Some(Pattern {
            glob: glob.to_string(),
            negated,
            dir_only,
            anchored,
        })
    }

    /// True when this entry matches `path` (a whole prefix of the caller's
    /// path, never a bare component). A directory-only entry matches only a
    /// directory, and a slash-free entry matches only the final component.
    fn matches(&self, path: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let pattern: Vec<char> = self.glob.chars().collect();
        if self.anchored {
            let text: Vec<char> = path.chars().collect();
            glob_match(&pattern, &text, true)
        } else {
            let name = path.rsplit('/').next().unwrap_or(path);
            let text: Vec<char> = name.chars().collect();
            glob_match(&pattern, &text, true)
        }
    }
}

/// Matches one gitignore glob body against a path. `*` and `?` stop at `/`, a
/// `**` spanning directories only as a whole path segment (a leading or
/// internal `**/` matches zero or more directories, a trailing `**` everything
/// beneath, any other asterisk run acting as a regular `*`), `[...]` classes
/// and a backslash escaping the next character follow gitignore.
fn glob_match(pattern: &[char], text: &[char], at_segment_start: bool) -> bool {
    let Some(&head) = pattern.first() else {
        return text.is_empty();
    };
    match head {
        '\\' => {
            let (literal, width) = match pattern.get(1) {
                Some(&literal) => (literal, 2),
                None => ('\\', 1),
            };
            text.first() == Some(&literal)
                && glob_match(&pattern[width..], &text[1..], literal == '/')
        }
        '?' => {
            matches!(text.first(), Some(&c) if c != '/')
                && glob_match(&pattern[1..], &text[1..], false)
        }
        '[' => match text.first() {
            Some(&c) => match match_class(pattern, c) {
                Some((span, true)) => glob_match(&pattern[span..], &text[1..], false),
                Some((_, false)) => false,
                None => c == '[' && glob_match(&pattern[1..], &text[1..], false),
            },
            None => false,
        },
        '*' => {
            let stars = pattern.iter().take_while(|c| **c == '*').count();
            let after = &pattern[stars..];
            if at_segment_start && stars >= 2 && after.first() == Some(&'/') {
                // A `**/` segment spans zero or more leading directories.
                let rest = &after[1..];
                glob_match(rest, text, true)
                    || text
                        .iter()
                        .enumerate()
                        .any(|(i, c)| *c == '/' && glob_match(pattern, &text[i + 1..], true))
            } else if at_segment_start && stars >= 2 && after.is_empty() {
                // A trailing `**` segment matches everything beneath, `/`
                // included.
                true
            } else {
                // `*` (and any other asterisk run) matches a run without `/`.
                glob_match(after, text, false)
                    || (0..text.len())
                        .take_while(|i| text[*i] != '/')
                        .any(|i| glob_match(after, &text[i + 1..], false))
            }
        }
        literal => {
            text.first() == Some(&literal) && glob_match(&pattern[1..], &text[1..], literal == '/')
        }
    }
}

/// Matches the `[...]` class at the head of `pattern` against `c`. Returns the
/// number of pattern characters the class spans and whether it matched; a
/// class never matches `/`, and `None` means it is unterminated (gitignore
/// then reads the `[` literally).
fn match_class(pattern: &[char], c: char) -> Option<(usize, bool)> {
    let mut i = 1;
    let negated = pattern.get(i) == Some(&'!');
    if negated {
        i += 1;
    }
    let mut matched = false;
    let mut members = 0;
    while i < pattern.len() {
        // A `]` with no member yet is itself a member, as in `[]]`.
        if pattern[i] == ']' && members > 0 {
            let hit = matched && c != '/';
            return Some((i + 1, if c == '/' { false } else { hit != negated }));
        }
        let (low, next) = class_char(pattern, i);
        i = next;
        members += 1;
        let (high, next) =
            if pattern.get(i) == Some(&'-') && pattern.get(i + 1).is_some_and(|c| *c != ']') {
                class_char(pattern, i + 1)
            } else {
                (low, i)
            };
        i = next;
        if c >= low && c <= high {
            matched = true;
        }
    }
    None
}

/// Reads the member character at `pattern[i]`, honouring a backslash escape,
/// and returns it with the index just past it.
fn class_char(pattern: &[char], i: usize) -> (char, usize) {
    match (pattern.get(i), pattern.get(i + 1)) {
        (Some('\\'), Some(&escaped)) => (escaped, i + 2),
        (Some(&member), _) => (member, i + 1),
        (None, _) => ('\0', i),
    }
}

/// Drops the trailing run of unescaped spaces: a space preceded by an odd
/// number of backslashes is escaped and kept, and an escaped space keeps the
/// whole run before it.
fn trim_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let backslashes = bytes[..end - 1]
            .iter()
            .rev()
            .take_while(|b| **b == b'\\')
            .count();
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}
