//! The build-time staging policy `build.rs` delegates to: where a
//! standalone-crate frontend's `cargo build --release` artifact is resolved.
//!
//! Everything here is pure std — the caller passes the `CARGO_TARGET_DIR` value
//! in — so the policy is unit-testable without touching the process environment.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Resolve a standalone-crate frontend binary: with a shared dev target dir
/// (`CARGO_TARGET_DIR` set and non-empty) the crate's `cargo build --release`
/// lands in `<shared>/release/<bin>`; without one it lands in the crate-local
/// `src/<lib>/target/release/<bin>`. The caller keeps its own existence/skip
/// check on the returned path.
pub fn resolve_frontend_artifact(
    shared_target_dir: Option<&OsStr>,
    lib: &str,
    bin: &str,
) -> PathBuf {
    match shared_target_dir {
        Some(dir) if !dir.is_empty() => Path::new(dir).join("release").join(bin),
        _ => Path::new("src")
            .join(lib)
            .join("target")
            .join("release")
            .join(bin),
    }
}

#[cfg(test)]
mod tests;
