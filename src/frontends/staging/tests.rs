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
}
