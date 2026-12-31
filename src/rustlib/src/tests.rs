//! Shared test helpers for the Rust frontend, reached only under `cfg(test)`.

use syntax::ast::{self, AstNode};

/// Parses `source` in memory and returns the identity of its first call's callee.
fn callee_of(source: &str) -> String {
    let parse = ast::SourceFile::parse(source, syntax::Edition::CURRENT);
    let file = parse.tree();
    let call = file
        .syntax()
        .descendants()
        .find_map(ast::CallExpr::cast)
        .expect("snippet has a call expression");
    crate::walk::callee_identity(&call.expr().expect("call has a callee"), "site.rs")
}

mod unit {
    use super::*;

    /// A bare-identifier callee keeps its name verbatim — no sentinel, no cut.
    #[test]
    fn bare_identifier_identity_is_preserved() {
        assert_eq!(
            callee_of("fn f() { computeContentHash(); }"),
            "computeContentHash"
        );
    }

    /// A nameless callee (a closure IIFE) is identified by its site: stable for
    /// one site, distinct across two sites, and a marker — never the callee's
    /// source text nor the checkout path.
    #[test]
    fn nameless_callee_gets_a_site_sentinel() {
        let at_a = callee_of("fn f() { (|| 1)(); }");
        let at_a_again = callee_of("fn f() { (|| 1)(); }");
        let shifted = callee_of("fn longer() { (|| 1)(); }");

        // Stable per site.
        assert_eq!(at_a, at_a_again);
        // Distinct across sites (the closure sits at a different byte offset).
        assert_ne!(at_a, shifted);
        // Never the callee's source text.
        assert!(!at_a.contains("|| 1"));
        assert!(!at_a.contains("=>"));
        // Never the checkout path: no filesystem separator, stays repo-relative.
        assert!(!at_a.contains('/'));
        assert!(!at_a.contains('\\'));
        // Distinguishes the marker from a symbol — it is not a plain identifier.
        assert!(at_a.starts_with('<'));
        assert_ne!(at_a, "f");
    }

    /// A callee name longer than 64 bytes comes back whole — no cut, no ellipsis.
    #[test]
    fn long_callee_name_is_not_truncated() {
        let name = "a".repeat(70);
        let identity = callee_of(&format!("fn f() {{ {name}(); }}"));

        assert_eq!(identity, name);
        assert!(identity.len() > 64);
        // The tail past the old 64-byte cut survives: not a truncated prefix.
        assert!(identity.get(64..).is_some_and(|tail| !tail.is_empty()));
        // No ellipsis marker (U+2026).
        assert!(!identity.contains('…'));
    }

    /// `parse_build_scripts` derives its result solely from the `APG_CONFIG`
    /// `build-scripts` key — an absent key leaves build scripts enabled. Its
    /// result is the effective `no_build_scripts` flag (true = disabled).
    #[test]
    fn parse_build_scripts_reads_only_apg_config() {
        use crate::scanner::parse_build_scripts;

        // Absent / empty / malformed / missing-key / non-boolean -> enabled.
        for text in [
            None,
            Some(""),
            Some("not json"),
            Some("{}"),
            Some(r#"{"build-scripts": "no"}"#),
        ] {
            assert!(
                !parse_build_scripts(text),
                "text {text:?} should leave build scripts enabled"
            );
        }

        // The config key is the sole source when it is present.
        assert!(parse_build_scripts(Some(r#"{"build-scripts": false}"#)));
        assert!(!parse_build_scripts(Some(r#"{"build-scripts": true}"#)));

        // Unknown keys are ignored.
        assert!(parse_build_scripts(Some(
            r#"{"build-scripts": false, "other": 1}"#
        )));
        assert!(!parse_build_scripts(Some(
            r#"{"build-scripts": true, "other": "x"}"#
        )));
    }

    /// `--list-globs` reports this crate's package version as the stream's
    /// `version`, never an empty string.
    #[test]
    fn list_globs_reports_package_version() {
        use crate::scanner::list_globs_json;

        let claim: serde_json::Value =
            serde_json::from_str(&list_globs_json()).expect("claim is valid JSON");
        let version = claim["streams"][0]["version"]
            .as_str()
            .expect("rust claim stream carries a string version");
        assert_eq!(version, env!("CARGO_PKG_VERSION"));
        assert!(!version.is_empty());
    }
}

/// Self-walk parity: with **no target list and no `--module`**, scanning a
/// multi-crate Cargo workspace emits facts for every crate under the base — the
/// workspace members *and* a nested standalone crate — while a `target/` tree is
/// pruned. The test drives the frontend's real
/// `discover_manifest_dirs` → `load_project` → `scan` pipeline (the same loop
/// `scanner::run` uses) into a buffer instead of stdout.
mod self_walk {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use hir::Semantics;

    use crate::discovery::{discover_manifest_dirs, local_crate_root_files};
    use crate::load::{load_project, Ctx};
    use crate::scanner::scan;
    use crate::state::State;

    /// Removes the scratch workspace on drop, even when an assert panics.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn self_walk_claims_every_crate_in_a_multi_crate_workspace() {
        let dir = std::env::temp_dir().join(format!(
            "rustlib-self-walk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let scratch = Scratch(dir.clone());
        let root = scratch.0.canonicalize().unwrap();

        // A virtual workspace with two members, plus a nested standalone crate
        // (its own `[workspace]`, not a member): three packages across the base,
        // selected by the self-walk alone.
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\"]\nresolver = \"2\"\n",
        );
        write(
            &root,
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        write(&root, "crates/alpha/src/lib.rs", "pub fn alpha() {}\n");
        write(
            &root,
            "crates/beta/Cargo.toml",
            "[package]\nname = \"beta-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        write(&root, "crates/beta/src/lib.rs", "pub fn beta() {}\n");
        write(
            &root,
            "tools/standalone/Cargo.toml",
            "[package]\nname = \"standalone-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
             [workspace]\n",
        );
        write(&root, "tools/standalone/src/main.rs", "fn main() {}\n");
        // A generated `target/` tree must never be walked: its manifest is pruned.
        write(
            &root,
            "target/junk/Cargo.toml",
            "[package]\nname = \"junk-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        write(&root, "target/junk/src/lib.rs", "pub fn junk() {}\n");
        // A `.terraform` tree in any letter case is pruned too.
        write(
            &root,
            ".terraform/hidden/Cargo.toml",
            "[package]\nname = \"hidden-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        write(
            &root,
            ".terraform/hidden/src/lib.rs",
            "pub fn hidden() {}\n",
        );
        write(
            &root,
            ".Terraform/hidden2/Cargo.toml",
            "[package]\nname = \"hidden2-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        write(
            &root,
            ".Terraform/hidden2/src/lib.rs",
            "pub fn hidden2() {}\n",
        );

        // The self-walk (source discovery) finds every crate under the base,
        // with no target/module selection, and never descends into `target/`
        // or a `.terraform` tree in any letter case.
        let dirs = discover_manifest_dirs(&root);
        assert!(dirs.contains(&root), "the workspace root is discovered");
        for member in ["crates/alpha", "crates/beta", "tools/standalone"] {
            assert!(
                dirs.iter().any(|d| d.ends_with(member)),
                "the self-walk discovers {member}: {dirs:?}"
            );
        }
        assert!(
            !dirs.iter().any(|d| d.ends_with("target/junk")),
            "a target/ tree is pruned from the self-walk: {dirs:?}"
        );
        for pruned in [".terraform/hidden", ".Terraform/hidden2"] {
            assert!(
                !dirs.iter().any(|d| d.ends_with(pruned)),
                "a {pruned} tree is pruned from the self-walk: {dirs:?}"
            );
        }

        // Run the frontend's exact self-walk loop into a buffer: each discovered
        // project is loaded once (members covered by an earlier workspace are
        // skipped) and every local crate emits its facts.
        let mut loaded_roots: Vec<PathBuf> = Vec::new();
        let mut state = State::new();
        let mut out: Vec<u8> = Vec::new();
        for dir in &dirs {
            if loaded_roots.iter().any(|r| r.starts_with(dir)) {
                continue;
            }
            let (db, vfs, package_by_root) =
                load_project(dir, true).unwrap_or_else(|e| panic!("load {}: {e:#}", dir.display()));
            let roots = hir::attach_db(&db, || local_crate_root_files(&db, &vfs));
            loaded_roots.extend(roots);
            let sema = Semantics::new(&db);
            let ctx = Ctx {
                db: &db,
                sema,
                vfs: &vfs,
                package_by_root,
                package_prefix: Default::default(),
            };
            hir::attach_db(ctx.db, || {
                scan(ctx, &root, Vec::new(), "n", &mut state, &mut out)
            })
            .unwrap_or_else(|e| panic!("scan {}: {e:#}", dir.display()));
        }

        let text = String::from_utf8(out).expect("the stream is UTF-8 JSONL");
        let records: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let mut modules: HashSet<String> = HashSet::new();
        let mut file_parents: HashSet<String> = HashSet::new();
        let mut fn_parents: HashSet<String> = HashSet::new();
        for r in &records {
            let kind = r.get("type").and_then(|v| v.as_str());
            match kind {
                Some("module") => {
                    if let Some(f) = r.get("fqn").and_then(|v| v.as_str()) {
                        modules.insert(f.to_string());
                    }
                }
                Some("file") => {
                    if let Some(p) = r.get("parent").and_then(|v| v.as_str()) {
                        file_parents.insert(p.to_string());
                    }
                }
                Some("function") => {
                    if let Some(p) = r.get("parent").and_then(|v| v.as_str()) {
                        fn_parents.insert(p.to_string());
                    }
                }
                _ => {}
            }
        }

        for pkg in ["alpha-fixture", "beta-fixture", "standalone-fixture"] {
            assert!(
                modules.contains(pkg),
                "crate {pkg} emits its module across the whole base: {modules:?}"
            );
            assert!(
                file_parents.contains(pkg),
                "crate {pkg} emits file facts: {file_parents:?}"
            );
            assert!(
                fn_parents.contains(pkg),
                "crate {pkg} emits declaration facts: {fn_parents:?}"
            );
        }
        assert!(
            !modules.iter().any(|m| m.starts_with("junk")),
            "the pruned target/ crate never emits: {modules:?}"
        );
        for pkg in ["hidden-fixture", "hidden2-fixture"] {
            assert!(
                !modules.iter().any(|m| m.contains(pkg)),
                "the pruned .terraform crate {pkg} never emits a module: {modules:?}"
            );
            assert!(
                !file_parents.iter().any(|p| p.contains(pkg)),
                "the pruned .terraform crate {pkg} never emits file facts: {file_parents:?}"
            );
            assert!(
                !fn_parents.iter().any(|p| p.contains(pkg)),
                "the pruned .terraform crate {pkg} never emits declaration facts: {fn_parents:?}"
            );
        }
    }
}
