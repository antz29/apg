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

    /// The per-language spawn verdict is a pure decision table over the
    /// language's target set and the warm-complete flag: a warm-complete hit
    /// skips every language, a target language spawns, an unchanged language
    /// skips, and a present-file language spawns on a first or forced scan
    /// (the caller passes `present_languages` as the target set). The `js`
    /// bucket compares as `ts`, so a `js` scan and a `ts` target name the same
    /// language.
    #[test]
    fn spawn_verdict_is_a_pure_decision_table() {
        use std::collections::BTreeSet;
        let set = |languages: &[&str]| -> BTreeSet<String> {
            languages.iter().map(|l| l.to_string()).collect()
        };

        let targets = set(&["rust"]);
        // Warm-complete skips every language, target or not.
        for language in ["rust", "go", "ts", "misc"] {
            assert!(
                !should_spawn_language(language, &targets, true),
                "a warm-complete hit is a reuse, not a scan: {language} must not spawn"
            );
        }
        // A language in the target set spawns.
        assert!(
            should_spawn_language("rust", &targets, false),
            "a target language spawns on a changed-tree scan"
        );
        // An unchanged language outside the target set skips.
        assert!(
            !should_spawn_language("go", &targets, false),
            "an unchanged language is skipped"
        );
        // The bucket compares `js` as `ts`, so a `ts` target spawns a `js` scan
        // and a `js` scan is unchanged against a non-ts target set.
        assert!(
            should_spawn_language("js", &set(&["ts"]), false),
            "a js scan lands in the ts bucket"
        );
        assert!(
            !should_spawn_language("js", &targets, false),
            "a js scan is unchanged when ts is not a target"
        );
        // A present-file language spawns on a first or forced scan: the caller
        // passes `present_languages` as the target set, with no files read.
        let present: Vec<String> = ["src/main.rs", "src/app.js"]
            .iter()
            .map(|p| p.to_string())
            .collect();
        let present_targets = present_languages(present.iter());
        assert!(
            should_spawn_language("rust", &present_targets, false),
            "a present-file language spawns on a first or forced scan"
        );
        assert!(
            should_spawn_language("ts", &present_targets, false),
            "a present `.js` file selects the ts bucket, so ts spawns"
        );
        assert!(
            !should_spawn_language("go", &present_targets, false),
            "a language with no present file skips on a first or forced scan"
        );
        assert!(
            !should_spawn_language("rust", &present_targets, true),
            "a warm-complete hit still skips a present-file language"
        );
    }

    /// The changed and present language sets union the manifest claim: a
    /// changed/removed path set maps each path through `language_of` plus
    /// `manifest_language`, bucketed by `language_bucket`, and the present-file
    /// set maps the same way for a first or forced scan. A manifest selects both
    /// its claimed frontend's language and its own structural stream, an
    /// ordinary path only its `language_of` stream, and an unclaimed path stays
    /// residual.
    #[test]
    fn changed_and_present_languages_union_claims() {
        use std::collections::BTreeSet;
        let set =
            |paths: &[&str]| -> BTreeSet<String> { paths.iter().map(|p| p.to_string()).collect() };
        let expect = |languages: &[&str]| -> BTreeSet<String> {
            languages.iter().map(|l| l.to_string()).collect()
        };

        // A changed or removed path set maps every path through `language_of`
        // plus the manifest claim, bucketed and deduplicated.
        let paths = set(&[
            "src/main.go",
            "go.mod",
            "go.work",
            "Cargo.toml",
            "web/package.json",
            "App.sln",
            "App.csproj",
            "Db.sqlproj",
            "src/app.js",
            "removed/old.py",
            "x.unknown",
        ]);
        let expected = expect(&[
            "go", "misc", "toml", "rust", "json", "ts", "sln", "csharp", "xml", "sql", "py",
        ]);
        assert_eq!(changed_languages(&paths), expected);

        // The present-file set maps the same way for a first or forced scan.
        assert_eq!(present_languages(paths.iter()), expected);

        // Each manifest claim is additive beside its `language_of` stream.
        assert_eq!(
            changed_languages(&set(&["go.mod"])),
            expect(&["go", "misc"])
        );
        assert_eq!(
            changed_languages(&set(&["Cargo.toml"])),
            expect(&["rust", "toml"])
        );
        assert_eq!(
            changed_languages(&set(&["package.json"])),
            expect(&["ts", "json"])
        );
        assert_eq!(
            changed_languages(&set(&["App.sln"])),
            expect(&["csharp", "sln"])
        );
        assert_eq!(
            changed_languages(&set(&["App.csproj"])),
            expect(&["csharp", "xml"])
        );
        assert_eq!(
            changed_languages(&set(&["Db.sqlproj"])),
            expect(&["sql", "xml"])
        );

        // An ordinary path selects only its `language_of` language, a `.js`
        // path lands in the `ts` bucket, and an unclaimed path stays residual.
        assert_eq!(changed_languages(&set(&["src/main.rs"])), expect(&["rust"]));
        assert_eq!(changed_languages(&set(&["src/app.js"])), expect(&["ts"]));
        assert_eq!(changed_languages(&set(&["x.unknown"])), expect(&["misc"]));

        // A removed path selects the same language as the file when present.
        assert_eq!(
            changed_languages(&set(&["old/removed.py"])),
            expect(&["py"])
        );

        // An empty path set selects no language at all.
        let empty = BTreeSet::new();
        assert!(changed_languages(&empty).is_empty());
        assert!(present_languages(empty.iter()).is_empty());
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

    /// A stage-2 re-set of one language replaces that slot in place: the yield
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
