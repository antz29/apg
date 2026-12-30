use super::*;

/// Distinct language names for a batch-policy fixture: `lang0 .. lang(n-1)`.
fn language_names(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("lang{i}")).collect()
}

/// The `(language, spool-path)` pairs a materialisation must yield for
/// `languages`, whose slots carry `spools` (`None` = an absent stream), in
/// `languages` order — the expected [`OrderedSpools::streams_owned`] shape.
fn expected_streams(languages: &[String], spools: &[Option<&str>]) -> Vec<(String, PathBuf)> {
    languages
        .iter()
        .zip(spools)
        .filter_map(|(language, spool)| spool.map(|p| (language.clone(), PathBuf::from(p))))
        .collect()
}

/// Assert the spool set materialises exactly `expected` in order through both
/// [`OrderedSpools::streams`] and [`OrderedSpools::streams_owned`].
fn assert_streams(spools: &OrderedSpools, expected: &[(String, PathBuf)]) {
    let owned = spools.streams_owned();
    assert_eq!(
        owned, expected,
        "streams_owned must yield the expected order"
    );
    let borrowed: Vec<(String, PathBuf)> = spools
        .streams()
        .map(|(language, path)| (language.to_string(), path.to_path_buf()))
        .collect();
    assert_eq!(borrowed, expected, "streams must yield the expected order");
}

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

    /// The per-language spawn verdict is a pure decision table over the
    /// per-stream target set: a stream in the target set spawns, a stream
    /// outside it is unchanged and skips. The `js` bucket compares as `ts`, so
    /// a `js` scan and a `ts` target name the same stream.
    #[test]
    fn spawn_verdict_is_a_pure_decision_table() {
        use std::collections::BTreeSet;
        let set = |languages: &[&str]| -> BTreeSet<String> {
            languages.iter().map(|l| l.to_string()).collect()
        };

        let targets = set(&["rust"]);
        // A stream in the target set spawns.
        assert!(
            should_spawn_language("rust", &targets),
            "a target stream spawns"
        );
        // A stream outside the target set is unchanged and skips.
        for language in ["go", "ts", "misc"] {
            assert!(
                !should_spawn_language(language, &targets),
                "an unchanged stream {language} is skipped"
            );
        }
        // The bucket compares `js` as `ts`, so a `ts` target spawns a `js`
        // stream and a `js` stream is unchanged against a non-ts target set.
        assert!(
            should_spawn_language("js", &set(&["ts"])),
            "a js claim lands in the ts artifact bucket"
        );
        assert!(
            !should_spawn_language("js", &targets),
            "a js claim is unchanged when ts is not a target"
        );
        // Structural stream ids are distinct claims of one artifact: a target
        // stream spawns its own stream and no sibling structural stream.
        assert!(
            should_spawn_language("json", &set(&["json"])),
            "the targeted json stream spawns"
        );
        assert!(
            !should_spawn_language("yaml", &set(&["json"])),
            "a sibling structural stream does not share the json bucket"
        );
    }

    /// The claim stream bucket is the installed scanner artifact the claim
    /// belongs to: the two unified JS/TS ids (`ts` and `js`) share the `ts`
    /// bucket, while every other claim stream id is its own bucket — the
    /// structural scanner's per-format streams included, each selected per
    /// spawn by `--stream <id>`.
    #[test]
    fn language_bucket_groups_claim_streams_by_installed_artifact() {
        assert_eq!(language_bucket("ts"), "ts");
        assert_eq!(
            language_bucket("js"),
            language_bucket("ts"),
            "js shares the ts artifact bucket"
        );

        let claim_streams = [
            "go",
            "java",
            "cpp",
            "rust",
            "csharp",
            "py",
            "cobol",
            "sql",
            "ps",
            "terraform",
            "bicep",
            "agent",
            "md",
            "sh",
            "yaml",
            "json",
            "toml",
            "xml",
            "dockerfile",
            "makefile",
            "ini",
            "sln",
            "misc",
        ];
        let mut buckets = std::collections::BTreeSet::new();
        buckets.insert("ts");
        for stream in claim_streams {
            assert_eq!(
                language_bucket(stream),
                stream,
                "claim stream {stream} is its own bucket"
            );
            assert!(
                buckets.insert(language_bucket(stream)),
                "claim stream {stream} collides with another stream's bucket"
            );
        }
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
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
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

    /// `claim_owner` routes through `claiming_stream`: precedence is
    /// code > agent > explicit structural > residual regardless of stream
    /// order, the residual claims only paths no explicit stream matches even
    /// when its globs also match an explicit path, and the winning stream's
    /// direct-child flag is honoured.
    #[test]
    fn claim_owner_routes_through_claiming_stream_precedence_and_residual() {
        fn stream(language: &str, residual: bool, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let streams = vec![
            stream("misc", true, &["*.md", "*.go", "*.bin"]),
            stream("md", false, &["*.md"]),
            DeclaredStream {
                language: "agent".to_string(),
                residual: false,
                globs: vec![".opencode/agents/*".to_string()],
                triggers: Vec::new(),
                version: String::new(),
                direct_child: true,
            },
            stream("go", false, &["*.go"]),
        ];

        assert_eq!(
            claim_owner("main.go", &streams),
            ClaimOwner::Code,
            "a code claim outranks the residual `*.go` even when the residual is declared first"
        );
        assert_eq!(
            claim_owner(".opencode/agents/x.md", &streams),
            ClaimOwner::Agent,
            "the agent claim outranks the explicit .md and residual claims"
        );
        assert_eq!(
            claim_owner(".opencode/agents/nested/x.md", &streams),
            ClaimOwner::Structural,
            "the agent direct-child `*` never spans `/`, so a nested path falls to .md"
        );
        assert_eq!(
            claim_owner("README.md", &streams),
            ClaimOwner::Structural,
            "an explicit structural format outranks the residual `*.md`"
        );
        assert_eq!(
            claim_owner("data.bin", &streams),
            ClaimOwner::Residual,
            "the residual claims a path no explicit stream matches"
        );
        assert_eq!(
            claim_owner("notes.txt", &streams),
            ClaimOwner::Unclaimed,
            "a path even the residual globs do not match is unclaimed"
        );
    }

    /// The silent/warning classes stay pinned: code, agent and explicit
    /// structural claims are silent, while the wildcard-only residual and the
    /// unclaimed leftovers warn.
    #[test]
    fn claim_owner_silent_and_warning_classes() {
        assert!(
            ClaimOwner::Code.is_silent(),
            "an explicit code claim is silent"
        );
        assert!(ClaimOwner::Agent.is_silent(), "the agent claim is silent");
        assert!(
            ClaimOwner::Structural.is_silent(),
            "an explicit structural claim is silent"
        );
        assert!(
            !ClaimOwner::Residual.is_silent(),
            "the residual `*` leftover warns"
        );
        assert!(
            !ClaimOwner::Unclaimed.is_silent(),
            "a claimed-by-nobody leftover warns"
        );
    }

    /// `claiming_stream` resolves a path to its owning stream by the
    /// code > agent > explicit-structural > residual precedence, returning the
    /// winning stream (not just the owner class), and `None` when no stream
    /// matches.
    #[test]
    fn claiming_stream_resolves_by_precedence() {
        fn stream(language: &str, residual: bool, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let streams = vec![
            stream("go", false, &["*.go"]),
            stream("agent", false, &[".opencode/agents/*"]),
            stream("md", false, &["*.md"]),
            stream("misc", true, &["*"]),
        ];

        assert_eq!(
            claiming_stream("main.go", &streams).map(|s| s.language.as_str()),
            Some("go"),
            "a code claim outranks the residual `*`"
        );
        assert_eq!(
            claiming_stream(".opencode/agents/x.md", &streams).map(|s| s.language.as_str()),
            Some("agent"),
            "the agent claim outranks the explicit .md format and the residual `*`"
        );
        assert_eq!(
            claiming_stream("README.md", &streams).map(|s| s.language.as_str()),
            Some("md"),
            "an explicit structural format outranks the residual `*`"
        );
        assert_eq!(
            claiming_stream("foo.bin", &streams).map(|s| s.language.as_str()),
            Some("misc"),
            "a path only the residual `*` claims resolves to the residual stream"
        );
        assert!(
            claiming_stream("foo.bin", &[]).is_none(),
            "an empty stream slice claims nothing"
        );
    }

    /// The residual stream claims only paths no explicit stream matches, even
    /// when its own globs also match an explicitly claimed path.
    #[test]
    fn claiming_stream_residual_claims_only_unmatched_paths() {
        fn stream(language: &str, residual: bool, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let streams = vec![
            stream("go", false, &["*.go"]),
            stream("md", false, &["*.md"]),
            stream("misc", true, &["*.md", "*.go", "*.bin"]),
        ];
        assert_eq!(
            claiming_stream("main.go", &streams).map(|s| s.language.as_str()),
            Some("go"),
            "the residual `*.go` never overrides an explicit code claim"
        );
        assert_eq!(
            claiming_stream("README.md", &streams).map(|s| s.language.as_str()),
            Some("md"),
            "the residual `*.md` never overrides an explicit structural claim"
        );
        assert_eq!(
            claiming_stream("data.bin", &streams).map(|s| s.language.as_str()),
            Some("misc"),
            "an unmatched path the residual glob matches resolves to the residual stream"
        );
        assert!(
            claiming_stream("notes.txt", &streams).is_none(),
            "a path even the residual glob does not match is unclaimed"
        );
    }

    /// Claim globs match case-insensitively on both the pattern and the path.
    #[test]
    fn claiming_stream_claim_globs_are_case_insensitive() {
        fn stream(language: &str, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual: false,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let streams = vec![stream("go", &["*.GO"]), stream("md", &["docs/*.md"])];
        assert_eq!(
            claiming_stream("src/main.go", &streams).map(|s| s.language.as_str()),
            Some("go"),
            "an upper-case glob matches a lower-case path"
        );
        assert_eq!(
            claiming_stream("DOCS/Guide.MD", &streams).map(|s| s.language.as_str()),
            Some("md"),
            "a lower-case glob matches an upper-case path"
        );
    }

    /// The agent stream's direct-child `*` matches one path segment only: a
    /// direct child claims the agent stream, while a nested path falls through
    /// to the explicit structural format (whose `*` spans `/`) or the residual.
    #[test]
    fn claiming_stream_agent_direct_child_matches_direct_children_only() {
        fn stream(language: &str, residual: bool, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let agent = DeclaredStream {
            language: "agent".to_string(),
            residual: false,
            globs: vec![".opencode/agents/*".to_string()],
            triggers: Vec::new(),
            version: String::new(),
            direct_child: true,
        };
        let streams = vec![
            agent,
            stream("md", false, &["*.md"]),
            stream("misc", true, &["*"]),
        ];
        assert_eq!(
            claiming_stream(".opencode/agents/x.md", &streams).map(|s| s.language.as_str()),
            Some("agent"),
            "a direct child of .opencode/agents/ is claimed by the agent stream"
        );
        assert_eq!(
            claiming_stream(".opencode/agents/nested/x.md", &streams).map(|s| s.language.as_str()),
            Some("md"),
            "the agent direct-child `*` never spans `/`, so a nested path falls through to .md"
        );

        let agent_and_residual = vec![
            DeclaredStream {
                language: "agent".to_string(),
                residual: false,
                globs: vec![".opencode/agents/*".to_string()],
                triggers: Vec::new(),
                version: String::new(),
                direct_child: true,
            },
            stream("misc", true, &["*"]),
        ];
        assert_eq!(
            claiming_stream(".opencode/agents/nested/x.md", &agent_and_residual)
                .map(|s| s.language.as_str()),
            Some("misc"),
            "a nested path is not claimed by the direct-child agent stream"
        );
    }

    /// `validate_claims` refuses a duplicate `language` id declared by two
    /// streams, naming the duplicated id, and accepts a distinct-language
    /// declaration set with no overlaps.
    #[test]
    fn validate_claims_refuses_duplicate_language_id() {
        fn stream(language: &str, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual: false,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let duplicate = vec![stream("go", &["*.go"]), stream("go", &["cmd/*.go"])];
        let err = validate_claims(&duplicate)
            .expect_err("two streams declaring one language id are refused");
        assert!(
            err.contains("duplicate language id `go`"),
            "the refusal must name the duplicated language id: {err}"
        );
        assert!(
            err.contains("*.go") && err.contains("cmd/*.go"),
            "the refusal must name both clashing declarations: {err}"
        );

        let distinct = validate_claims(&[stream("go", &["*.go"]), stream("py", &["*.py"])])
            .expect("distinct language ids validate");
        assert!(
            distinct.is_empty(),
            "non-overlapping explicit claims report nothing: {distinct:?}"
        );
    }

    /// `validate_claims` reports overlapping explicit claims as visible
    /// conflicts (never a silent double claim), case-insensitively and
    /// direct-child aware, and never reports the residual stream against an
    /// explicit stream.
    #[test]
    fn validate_claims_reports_overlapping_explicit_claims() {
        fn stream(language: &str, residual: bool, globs: &[&str]) -> DeclaredStream {
            DeclaredStream {
                language: language.to_string(),
                residual,
                globs: globs.iter().map(|g| g.to_string()).collect(),
                triggers: Vec::new(),
                version: String::new(),
                direct_child: false,
            }
        }
        let overlap = validate_claims(&[
            stream("go", false, &["*.go"]),
            stream("cpp", false, &["src/*.go"]),
        ])
        .expect("distinct language ids validate");
        assert_eq!(overlap.len(), 1, "one overlap report: {overlap:?}");
        assert!(
            overlap[0].contains("`go`")
                && overlap[0].contains("`cpp`")
                && overlap[0].contains("*.go")
                && overlap[0].contains("src/*.go"),
            "the report must name both clashing streams and globs: {}",
            overlap[0]
        );

        // Non-overlapping explicit claims report nothing.
        let clean = validate_claims(&[
            stream("go", false, &["*.go"]),
            stream("py", false, &["*.py"]),
        ])
        .expect("distinct language ids validate");
        assert!(clean.is_empty(), "disjoint globs report nothing: {clean:?}");

        // Matching is case-insensitive, as the claim matcher is.
        let case = validate_claims(&[
            stream("go", false, &["*.GO"]),
            stream("cpp", false, &["src/*.go"]),
        ])
        .expect("distinct language ids validate");
        assert_eq!(case.len(), 1, "case-insensitive overlap: {case:?}");

        // The residual `*` stream claims only unmatched paths, so it never
        // raises an overlap report against an explicit stream.
        let residual =
            validate_claims(&[stream("go", false, &["*.go"]), stream("misc", true, &["*"])])
                .expect("distinct language ids validate");
        assert!(
            residual.is_empty(),
            "the residual never conflicts with an explicit claim: {residual:?}"
        );

        // A directly conflicting residual is still reported: two explicit
        // streams declaring the same glob overlap.
        let same = validate_claims(&[
            stream("md", false, &["*.md"]),
            stream("json", false, &["*.md"]),
        ])
        .expect("distinct language ids validate");
        assert_eq!(same.len(), 1, "identical explicit globs overlap: {same:?}");

        // An agent stream's direct-child `*` matches a single segment only:
        // `.opencode/agents/*` overlaps `*.md` (on `.opencode/agents/a.md`) but
        // not a glob that needs `/` inside the `*` run.
        let agent = DeclaredStream {
            language: "agent".to_string(),
            residual: false,
            globs: vec![".opencode/agents/*".to_string()],
            triggers: Vec::new(),
            version: String::new(),
            direct_child: true,
        };
        let direct_overlap = validate_claims(&[agent.clone(), stream("md", false, &["*.md"])])
            .expect("distinct language ids validate");
        assert_eq!(
            direct_overlap.len(),
            1,
            "direct-child agent glob overlaps *.md on a direct child: {direct_overlap:?}"
        );
        let direct_disjoint =
            validate_claims(&[agent, stream("json", false, &[".opencode/agents/*/*"])])
                .expect("distinct language ids validate");
        assert!(
            direct_disjoint.is_empty(),
            "direct-child `*` never spans `/`, so no overlap: {direct_disjoint:?}"
        );
    }

    /// `parse_declared_stream` reads every declared claim field from a stream
    /// object: `language`, `globs`, `residual`, `triggers`, `version` and
    /// `direct-child`.
    #[test]
    fn parse_declared_stream_reads_every_field() {
        let value = serde_json::json!({
            "language": "agent",
            "residual": true,
            "globs": [".opencode/agents/*", "*.md"],
            "triggers": ["Cargo.toml", "go.mod"],
            "version": "0.31.0",
            "direct-child": true,
        });
        let parsed = parse_declared_stream(&value).expect("a language-bearing stream parses");
        assert_eq!(parsed.language, "agent");
        assert!(parsed.residual);
        assert_eq!(parsed.globs, vec![".opencode/agents/*", "*.md"]);
        assert_eq!(parsed.triggers, vec!["Cargo.toml", "go.mod"]);
        assert_eq!(parsed.version, "0.31.0");
        assert!(parsed.direct_child);
    }

    /// Absent optional fields default: `globs`/`triggers` to empty, `residual`/
    /// `direct-child` to false, and `version` to the empty string.
    #[test]
    fn parse_declared_stream_absent_fields_default_empty_and_false() {
        let value = serde_json::json!({ "language": "go" });
        let parsed = parse_declared_stream(&value).expect("a language-bearing stream parses");
        assert_eq!(parsed.language, "go");
        assert!(!parsed.residual);
        assert!(parsed.globs.is_empty(), "absent globs default empty");
        assert!(parsed.triggers.is_empty(), "absent triggers default empty");
        assert_eq!(parsed.version, "", "absent version defaults empty");
        assert!(!parsed.direct_child, "absent direct-child defaults false");
    }

    /// A stream object without the required `language` string does not parse.
    #[test]
    fn parse_declared_stream_requires_language() {
        assert!(parse_declared_stream(&serde_json::json!({})).is_none());
        assert!(
            parse_declared_stream(&serde_json::json!({ "language": 7 })).is_none(),
            "a non-string language is not a valid stream"
        );
    }

    /// The batch policy partitions a language list into contiguous chunks: every
    /// language appears exactly once, in source order, and no batch exceeds the
    /// effective bound (`bound == 0` is treated as `1`, a bound above the count
    /// yields one batch).
    #[test]
    fn frontend_batches_partition_languages_once_in_source_order_within_the_bound() {
        for (count, bound) in [
            (1usize, 1usize),
            (5, 1),
            (7, 3), // a prime count not divisible by the bound
            (12, 4),
            (6, 4),
            (3, 9), // bound > count
            (6, 0), // 0 is treated as 1
        ] {
            let languages = language_names(count);
            let batches = frontend_batches(&languages, bound);
            let flattened: Vec<String> = batches.iter().flatten().cloned().collect();
            assert_eq!(
                flattened, languages,
                "count={count} bound={bound}: batches do not reproduce the source order"
            );
            // Distinct names make the multiset check exact.
            let mut seen = std::collections::BTreeSet::new();
            for language in &flattened {
                assert!(
                    seen.insert(language.clone()),
                    "count={count} bound={bound}: {language} appears more than once"
                );
            }
            let effective = bound.max(1);
            for batch in &batches {
                assert!(
                    !batch.is_empty() && batch.len() <= effective,
                    "count={count} bound={bound}: a batch of {} is outside 1..={effective}",
                    batch.len()
                );
            }
            assert_eq!(
                batches.iter().map(Vec::len).sum::<usize>(),
                count,
                "count={count} bound={bound}: a language was lost or duplicated"
            );
        }
    }

    /// An empty language list yields no batches at all — never one empty batch,
    /// whatever the bound.
    #[test]
    fn frontend_batches_of_an_empty_language_list_are_empty() {
        for bound in [0usize, 1, 4, 99] {
            assert!(
                frontend_batches(&[], bound).is_empty(),
                "bound={bound}: an empty language list must yield no batches"
            );
        }
    }

    /// The absent override (`None`) falls to the machine-derived bound, which is
    /// always inside `1..=FRONTEND_POOL_MAX`; no CPU count is hard-coded, and
    /// the unit tier never touches the process environment.
    #[test]
    fn frontend_pool_bound_absent_uses_the_derived_bound_within_the_pool_ceiling() {
        let derived = frontend_pool_bound(None);
        assert!(
            (1..=FRONTEND_POOL_MAX).contains(&derived),
            "the derived bound {derived} is outside 1..={FRONTEND_POOL_MAX}"
        );
    }

    /// Every non-positive or unparseable override value falls back to the same
    /// machine-derived bound as an absent one: never a panic, never a zero
    /// bound.
    #[test]
    fn frontend_pool_bound_non_positive_or_unparseable_falls_back_to_the_derived_bound() {
        let derived = frontend_pool_bound(None);
        for value in ["abc", "", "0", "-3", "  ", "999999999999999999999999999999"] {
            let bound = frontend_pool_bound(Some(value));
            assert_eq!(bound, derived, "{value:?} must fall to the derived bound");
            assert!(bound >= 1, "{value:?} produced a zero bound");
        }
    }

    /// A positive override value is clamped into `1..=FRONTEND_POOL_MAX`: `1`
    /// stays `1`, `3` and `4` are inside the ceiling, and `99` caps at it.
    #[test]
    fn frontend_pool_bound_positive_values_clamp_into_the_pool_ceiling() {
        assert_eq!(frontend_pool_bound(Some("1")), 1);
        for value in ["3", "4", "99"] {
            let bound = frontend_pool_bound(Some(value));
            assert!(
                (1..=FRONTEND_POOL_MAX).contains(&bound),
                "{value:?} produced {bound}, outside 1..={FRONTEND_POOL_MAX}"
            );
        }
        assert_eq!(frontend_pool_bound(Some("4")), 4);
        assert_eq!(frontend_pool_bound(Some("99")), FRONTEND_POOL_MAX);
        assert_eq!(
            frontend_pool_bound(Some(" 4 ")),
            4,
            "surrounding whitespace is trimmed"
        );
    }

    /// The slots are materialised in the constructor's `languages` order, never
    /// insertion order: setting the third language first, then the first, then
    /// the second still yields `lang0, lang1, lang2`.
    #[test]
    fn ordered_spools_yield_streams_in_languages_order_not_insertion_order() {
        let languages = language_names(3);
        let mut spools = OrderedSpools::new(&languages);
        spools.set(&languages[2], Some(PathBuf::from("spool-lang2")));
        spools.set(&languages[0], Some(PathBuf::from("spool-lang0")));
        spools.set(&languages[1], Some(PathBuf::from("spool-lang1")));
        assert_streams(
            &spools,
            &expected_streams(
                &languages,
                &[
                    Some("spool-lang0"),
                    Some("spool-lang1"),
                    Some("spool-lang2"),
                ],
            ),
        );
    }

    /// Setting each language once yields exactly one stream per language — none
    /// duplicated, none missing — in `languages` order.
    #[test]
    fn ordered_spools_hold_exactly_one_stream_per_language() {
        let languages = language_names(5);
        let mut spools = OrderedSpools::new(&languages);
        for language in &languages {
            spools.set(language, Some(PathBuf::from(format!("spool-{language}"))));
        }
        let streams = spools.streams_owned();
        assert_eq!(
            streams.len(),
            languages.len(),
            "one set language must yield exactly one stream"
        );
        let names: Vec<&str> = spools.streams().map(|(language, _)| language).collect();
        let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len(), "a language stream repeated");
        assert_eq!(
            unique.len(),
            languages.len(),
            "a language stream is missing"
        );
        assert_streams(
            &spools,
            &expected_streams(
                &languages,
                &[
                    Some("spool-lang0"),
                    Some("spool-lang1"),
                    Some("spool-lang2"),
                    Some("spool-lang3"),
                    Some("spool-lang4"),
                ],
            ),
        );
    }

    /// A re-set of one language replaces that slot in place: the yield
    /// still holds exactly one entry for it, carrying the newer spool, with the
    /// count and the other languages unchanged — never an appended second copy.
    #[test]
    fn ordered_spools_set_replaces_a_language_slot_in_place() {
        let languages = language_names(3);
        let mut spools = OrderedSpools::new(&languages);
        for language in &languages {
            spools.set(language, Some(PathBuf::from(format!("stage1-{language}"))));
        }
        spools.set(&languages[1], Some(PathBuf::from("stage2-lang1")));
        assert_streams(
            &spools,
            &expected_streams(
                &languages,
                &[
                    Some("stage1-lang0"),
                    Some("stage2-lang1"),
                    Some("stage1-lang2"),
                ],
            ),
        );
        assert_eq!(
            spools.streams_owned().len(),
            languages.len(),
            "a re-set language must not contribute a second stream"
        );
    }

    /// `set(None)` clears just that language's slot — no entry for it — leaving
    /// the other streams and the overall order intact.
    #[test]
    fn ordered_spools_set_none_clears_only_that_language() {
        let languages = language_names(3);
        let mut spools = OrderedSpools::new(&languages);
        for language in &languages {
            spools.set(language, Some(PathBuf::from(format!("spool-{language}"))));
        }
        spools.set(&languages[1], None);
        assert_streams(
            &spools,
            &expected_streams(
                &languages,
                &[Some("spool-lang0"), None, Some("spool-lang2")],
            ),
        );
    }

    /// A language whose slot was never set is absent from the materialisation,
    /// while the present streams still follow `languages` order.
    #[test]
    fn ordered_spools_omit_never_set_languages_in_languages_order() {
        let languages = language_names(4);
        let mut spools = OrderedSpools::new(&languages);
        spools.set(&languages[3], Some(PathBuf::from("spool-lang3")));
        spools.set(&languages[0], Some(PathBuf::from("spool-lang0")));
        assert_streams(
            &spools,
            &expected_streams(
                &languages,
                &[Some("spool-lang0"), None, None, Some("spool-lang3")],
            ),
        );
    }
}
