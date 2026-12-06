use super::*;

mod unit {
    use super::*;

    /// The agent frontend's stream is
    /// merged with every other language's, and each frontend restarts its
    /// opaque-id counter at `n1`, so the agent prefix must be distinct from
    /// every other language's prefix and never the unknown-id fallback `x`.
    #[test]
    fn id_prefix_for_agent_is_distinct_and_non_fallback() {
        let prefix = id_prefix_for("agent");
        assert_ne!(
            prefix,
            id_prefix_for("not-a-language"),
            "the agent stream must not share the unknown-id fallback prefix"
        );
        for language in [
            "go",
            "java",
            "cpp",
            "rust",
            "ts",
            "csharp",
            "md",
            "sh",
            "yaml",
            "json",
            "toml",
            "xml",
            "dockerfile",
            "makefile",
            "ini",
            "misc",
            "py",
        ] {
            assert_ne!(
                prefix,
                id_prefix_for(language),
                "the agent stream must not share {language}'s opaque-id prefix"
            );
        }
        assert!(
            !prefix.is_empty() && prefix.len() <= 3,
            "{prefix:?} is not a short opaque-id prefix"
        );
    }

    /// The cobol stream's opaque-id prefix is
    /// `cb`, distinct from every other language's, so a merged COBOL stream
    /// cannot collide ids; COBOL needs no scan-time tool on PATH.
    #[test]
    fn id_prefix_for_cobol_is_distinct_and_tool_less() {
        let prefix = id_prefix_for("cobol");
        assert_eq!(prefix, "cb");
        for language in [
            "go",
            "java",
            "cpp",
            "rust",
            "ts",
            "csharp",
            "md",
            "sh",
            "yaml",
            "json",
            "toml",
            "xml",
            "dockerfile",
            "makefile",
            "ini",
            "misc",
            "py",
            "agent",
        ] {
            assert_ne!(prefix, id_prefix_for(language), "cobol vs {language}");
        }
        assert!(scan_time_tools("cobol").is_empty());
    }

    /// Every structural stream id (`sln`
    /// included) is a language root and classified structural; the `sln`
    /// stream's opaque-id prefix collides with no other root's nor the `x`
    /// fallback, and it needs no scan-time tool on PATH.
    #[test]
    fn structural_languages_are_roots_and_sln_is_distinct_and_tool_less() {
        let roots = crate::layers::LANGUAGE_ROOTS;
        for language in STRUCTURAL_LANGUAGES {
            assert!(roots.contains(language), "{language} is not a root");
            assert!(
                classify::is_structural_language(language),
                "{language} is not classified structural"
            );
        }
        let prefix = id_prefix_for("sln");
        assert_ne!(prefix, id_prefix_for("not-a-language"), "sln vs fallback");
        for language in roots.iter().filter(|l| **l != "sln") {
            assert_ne!(prefix, id_prefix_for(language), "sln vs {language}");
        }
        assert!(scan_time_tools("sln").is_empty());
    }

    /// `terraform` and `bicep` each carry a distinct short opaque-id prefix
    /// (`tf` / `bp`) so a merged multi-language scan cannot collide ids;
    /// neither shares another root's prefix nor the `x` fallback.
    #[test]
    fn id_prefix_for_terraform_and_bicep_are_distinct_and_non_fallback() {
        let roots = crate::layers::LANGUAGE_ROOTS;
        for (language, expected) in [("terraform", "tf"), ("bicep", "bp")] {
            assert!(
                roots.contains(&language),
                "{language} is not a language root"
            );
            let prefix = id_prefix_for(language);
            assert_eq!(prefix, expected);
            assert!(prefix.len() <= 3, "{prefix:?} is not a short prefix");
            assert_ne!(
                prefix,
                id_prefix_for("not-a-language"),
                "{language} vs fallback"
            );
            for other in roots.iter().filter(|l| **l != language) {
                assert_ne!(prefix, id_prefix_for(other), "{language} vs {other}");
            }
        }
    }

    /// `sql` is a language root whose `sq`
    /// opaque-id prefix collides with no other root's nor the `x` fallback, and
    /// it needs no scan-time tool on PATH.
    #[test]
    fn sql_registration_is_distinct_and_tool_less() {
        let roots = crate::layers::LANGUAGE_ROOTS;
        assert!(roots.contains(&"sql"), "sql is not a language root");
        let prefix = id_prefix_for("sql");
        assert_eq!(prefix, "sq");
        assert_ne!(prefix, id_prefix_for("not-a-language"), "sql vs fallback");
        for language in roots.iter().filter(|l| **l != "sql") {
            assert_ne!(prefix, id_prefix_for(language), "sql vs {language}");
        }
        assert!(scan_time_tools("sql").is_empty());
    }

    /// `ps` is a language root whose
    /// `ps` opaque-id prefix collides with no other root's (sql's `sq`
    /// included) nor the `x` fallback, and it needs no scan-time tool on PATH.
    #[test]
    fn ps_registration_is_distinct_and_tool_less() {
        let roots = crate::layers::LANGUAGE_ROOTS;
        assert!(roots.contains(&"ps"), "ps is not a language root");
        let prefix = id_prefix_for("ps");
        assert_eq!(prefix, "ps");
        assert_ne!(prefix, id_prefix_for("not-a-language"), "ps vs fallback");
        for language in roots.iter().filter(|l| **l != "ps") {
            assert_ne!(prefix, id_prefix_for(language), "ps vs {language}");
        }
        assert!(prefix.len() <= 3, "{prefix:?} is not a short prefix");
        assert!(scan_time_tools("ps").is_empty());
    }

    /// Any `.sql`/`.sqlproj` change (any case) widens to every tracked `.sql`
    /// path; a non-sql change widens to nothing.
    #[test]
    fn sql_whole_language_widening_covers_the_whole_stream() {
        use std::collections::BTreeSet;
        let set =
            |paths: &[&str]| -> BTreeSet<String> { paths.iter().map(|p| p.to_string()).collect() };
        let tracked = set(&[
            "Db/Tables/A.sql",
            "Db/Views/B.SQL",
            "scripts/c.Sql",
            "Db/Db.sqlproj",
            "main.go",
            "App/App.cs",
            "pom.xml",
        ]);
        let all_sql = set(&["Db/Tables/A.sql", "Db/Views/B.SQL", "scripts/c.Sql"]);
        for changed in [
            set(&["Db/Views/B.SQL"]),
            set(&["Db/Db.sqlproj"]),
            set(&["Other/Other.SQLPROJ"]),
        ] {
            assert_eq!(
                whole_language_targets(&changed, &tracked),
                all_sql,
                "{changed:?}"
            );
        }
        let non_sql = set(&["main.go", "App/App.cs", "pom.xml"]);
        assert!(whole_language_targets(&non_sql, &tracked).is_empty());
    }

    /// The agent frontend is self-contained
    /// (it reads `.opencode/agents/` itself), so its scan-time preflight set is
    /// empty through the explicit tool-less `agent` arm beside the structural
    /// ids, while a tool-requiring language such as `go` still reports its tool.
    #[test]
    fn scan_time_tools_agent_is_tool_less() {
        assert!(
            scan_time_tools("agent").is_empty(),
            "the agent frontend is self-contained and needs nothing on PATH"
        );
        // The explicit arm sits beside the structural streams' tool-less arm,
        // so the agent stream's exemption matches theirs.
        for structural in [
            "md",
            "sh",
            "yaml",
            "json",
            "toml",
            "xml",
            "dockerfile",
            "makefile",
            "ini",
            "misc",
        ] {
            assert_eq!(
                scan_time_tools("agent"),
                scan_time_tools(structural),
                "the agent frontend's preflight set must match {structural}'s"
            );
        }
        assert_eq!(
            scan_time_tools("go"),
            &["go"],
            "a tool-requiring language must still report its scan-time tool"
        );
    }

    /// The spawn verdict is the two-case rule: a warm-complete hit reuses the
    /// recorded row and spawns no frontend, while every changed-tree scan (full
    /// or incremental) spawns every installed frontend — no per-language
    /// target filter.
    #[test]
    fn should_spawn_language_only_skips_the_warm_complete_reuse() {
        assert!(
            !should_spawn_language(true),
            "a warm-complete hit is a reuse, not a scan: zero frontends"
        );
        assert!(
            should_spawn_language(false),
            "every changed-tree scan runs every installed frontend"
        );
    }

    /// The base-set claim partition follows the code > agent > explicit
    /// structural > residual precedence: a path can match several streams, and
    /// `claim_owner` reports only the highest. A residual `*` match never
    /// outranks a code, agent or explicit-structural claim, so those files stay
    /// silent; an empty stream slice claims nothing (the unclaimed branch,
    /// which the installed structfrontend `misc` residual makes unobservable in
    /// an e2e scan).
    #[test]
    fn claim_owner_partitions_base_set_by_precedence() {
        fn stream(language: &str, residual: bool, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual,
                globs: globs.iter().map(|g| g.to_string()).collect(),
            }
        }
        let streams = vec![
            stream("go", false, &["*.go"]),
            stream("agent", false, &[".opencode/agents/*"]),
            stream("md", false, &["*.md"]),
            stream("misc", true, &["*"]),
        ];

        // A code+residual match picks Code.
        assert!(
            matches!(claim_owner("main.go", &streams), ClaimOwner::Code),
            "a code claim outranks the residual `*`"
        );
        // An agent+structural+residual match picks Agent.
        assert!(
            matches!(
                claim_owner(".opencode/agents/x.md", &streams),
                ClaimOwner::Agent
            ),
            "the agent claim outranks the explicit .md format and the residual `*`"
        );
        // A structural+residual match picks Structural.
        assert!(
            matches!(claim_owner("README.md", &streams), ClaimOwner::Structural),
            "an explicit structural format outranks the residual `*`"
        );
        // Residual-only match picks Residual.
        assert!(
            matches!(claim_owner("foo.bin", &streams), ClaimOwner::Residual),
            "a path only the residual `*` claims is a wildcard-only leftover"
        );
        // No installed stream matches: the claimed-by-nobody branch.
        assert!(
            matches!(claim_owner("foo.bin", &[]), ClaimOwner::Unclaimed),
            "an empty stream slice claims nothing"
        );
    }
}
