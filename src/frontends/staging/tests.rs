use super::*;

mod unit {
    use super::*;

    /// A set, non-empty shared target dir (an exported `CARGO_TARGET_DIR`) is
    /// where the standalone-crate frontends build, so the artifact resolves
    /// under `<shared>/release/<bin>`.
    #[test]
    fn resolve_frontend_artifact_prefers_a_non_empty_shared_target_dir() {
        let resolved =
            resolve_frontend_artifact(Some(OsStr::new("/shared/target")), "golib", "gofrontend");
        assert_eq!(
            resolved,
            Path::new("/shared/target")
                .join("release")
                .join("gofrontend")
        );
    }

    /// Without an exported `CARGO_TARGET_DIR` (absent or empty), the frontend
    /// builds in its own crate, so the artifact resolves under
    /// `src/<lib>/target/release/<bin>`.
    #[test]
    fn resolve_frontend_artifact_falls_back_to_the_crate_local_target_dir() {
        let expected = Path::new("src")
            .join("golib")
            .join("target")
            .join("release")
            .join("gofrontend");
        assert_eq!(
            resolve_frontend_artifact(None, "golib", "gofrontend"),
            expected
        );
        assert_eq!(
            resolve_frontend_artifact(Some(OsStr::new("")), "golib", "gofrontend"),
            expected
        );
    }

    /// Build output, vendored trees, VCS metadata and each frontend's test tree
    /// carry no shipped frontend source, so the watch prunes them; an ordinary
    /// source directory is walked.
    #[test]
    fn is_pruned_frontend_dir_prunes_build_output_and_vendored_directories() {
        for name in [
            "vendor",
            "node_modules",
            "target",
            "bin",
            "obj",
            ".git",
            "tests",
        ] {
            assert!(is_pruned_frontend_dir(name), "{name} must be pruned");
        }
        assert!(!is_pruned_frontend_dir("src"));
    }

    /// A frontend's test-suffixed files carry no shipped source, so the watch
    /// skips them; a production file whose name merely contains "test" stays
    /// watched.
    #[test]
    fn is_test_only_file_skips_suffixes_and_keeps_self_test_h() {
        for name in [
            "tests.rs",
            "foo_test.go",
            "FooTest.java",
            "foo.test.ts",
            "foo_test.rs",
        ] {
            assert!(is_test_only_file(name), "{name} must be test-only");
        }
        assert!(!is_test_only_file("src/cpplib/self_test.h"));
    }
}
