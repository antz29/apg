//! A dedicated gitignore-grammar parser, independent of the simple
//! [`matches_glob`](super::matches_glob) used by config scope and
//! `--exclude-path`.
//!
//! The `apg/config.json` `ignore` list is one root-level ignore file: its
//! entries are matched against repository-relative paths in declared order,
//! the last matching pattern deciding. This module parses the grammar into the
//! ordered pattern list the matcher consumes.

// The parsed pattern list has no reader yet: the matcher (`is_ignored`) and
// its scan wiring land in later plan tasks; the allow keeps the staged grammar
// compiling green until then.
#![allow(dead_code)]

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
