//! e2e tests for the `pyfrontend` frontend crate. Real I/O only; every test
//! is `#[ignore]`d and runs through `cargo test-e2e`
//! (= `cargo test e2e:: -- --ignored`).

mod common;

use common::{
    edge_target, frontend_bin, has_edge, module_fqns, node_id, records, run_frontend, scratch_dir,
    write_file,
};

/// e2e tier -- real I/O: every test here writes a scratch `/tmp` fixture
/// tree and spawns the built `pyfrontend` over it. Each is `#[ignore]`d, so a
/// plain `cargo test` never runs one; the only entry point is the named guard
/// `cargo test-e2e`.
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn discovers_package_identity_files_and_declarations() {
        let root = scratch_dir("discover");
        write_file(&root, "pkg/__init__.py", "");
        write_file(
            &root,
            "pkg/mod.py",
            "class Base:\n    pass\n\n\ndef helper(x):\n    return x\n",
        );
        write_file(&root, "flat.py", "def standalone():\n    return 1\n");

        let recs = records(&run_frontend(&root, &[]));

        let modules = module_fqns(&recs);
        assert!(
            modules.contains("pkg"),
            "missing package module: {modules:?}"
        );
        assert!(
            modules.contains("pkg.mod"),
            "missing submodule: {modules:?}"
        );
        assert!(
            modules.contains("flat"),
            "missing flat module identity: {modules:?}"
        );

        let files: Vec<&serde_json::Value> = recs.iter().filter(|r| r["type"] == "file").collect();
        let parent_of = |suffix: &str| -> Option<String> {
            files
                .iter()
                .find(|r| r["path"].as_str().is_some_and(|p| p.ends_with(suffix)))
                .and_then(|r| r["parent"].as_str().map(str::to_string))
        };
        assert_eq!(parent_of("pkg/__init__.py").as_deref(), Some("pkg"));
        assert_eq!(parent_of("pkg/mod.py").as_deref(), Some("pkg.mod"));
        assert_eq!(parent_of("flat.py").as_deref(), Some("flat"));

        assert!(
            node_id(&recs, "struct", "pkg.mod", "Base").is_some(),
            "class declaration missing"
        );
        assert!(
            node_id(&recs, "function", "pkg.mod", "helper").is_some(),
            "function declaration missing"
        );
        assert!(
            node_id(&recs, "function", "flat", "standalone").is_some(),
            "flat module function missing"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn self_walk_emits_facts_for_every_package_without_a_target_list() {
        // The frontend walks the whole base itself: with NO target list (no
        // `--targets`, no `--module`) every package/module anywhere under the
        // scan root must emit its identity, file and declaration facts.
        let root = scratch_dir("self-walk");
        let fixture = [
            ("alpha/__init__.py", ""),
            (
                "alpha/a.py",
                "class Alpha:\n    pass\n\n\ndef alpha_fn():\n    return 1\n",
            ),
            ("alpha/sub/__init__.py", ""),
            ("alpha/sub/b.py", "def beta_fn():\n    return 2\n"),
            ("beta/__init__.py", ""),
            ("beta/c.py", "class Gamma:\n    pass\n"),
            // A PEP-420 namespace package with no `__init__.py`.
            ("gamma/d.py", "def delta_fn():\n    return 4\n"),
            ("top.py", "def top_fn():\n    return 5\n"),
        ];
        for (rel, contents) in fixture {
            write_file(&root, rel, contents);
        }

        let recs = records(&run_frontend(&root, &[]));

        // Every package/module across the whole base is emitted.
        let modules = module_fqns(&recs);
        for expected in [
            "alpha",
            "alpha.a",
            "alpha.sub",
            "alpha.sub.b",
            "beta",
            "beta.c",
            "gamma",
            "gamma.d",
            "top",
        ] {
            assert!(
                modules.contains(expected),
                "self-walk must emit module {expected}: {modules:?}"
            );
        }

        // Every fixture file emits its file node — nothing is filtered out.
        let file_paths: Vec<String> = recs
            .iter()
            .filter(|r| r["type"] == "file")
            .filter_map(|r| r["path"].as_str().map(str::to_string))
            .collect();
        for (rel, _) in fixture {
            assert!(
                file_paths.iter().any(|p| p.ends_with(rel)),
                "self-walk must emit a file node for {rel}: {file_paths:?}"
            );
        }
        assert_eq!(
            file_paths.len(),
            fixture.len(),
            "the whole base emits exactly one file node per source file: {file_paths:?}"
        );

        // Each package's declarations land under its own module identity.
        assert!(
            node_id(&recs, "struct", "alpha.a", "Alpha").is_some(),
            "alpha.a class declaration missing"
        );
        assert!(
            node_id(&recs, "function", "alpha.a", "alpha_fn").is_some(),
            "alpha.a function declaration missing"
        );
        assert!(
            node_id(&recs, "function", "alpha.sub.b", "beta_fn").is_some(),
            "alpha.sub.b declaration missing"
        );
        assert!(
            node_id(&recs, "struct", "beta.c", "Gamma").is_some(),
            "beta.c declaration missing"
        );
        assert!(
            node_id(&recs, "function", "gamma.d", "delta_fn").is_some(),
            "namespace package declaration missing"
        );
        assert!(
            node_id(&recs, "function", "top", "top_fn").is_some(),
            "top-level module declaration missing"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn namespace_packages_fold_directory_components_into_module_identity() {
        let root = scratch_dir("namespace");
        // PEP-420 namespace packages: no `__init__.py`, same-stem modules.
        write_file(&root, "namespace_a/mod.py", "def a():\n    return 1\n");
        write_file(&root, "namespace_b/mod.py", "def b():\n    return 2\n");
        // A regular (init-bearing) package, including a namespace dir
        // nested inside it.
        write_file(&root, "regular/__init__.py", "");
        write_file(&root, "regular/mod.py", "def regular():\n    return 3\n");
        write_file(&root, "regular/ns/mod.py", "def nested():\n    return 4\n");

        let recs = records(&run_frontend(&root, &[]));

        let modules = module_fqns(&recs);
        for expected in [
            "namespace_a",
            "namespace_a.mod",
            "namespace_b",
            "namespace_b.mod",
            "regular",
            "regular.mod",
            "regular.ns",
            "regular.ns.mod",
        ] {
            assert!(
                modules.contains(expected),
                "module {expected} missing: {modules:?}"
            );
        }
        assert!(
            !modules.contains("mod"),
            "same-stem namespace modules must not collapse to the bare stem: {modules:?}"
        );

        let files: Vec<&serde_json::Value> = recs.iter().filter(|r| r["type"] == "file").collect();
        let parent_of = |suffix: &str| -> Option<String> {
            files
                .iter()
                .find(|r| r["path"].as_str().is_some_and(|p| p.ends_with(suffix)))
                .and_then(|r| r["parent"].as_str().map(str::to_string))
        };
        assert_eq!(
            parent_of("namespace_a/mod.py").as_deref(),
            Some("namespace_a.mod")
        );
        assert_eq!(
            parent_of("namespace_b/mod.py").as_deref(),
            Some("namespace_b.mod")
        );
        assert_eq!(
            parent_of("regular/__init__.py").as_deref(),
            Some("regular"),
            "an init-bearing package identity is unchanged"
        );
        assert_eq!(parent_of("regular/mod.py").as_deref(), Some("regular.mod"));
        assert_eq!(
            parent_of("regular/ns/mod.py").as_deref(),
            Some("regular.ns.mod")
        );

        assert!(
            node_id(&recs, "function", "namespace_a.mod", "a").is_some(),
            "namespace_a declaration missing"
        );
        assert!(
            node_id(&recs, "function", "namespace_b.mod", "b").is_some(),
            "namespace_b declaration missing"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over scratch temp dirs; run via cargo test-e2e"]
    fn module_identity_is_repo_base_relative_and_scan_root_independent() {
        // `root` is a git toplevel; the same file is scanned once as the
        // whole repo and once from the `pkg` subdirectory. The identity
        // boundary is the repo base (the git toplevel), never the scan
        // root, so both scans must mint the same dotted identities
        // (`requirements.requirement.portable-graph-identity` AC2+AC4).
        let root = scratch_dir("repo-base");
        std::fs::create_dir_all(root.join(".git")).expect("git toplevel marker");
        write_file(&root, "pkg/__init__.py", "");
        write_file(&root, "pkg/mod.py", "def f():\n    return 1\n");
        // A PEP-420 namespace sibling (no `__init__.py`).
        write_file(&root, "ns/mod.py", "def g():\n    return 2\n");

        let repo_recs = records(&run_frontend(&root, &[]));
        let sub_recs = records(&run_frontend(&root.join("pkg"), &[]));

        let repo_modules = module_fqns(&repo_recs);
        let sub_modules = module_fqns(&sub_recs);

        // Repo-root scan: identities are relative to the git toplevel.
        for expected in ["pkg", "pkg.mod", "ns", "ns.mod"] {
            assert!(
                repo_modules.contains(expected),
                "repo scan missing module {expected}: {repo_modules:?}"
            );
        }
        assert!(
            !repo_modules.contains("mod"),
            "same-stem modules must not collapse to the bare stem: {repo_modules:?}"
        );

        // Subdir scan of `pkg`: the SAME identities. The subdirectory is
        // NOT the boundary, so the identity keeps its `pkg` prefix instead
        // of regressing to the scan-root-relative bare stem `mod`.
        assert!(
            sub_modules.contains("pkg"),
            "a subdir scan must keep the pkg package identity: {sub_modules:?}"
        );
        assert!(
            sub_modules.contains("pkg.mod"),
            "a subdir scan must keep pkg.mod: {sub_modules:?}"
        );
        assert!(
            !sub_modules.contains("mod"),
            "a subdir scan must not mint the scan-root-relative bare stem: {sub_modules:?}"
        );

        // The emitted File parent agrees with the module identity in both
        // scans, so every Struct/Function fqn parented at it agrees too.
        let parent_of = |recs: &[serde_json::Value], suffix: &str| -> Option<String> {
            recs.iter()
                .filter(|r| r["type"] == "file")
                .find(|r| r["path"].as_str().is_some_and(|p| p.ends_with(suffix)))
                .and_then(|r| r["parent"].as_str().map(str::to_string))
        };
        assert_eq!(
            parent_of(&repo_recs, "pkg/mod.py").as_deref(),
            Some("pkg.mod")
        );
        assert_eq!(
            parent_of(&sub_recs, "pkg/mod.py").as_deref(),
            Some("pkg.mod")
        );
        assert_eq!(
            parent_of(&sub_recs, "pkg/__init__.py").as_deref(),
            Some("pkg")
        );
        assert!(
            node_id(&sub_recs, "function", "pkg.mod", "f").is_some(),
            "the subdir scan's declaration must hang under the repo-relative module"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn resolves_cross_module_calls_and_uses() {
        let root = scratch_dir("resolve");
        write_file(&root, "pkg/__init__.py", "");
        write_file(&root, "pkg/base.py", "class Base:\n    pass\n");
        write_file(&root, "pkg/helpers.py", "def helper(x):\n    return x\n");
        write_file(
            &root,
            "pkg/app.py",
            "from pkg.base import Base\nfrom pkg.helpers import helper\n\n\n\
             class Foo(Base):\n    def run(self):\n        return helper(1)\n",
        );

        let recs = records(&run_frontend(&root, &[]));
        let foo = node_id(&recs, "struct", "pkg.app", "Foo").expect("Foo class");
        let run = node_id(&recs, "function", "pkg.app.Foo", "run").expect("Foo.run method");
        let base = node_id(&recs, "struct", "pkg.base", "Base").expect("Base class");
        let helper = node_id(&recs, "function", "pkg.helpers", "helper").expect("helper fn");

        // `self` is dropped and annotations are erased, so a method with no
        // other parameters carries an empty param list.
        let run_record = recs
            .iter()
            .find(|r| r["id"] == run)
            .expect("run declaration record");
        assert!(
            run_record["params"]
                .as_array()
                .is_some_and(|params| params.is_empty()),
            "self/cls must be dropped from the erased param list: {run_record:?}"
        );

        assert!(
            has_edge(&recs, "calls", &run, &helper),
            "run() must Calls helper()"
        );
        assert!(
            has_edge(&recs, "uses", &foo, &base),
            "Foo must Uses its base Base"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn stdlib_references_are_categorized_stdlib() {
        let root = scratch_dir("stdlib");
        write_file(
            &root,
            "app.py",
            "import os\n\n\ndef go():\n    return os.getcwd()\n",
        );

        let recs = records(&run_frontend(&root, &[]));
        let stdlib = recs.iter().find(|r| {
            r["type"] == "unresolved" && r["fqn"] == "os.getcwd" && r["category"] == "stdlib"
        });
        assert!(
            stdlib.is_some(),
            "os.getcwd must be unresolved with category stdlib, got: {:?}",
            recs.iter()
                .filter(|r| r["type"] == "unresolved")
                .map(|r| (r["fqn"].clone(), r["category"].clone()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn site_packages_tree_is_never_a_code_node() {
        let root = scratch_dir("exclude");
        write_file(&root, "src/real.py", "def real():\n    return 1\n");
        write_file(
            &root,
            ".venv/lib/python3.12/site-packages/dep.py",
            "def dep():\n    return 2\n",
        );
        write_file(
            &root,
            "site-packages/other.py",
            "def other():\n    return 3\n",
        );

        let recs = records(&run_frontend(&root, &[]));
        let paths: Vec<String> = recs
            .iter()
            .filter(|r| r["type"] == "file")
            .filter_map(|r| r["path"].as_str().map(str::to_string))
            .collect();
        assert!(
            paths.iter().all(|p| !p.contains("site-packages")),
            "site-packages must never become a code node: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("src/real.py")),
            "the real source file must still be scanned: {paths:?}"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn whole_base_walk_emits_every_module_with_canonical_endpoints() {
        // No target/selection list exists: the frontend walks the whole base
        // and claims every `.py` source. Each cross-module `calls`/`uses`
        // edge therefore resolves to the *emitted* declaration's opaque id
        // (a canonical endpoint) rather than a foreign FQN, because every
        // referenced module is emitted by the same walk.
        let root = scratch_dir("whole-base-endpoints");
        write_file(&root, "pkg/__init__.py", "");
        write_file(&root, "pkg/base.py", "class Base:\n    pass\n");
        write_file(&root, "pkg/helpers.py", "def helper(x):\n    return x\n");
        write_file(
            &root,
            "pkg/app.py",
            "from pkg.base import Base\nfrom pkg.helpers import helper\n\n\n\
             class Foo(Base):\n    def run(self):\n        return helper(1)\n",
        );

        let recs = records(&run_frontend(&root, &[]));

        // Whole-base presence: every module and source file is emitted.
        let modules = module_fqns(&recs);
        for expected in ["pkg", "pkg.base", "pkg.helpers", "pkg.app"] {
            assert!(
                modules.contains(expected),
                "module {expected} missing: {modules:?}"
            );
        }
        let file_paths: Vec<String> = recs
            .iter()
            .filter(|r| r["type"] == "file")
            .filter_map(|r| r["path"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            file_paths.len(),
            4,
            "the whole base emits one file node per source file: {file_paths:?}"
        );
        for expected in [
            "pkg/__init__.py",
            "pkg/base.py",
            "pkg/helpers.py",
            "pkg/app.py",
        ] {
            assert!(
                file_paths.iter().any(|p| p.ends_with(expected)),
                "file {expected} missing: {file_paths:?}"
            );
        }

        // Canonical endpoints: each cross-module edge points at the opaque id
        // of the declaration it names, not a bare foreign FQN string.
        let run = node_id(&recs, "function", "pkg.app.Foo", "run").expect("Foo.run");
        let foo = node_id(&recs, "struct", "pkg.app", "Foo").expect("Foo");
        let helper = node_id(&recs, "function", "pkg.helpers", "helper").expect("helper");
        let base = node_id(&recs, "struct", "pkg.base", "Base").expect("Base");
        assert_eq!(
            edge_target(&recs, "calls", &run).as_deref(),
            Some(helper.as_str()),
            "run's calls endpoint must be the emitted helper declaration id"
        );
        assert_eq!(
            edge_target(&recs, "uses", &foo).as_deref(),
            Some(base.as_str()),
            "Foo's uses endpoint must be the emitted Base declaration id"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over a scratch temp dir; run via cargo test-e2e"]
    fn third_party_venv_reference_is_external() {
        // A HAND-BUILT environment (markers + stub site-packages tree) with
        // no Python interpreter on PATH: auto-detection must be
        // filesystem-marker based and the dependency must resolve as
        // `external`, never `stdlib`.
        let root = scratch_dir("venv");
        write_file(
            &root,
            "pyproject.toml",
            "[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nrequires-python = \">=3.12\"\n",
        );
        write_file(
            &root,
            ".venv/pyvenv.cfg",
            "home = /nonexistent\nversion = 3.12.0\n",
        );
        write_file(
            &root,
            ".venv/lib/python3.12/site-packages/dep/__init__.py",
            "def thing():\n    return 1\n",
        );
        write_file(
            &root,
            "app.py",
            "import dep\n\n\ndef go():\n    return dep.thing()\n",
        );

        let recs = records(&run_frontend(&root, &[]));
        let paths: Vec<String> = recs
            .iter()
            .filter(|r| r["type"] == "file")
            .filter_map(|r| r["path"].as_str().map(str::to_string))
            .collect();
        assert!(
            paths.iter().all(|p| !p.contains(".venv")),
            "the venv tree is a resolution input only: {paths:?}"
        );
        let unresolved: Vec<(serde_json::Value, serde_json::Value)> = recs
            .iter()
            .filter(|r| r["type"] == "unresolved")
            .map(|r| (r["fqn"].clone(), r["category"].clone()))
            .collect();
        assert!(
            unresolved
                .iter()
                .any(|(_, category)| category == "external"),
            "a venv dependency reference must be external; unresolved = {unresolved:?}"
        );
        assert!(
            unresolved.iter().all(|(_, category)| category != "stdlib"),
            "a venv dependency must never be classified stdlib: {unresolved:?}"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built frontend over scratch temp dirs; run via cargo test-e2e"]
    fn relative_and_absolute_scan_roots_emit_identical_whole_base_facts() {
        // No selection flag exists: the frontend self-walks the scan root the
        // same way whether the root is a relative `.` (cwd == the tree) or
        // its absolute form, and it emits BOTH sibling packages — nothing is
        // filtered out. The root resolves against the tree, not the process
        // CWD's text spelling.
        let root = scratch_dir("scan-root");
        write_file(&root, "A/__init__.py", "");
        write_file(&root, "A/mod_a.py", "def a():\n    return 1\n");
        write_file(&root, "B/__init__.py", "");
        write_file(&root, "B/mod_b.py", "def b():\n    return 2\n");

        let run = |scan_root: &std::ffi::OsStr| -> String {
            let output = std::process::Command::new(frontend_bin())
                .current_dir(&root)
                .arg(scan_root)
                .env("PATH", "")
                .output()
                .expect("spawn pyfrontend");
            assert!(
                output.status.success(),
                "pyfrontend failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };

        let relative = run(std::ffi::OsStr::new("."));
        let absolute = run(root.as_os_str());

        let mut relative_recs = records(&relative);
        let mut absolute_recs = records(&absolute);
        relative_recs.sort_by_key(|r| r.to_string());
        absolute_recs.sort_by_key(|r| r.to_string());
        assert_eq!(
            relative_recs, absolute_recs,
            "a relative scan root and its absolute form must emit the identical whole-base record set"
        );

        // Whole-base presence: both sibling packages and both source files
        // emit — a relative root selects nothing away.
        let modules = module_fqns(&relative_recs);
        for expected in ["A", "A.mod_a", "B", "B.mod_b"] {
            assert!(
                modules.contains(expected),
                "whole-base walk must emit module {expected}: {modules:?}"
            );
        }
        let file_paths: Vec<String> = relative_recs
            .iter()
            .filter(|r| r["type"] == "file")
            .filter_map(|r| r["path"].as_str().map(str::to_string))
            .collect();
        assert!(
            file_paths.iter().any(|p| p.ends_with("A/mod_a.py")),
            "package A's file must be emitted: {file_paths:?}"
        );
        assert!(
            file_paths.iter().any(|p| p.ends_with("B/mod_b.py")),
            "package B's file must be emitted (no selection drops it): {file_paths:?}"
        );
    }

    #[test]
    #[ignore = "e2e tier: spawns the built pyfrontend with --list-globs; run via cargo test-e2e"]
    fn list_globs_reports_package_version() {
        let output = std::process::Command::new(frontend_bin())
            .arg("--list-globs")
            .env("PATH", "")
            .output()
            .expect("spawn pyfrontend");
        assert!(
            output.status.success(),
            "pyfrontend --list-globs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let claim: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim())
                .expect("--list-globs emits one JSON object");
        let version = claim["streams"]
            .as_array()
            .and_then(|streams| streams.iter().find(|s| s["language"] == "py"))
            .and_then(|s| s["version"].as_str())
            .expect("the py stream carries a version");
        assert!(
            !version.is_empty(),
            "the py stream version must be non-empty"
        );
        assert_eq!(version, env!("CARGO_PKG_VERSION"));
    }
}
