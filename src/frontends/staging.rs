//! The build-time source-watch policy `build.rs` delegates to: which directory
//! names and file names the frontend source watch prunes.
//!
//! Everything here is pure std and takes the name by `&str`, so the policy is
//! unit-testable without touching the process environment.

use std::path::Path;

/// True for a directory name the frontend source watch prunes: build output
/// (`target`, `bin`, `obj`), vendored trees (`vendor`, `node_modules`) and VCS
/// metadata (`.git`) carry no frontend source, and each frontend's test tree
/// (`tests`) never reaches the shipped frontend. Any other name is walked.
pub fn is_pruned_frontend_dir(name: &str) -> bool {
    matches!(
        name,
        "vendor" | "node_modules" | "target" | "bin" | "obj" | ".git" | "tests"
    )
}

/// True for a file name the frontend source watch skips as test-only: an exact
/// `tests.rs`, or a name ending `_test.go`, `Test.java`, `.test.ts` or
/// `_test.rs`. A production file whose name merely contains "test"
/// (`src/cpplib/self_test.h`) is not test-only and stays watched.
pub fn is_test_only_file(name: &str) -> bool {
    name == "tests.rs"
        || name.ends_with("_test.go")
        || name.ends_with("Test.java")
        || name.ends_with(".test.ts")
        || name.ends_with("_test.rs")
}

/// True when a nested frontend build target cannot collide with the outer
/// cargo build's lock: the target is not the outer build's target root and
/// does not lie inside the outer profile directory (which cargo locks for the
/// whole build, build scripts included).
pub fn nested_target_is_disjoint(nested: &Path, root: &Path, profile_dir: &Path) -> bool {
    nested != root && !nested.starts_with(profile_dir)
}

#[cfg(test)]
mod tests;
