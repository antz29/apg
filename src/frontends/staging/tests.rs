use super::*;

mod unit {
    use super::*;
    use std::path::Path;

    /// The nested `frontend-crates` build target (a sibling of the outer profile
    /// dir under the outer target root) cannot collide with the outer cargo
    /// build's lock, so it is accepted; the outer target root itself and any
    /// path inside the outer profile dir are refused, because cargo locks the
    /// profile dir for the whole build.
    #[test]
    fn nested_target_is_disjoint_refuses_the_outer_root_and_profile_dir() {
        let root = Path::new("/tmp/checkout/target");
        for profile in ["release", "debug"] {
            let profile_dir = root.join(profile);

            assert!(nested_target_is_disjoint(
                &root.join("frontend-crates"),
                root,
                &profile_dir,
            ));
            assert!(!nested_target_is_disjoint(root, root, &profile_dir));
            assert!(!nested_target_is_disjoint(
                &profile_dir.join("frontends"),
                root,
                &profile_dir,
            ));
            assert!(!nested_target_is_disjoint(&profile_dir, root, &profile_dir));
        }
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
