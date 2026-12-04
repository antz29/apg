use super::*;

mod unit {
    use super::super::gitignore::Gitignore;
    use super::*;

    /// The shared build-output
    /// exclusion predicate rejects every `.git/**` and `target/**` path
    /// (the observed self-ingestion offenders: the Go build cache under
    /// `.git/apg/facts` and the TS/staged frontends under `target/`) and
    /// accepts ordinary source — `.gitignore`, `targets/` and a
    /// `target_file` name are NOT build-output trees.
    #[test]
    fn build_output_predicate_rejects_git_and_target_trees() {
        for p in [
            ".git/apg/facts/go/key/53/abc-d",
            "/abs/repo/.git/index",
            "target/debug/frontends/tsfrontend/scanner.mjs",
            "/abs/repo/target/debug/x.rs",
            "nested/target/out.rs",
            "src\\.git\\x.go",
        ] {
            assert!(is_build_output_path(p), "{p} must be a build-output path");
        }
        for p in [
            "src/main.rs",
            "a/a.go",
            "targets/release.rs",
            "src/target_file.go",
            ".gitignore",
            "docs/.gitkeep",
            "",
        ] {
            assert!(!is_build_output_path(p), "{p} must stay authored source");
        }
    }

    /// A COBOL file is `test` under a
    /// test/tests segment or a test filename marker (matched
    /// case-insensitively), `generated` under gen/generated, `external` under
    /// vendor/third_party/thirdparty, and `src` otherwise (copybooks included).
    #[test]
    fn cobol_code_type_follows_segments_and_filename_markers() {
        for p in [
            "tests/payroll.cbl",
            "src/test/payroll.cob",
            "src/test_payroll.cbl",
            "src/Test_Payroll.CBL",
            "src/payroll_test.cbl",
            "src/payroll-test.cob",
            "src/payroll_TEST.cbl",
        ] {
            assert_eq!(builtin_code_type(p, "cobol"), "test", "{p} must be test");
        }
        for p in ["gen/payroll.cbl", "src/generated/payroll.cob"] {
            assert_eq!(
                builtin_code_type(p, "cobol"),
                "generated",
                "{p} must be generated"
            );
        }
        for p in [
            "vendor/lib/payroll.cbl",
            "third_party/payroll.cob",
            "thirdparty/payroll.cbl",
        ] {
            assert_eq!(
                builtin_code_type(p, "cobol"),
                "external",
                "{p} must be external"
            );
        }
        for p in [
            "src/payroll.cbl",
            "src/copy/PAYROLL.cpy",
            "src/contest.cbl",
            "src/testing.cbl",
            "src/latest-payroll.cbl",
        ] {
            assert_eq!(builtin_code_type(p, "cobol"), "src", "{p} must be src");
        }
    }

    /// A SQL file's code type follows path
    /// segments only — test/tests → `test`, gen/generated/obj (SSDT build
    /// output) → `generated`, vendor/third_party/thirdparty → `external` —
    /// with no filename marker, and a test segment wins over obj.
    #[test]
    fn sql_code_type_follows_path_segments() {
        for (p, want) in [
            ("db/test/a.sql", "test"),
            ("tests/b.sql", "test"),
            ("Db/obj/test/x.sql", "test"),
            ("gen/c.sql", "generated"),
            ("generated/d.sql", "generated"),
            ("Db/obj/Debug/e.sql", "generated"),
            ("vendor/f.sql", "external"),
            ("third_party/g.sql", "external"),
            ("thirdparty/h.sql", "external"),
            ("test_x.sql", "src"),
            ("x_test.sql", "src"),
            ("Tables/Orders.sql", "src"),
        ] {
            assert_eq!(builtin_code_type(p, "sql"), want, "{p} must be {want}");
            assert_eq!(
                classify_code_type(p, "sql.x", "sql", None),
                want,
                "{p} must classify as {want}"
            );
        }
    }

    /// A PowerShell file's code type
    /// follows directory segments and the Pester `*.Tests.ps1` filename,
    /// case-insensitively; a segment check never matches the filename itself.
    #[test]
    fn ps_code_type_follows_segments_and_pester_filename() {
        for (p, want) in [
            ("Build.Tests.ps1", "test"),
            ("src/x/Mod.TESTS.PS1", "test"),
            ("test/a.ps1", "test"),
            ("Tests/b.psm1", "test"),
            ("a/TEST/c.psd1", "test"),
            ("gen/a.ps1", "generated"),
            ("Generated/b.psm1", "generated"),
            ("vendor/a.ps1", "external"),
            ("Third_Party/b.ps1", "external"),
            ("thirdparty/c.psd1", "external"),
            ("a.ps1", "src"),
            ("src/Tester.ps1", "src"),
            ("Mod.Tests.psm1", "src"),
            ("contest/a.ps1", "src"),
            ("test.ps1", "src"),
            ("vendor.psm1", "src"),
        ] {
            assert_eq!(builtin_code_type(p, "ps"), want, "{p} must be {want}");
        }
    }

    /// A Terraform file's code type
    /// follows directory segments and the `.tftest.hcl`/`.tofutest.hcl`
    /// filename, case-insensitively; `.terraform` (downloaded modules,
    /// providers and state) is external, and a segment check never matches the
    /// filename itself.
    #[test]
    fn terraform_code_type_follows_segments_and_test_filenames() {
        for (p, want) in [
            ("x.tftest.hcl", "test"),
            ("x.tofutest.hcl", "test"),
            ("src/x/Mod.TFTEST.HCL", "test"),
            ("test/a.tf", "test"),
            ("Tests/b.tf", "test"),
            ("a/TEST/c.tfvars", "test"),
            ("gen/a.tf", "generated"),
            ("Generated/b.tf.json", "generated"),
            ("a/generated/c.tofu", "generated"),
            ("vendor/a.tf", "external"),
            ("Vendor/a.tf", "external"),
            ("Third_Party/b.tf", "external"),
            ("thirdparty/c.tfvars", "external"),
            (".terraform/modules/m/main.tf", "external"),
            ("main.tf", "src"),
            ("a.tfvars", "src"),
            ("src/x.tofu", "src"),
            ("test.tf", "src"),
            ("contest/a.tf", "src"),
            ("vendor.tf", "src"),
        ] {
            assert_eq!(
                builtin_code_type(p, "terraform"),
                want,
                "{p} must be {want}"
            );
        }
    }

    /// A Bicep file's code type follows directory segments,
    /// case-insensitively; there is no test-filename marker, so only a
    /// `test`/`tests` segment marks a test, `.terraform` (downloaded modules,
    /// providers and state) is external, and a segment check never matches the
    /// filename itself.
    #[test]
    fn bicep_code_type_follows_segments() {
        for (p, want) in [
            ("test/a.bicep", "test"),
            ("Tests/b.bicep", "test"),
            ("a/TEST/c.bicepparam", "test"),
            ("gen/a.bicep", "generated"),
            ("Generated/b.bicepparam", "generated"),
            ("a/generated/c.bicep", "generated"),
            ("vendor/a.bicep", "external"),
            ("Third_Party/b.bicep", "external"),
            ("thirdparty/c.bicepparam", "external"),
            (".terraform/modules/m/main.bicep", "external"),
            ("main.bicep", "src"),
            ("prod.bicepparam", "src"),
            ("test.bicep", "src"),
            ("contest/a.bicep", "src"),
            ("vendor.bicep", "src"),
            ("TEST/a.BICEP", "test"),
            ("Vendor/b.BICEP", "external"),
        ] {
            assert_eq!(builtin_code_type(p, "bicep"), want, "{p} must be {want}");
        }
    }

    /// With a config present, a STRUCTURAL
    /// record takes the config's structural `code_type` (default `config`)
    /// instead of falling through to `default`; `md` keeps its built-in
    /// `docs` classification; a configured `code_type` overrides the non-md
    /// default; and a code record is unchanged. An `agent` definition is a
    /// Markdown document, so it takes the
    /// same `docs` classification as `md` under a default config and under a
    /// config whose `structural.code_type` is set.
    #[test]
    fn structural_streams_take_the_configured_code_type() {
        let default_cfg = ApgConfig {
            default: "src".to_string(),
            types: Vec::new(),
            structural: Some(StructuralScope::default()),
            cache: None,
            ignore: vec![],
        };
        for lang in [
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
                classify_code_type("a/file", "a/file", lang, Some(&default_cfg)),
                "config",
                "{lang} must default to `config`"
            );
        }
        assert_eq!(
            classify_code_type("AGENTS.md", "md.AGENTS.md", "md", Some(&default_cfg)),
            "docs",
            "Markdown keeps its built-in docs classification"
        );
        assert_eq!(
            classify_code_type(
                ".opencode/agents/implementer.md",
                ".opencode/agents/implementer.md",
                "agent",
                Some(&default_cfg)
            ),
            "docs",
            "an agent definition classifies like Markdown"
        );

        // A configured structural code_type overrides the non-md default,
        // but Markdown still keeps `docs`.
        let custom = ApgConfig {
            default: "src".to_string(),
            types: Vec::new(),
            structural: Some(StructuralScope {
                include: Vec::new(),
                exclude: Vec::new(),
                code_type: Some("cfg".to_string()),
            }),
            cache: None,
            ignore: vec![],
        };
        assert_eq!(
            classify_code_type("ci.yml", "yaml.ci.yml", "yaml", Some(&custom)),
            "cfg"
        );
        assert_eq!(
            classify_code_type("AGENTS.md", "md.AGENTS.md", "md", Some(&custom)),
            "docs"
        );
        assert_eq!(
            classify_code_type(
                ".opencode/agents/implementer.md",
                ".opencode/agents/implementer.md",
                "agent",
                Some(&custom)
            ),
            "docs",
            "the structural override leaves agent definitions `docs`"
        );

        // A code stream is unchanged: it still falls through to `default`,
        // and with no config the built-in classifier is consulted.
        assert_eq!(
            classify_code_type("src/a.rs", "rust.a", "rust", Some(&custom)),
            "src"
        );
        assert_eq!(
            classify_code_type("src/a.rs", "rust.a", "rust", None),
            "src"
        );
    }

    /// A `context` section this crate does not declare (the navigator's
    /// context-budget policy) must not be rejected or reinterpreted: `ApgConfig`
    /// carries no `deny_unknown_fields`, so the config still loads with every
    /// known section intact and `classify_code_type` returns the same
    /// `code_type` for every kind of record, with or without the section.
    #[test]
    fn unknown_context_section_cannot_change_code_type() {
        let base = r#"{
            "default": "src",
            "types": [
                { "name": "test", "globs": ["**/tests.rs"] },
                { "name": "external", "globs": ["vendor/**"] }
            ],
            "structural": { "include": [], "exclude": [], "code_type": "cfg" },
            "cache": { "project-start": "auto" }
        }"#;
        let with_context = r#"{
            "default": "src",
            "types": [
                { "name": "test", "globs": ["**/tests.rs"] },
                { "name": "external", "globs": ["vendor/**"] }
            ],
            "structural": { "include": [], "exclude": [], "code_type": "cfg" },
            "cache": { "project-start": "auto" },
            "context": {
                "pauseAtPercent": 40,
                "hardAtPercent": 60,
                "rearmBelowPercent": 10,
                "floorTokens": 4000,
                "enforce": "watchdog",
                "agents": ["codebase-navigator"],
                "replaceMode": "handover-plus-tail",
                "handover": { "maxChars": 6000, "scratch": ".scratch" }
            }
        }"#;

        let without: ApgConfig = serde_json::from_str(base).expect("the base config deserializes");
        let with: ApgConfig = serde_json::from_str(with_context)
            .expect("a config carrying the unknown context section deserializes");

        // The unknown section is ignored, not folded into a known field.
        assert_eq!(with.default, without.default);
        assert_eq!(with.types.len(), without.types.len());
        for (a, b) in with.types.iter().zip(&without.types) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.globs, b.globs);
            assert_eq!(a.names, b.names);
        }
        assert_eq!(
            with.structural.as_ref().and_then(|s| s.code_type.clone()),
            without
                .structural
                .as_ref()
                .and_then(|s| s.code_type.clone())
        );
        assert_eq!(
            with.cache.as_ref().and_then(|c| c.project_start.clone()),
            without.cache.as_ref().and_then(|c| c.project_start.clone())
        );

        for (path, fqn, language) in [
            // A path matching a `types` glob.
            ("src/tests.rs", "rust.apg.tests", "rust"),
            // A code path matching no rule (config `default`).
            ("src/main.rs", "rust.apg.main", "rust"),
            // A `types` glob in a different rule.
            ("vendor/lib.rs", "rust.lib", "rust"),
            // A non-Markdown structural stream (configured structural type).
            ("config.yml", "yaml.config.yml", "yaml"),
            // Markdown keeps its built-in docs classification.
            ("README.md", "md.README.md", "md"),
            // An agent definition classifies like Markdown.
            (
                ".opencode/agents/codebase-navigator.md",
                "agent.codebase-navigator",
                "agent",
            ),
        ] {
            assert_eq!(
                classify_code_type(path, fqn, language, Some(&with)),
                classify_code_type(path, fqn, language, Some(&without)),
                "{path} ({language}) must classify identically with and without the context section"
            );
        }

        // The built-in classifier is untouched for a config-free record.
        assert_eq!(
            classify_code_type("src/main.rs", "rust.apg.main", "rust", None),
            "src"
        );
    }

    /// The gitignore `*`, `?` and `[...]` globs: `*` and `?` stop at `/`, a
    /// class matches one member (ranges and a leading `!` negation included),
    /// and a slash-free entry matches the final component at any depth.
    #[test]
    fn gitignore_star_question_and_class_globs_match() {
        let star = Gitignore::parse(&["*.log"]);
        assert!(star.is_ignored("x.log"));
        assert!(star.is_ignored("deep/dir/x.log"));
        assert!(!star.is_ignored("x.log.bak"));

        let question = Gitignore::parse(&["file?.txt"]);
        assert!(question.is_ignored("file1.txt"));
        assert!(question.is_ignored("a/fileX.txt"));
        assert!(!question.is_ignored("file12.txt"));

        let class = Gitignore::parse(&["[abc].txt", "[0-9].dat", "[!abc].log"]);
        assert!(class.is_ignored("a.txt"));
        assert!(!class.is_ignored("d.txt"));
        assert!(class.is_ignored("5.dat"));
        assert!(!class.is_ignored("x.dat"));
        assert!(class.is_ignored("d.log"));
        assert!(!class.is_ignored("a.log"));
    }

    /// Blank lines and `#` comments carry no pattern: `Pattern::parse` drops
    /// them, so a list of only those entries is the empty matcher, and a
    /// commented-out entry never excludes anything.
    #[test]
    fn gitignore_blank_lines_and_comments_are_dropped() {
        let comments = Gitignore::parse(&["", "   ", "# a comment", "#*.log"]);
        assert_eq!(comments, Gitignore::default());
        assert!(!comments.is_ignored("x.log"));
        assert!(!comments.is_ignored("#.log"));

        let commented_out = Gitignore::parse(&["# build/", "", "build/"]);
        assert_eq!(commented_out, Gitignore::parse(&["build/"]));
        assert!(commented_out.is_ignored("build/x.rs"));
    }

    /// A single-segment `*`/`?` wildcard never crosses `/`, even in an
    /// anchored entry, while a slash-free entry still matches its final
    /// component at any depth.
    #[test]
    fn gitignore_single_segment_wildcards_stop_at_slash() {
        let star = Gitignore::parse(&["/a*b"]);
        assert!(star.is_ignored("axb"));
        assert!(!star.is_ignored("a/b"));
        assert!(!star.is_ignored("a/x/b"));

        let question = Gitignore::parse(&["/a?b"]);
        assert!(question.is_ignored("axb"));
        assert!(!question.is_ignored("a/b"));

        // The slash-free form still matches the final component at any depth.
        assert!(Gitignore::parse(&["x*y"]).is_ignored("deep/dir/xay"));
    }

    /// `**` spans directories only as a whole segment: a leading `**/` matches
    /// zero or more leading directories, a trailing `**` everything beneath,
    /// and an internal `**/` any run of intermediate directories.
    #[test]
    fn gitignore_double_star_spans_directories() {
        let leading = Gitignore::parse(&["**/foo"]);
        assert!(leading.is_ignored("foo"));
        assert!(leading.is_ignored("a/b/foo"));
        assert!(!leading.is_ignored("foobar"));

        let trailing = Gitignore::parse(&["docs/**"]);
        assert!(trailing.is_ignored("docs/a"));
        assert!(trailing.is_ignored("docs/a/b.rs"));
        assert!(!trailing.is_ignored("notdocs/a"));
        // `docs/**` covers what lies beneath `docs/`, not `docs` itself.
        assert!(!trailing.is_ignored("docs/"));

        let internal = Gitignore::parse(&["a/**/b"]);
        assert!(internal.is_ignored("a/b"));
        assert!(internal.is_ignored("a/x/y/b"));
        assert!(!internal.is_ignored("a/x/y/c"));
    }

    /// A trailing `/` makes an entry directory-only: it matches a directory
    /// path (one carrying a trailing `/`, or a component of a deeper path) and
    /// everything beneath, but the convention treats a path without a trailing
    /// `/` as a file, so the bare name is not matched.
    #[test]
    fn gitignore_trailing_slash_matches_directories_only() {
        let dir = Gitignore::parse(&["logs/"]);
        assert!(dir.is_ignored("logs/"));
        assert!(dir.is_ignored("logs/x.log"));
        assert!(!dir.is_ignored("logs"));
        // A slash-free directory entry still matches at any depth.
        assert!(dir.is_ignored("a/logs/y.log"));
    }

    /// Negation: a leading `!` re-includes, and the last matching entry decides
    /// whichever way it points.
    #[test]
    fn gitignore_negation_uses_the_last_match() {
        let reinclude = Gitignore::parse(&["*.log", "!keep.log"]);
        assert!(reinclude.is_ignored("x.log"));
        assert!(!reinclude.is_ignored("keep.log"));
        assert!(!reinclude.is_ignored("sub/keep.log"));

        // A later non-negated entry wins over an earlier `!` entry.
        let exclude = Gitignore::parse(&["!keep.log", "*.log"]);
        assert!(exclude.is_ignored("keep.log"));

        // A later negated entry wins over an earlier exclusion.
        let last_negates = Gitignore::parse(&["keep.log", "!keep.log"]);
        assert!(!last_negates.is_ignored("keep.log"));
    }

    /// A leading `/` anchors an entry to the identity base, while a slash-free
    /// entry matches its final component at any depth.
    #[test]
    fn gitignore_leading_slash_anchors_and_slashless_matches_any_depth() {
        let anchored = Gitignore::parse(&["/root.txt", "/docs/x"]);
        assert!(anchored.is_ignored("root.txt"));
        assert!(!anchored.is_ignored("sub/root.txt"));
        assert!(anchored.is_ignored("docs/x"));
        assert!(!anchored.is_ignored("sub/docs/x"));

        let any_depth = Gitignore::parse(&["root.txt", "node_modules"]);
        assert!(any_depth.is_ignored("root.txt"));
        assert!(any_depth.is_ignored("sub/root.txt"));
        assert!(any_depth.is_ignored("node_modules"));
        assert!(any_depth.is_ignored("a/b/node_modules"));
        assert!(!any_depth.is_ignored("a/node_modules_extra"));
    }

    /// An excluded directory stays excluded: a later negation naming a path
    /// inside it cannot re-open the directory (nor anything beneath it).
    #[test]
    fn gitignore_excluded_directory_is_not_reopened() {
        let gi = Gitignore::parse(&["build/", "!build/keep.rs"]);
        assert!(gi.is_ignored("build/keep.rs"));
        assert!(gi.is_ignored("build/sub/keep.rs"));
        // The negation still applies outside the excluded directory.
        assert!(!gi.is_ignored("keep.rs"));
    }

    /// A backslash escapes the next character: a literal `*`, a literal
    /// leading `!` (not a negation), and an escaped trailing space.
    #[test]
    fn gitignore_backslash_escapes_next_character() {
        let glob = Gitignore::parse(&["foo\\*bar"]);
        assert!(glob.is_ignored("foo*bar"));
        assert!(!glob.is_ignored("fooXbar"));

        let bang = Gitignore::parse(&["\\!important"]);
        assert!(bang.is_ignored("!important"));

        let space = Gitignore::parse(&["trailing\\ "]);
        assert!(space.is_ignored("trailing "));
        assert!(!space.is_ignored("trailing"));
    }

    /// The additive `ignore` config key: an absent key deserializes to an empty
    /// list that excludes nothing, and a present list round-trips into the
    /// matcher. Pure `serde_json::from_str` — no filesystem.
    #[test]
    fn config_ignore_key_is_additive_and_round_trips() {
        let absent: ApgConfig = serde_json::from_str(r#"{"default": "src", "types": []}"#)
            .expect("a config without `ignore` deserializes");
        assert!(absent.ignore.is_empty());
        assert!(!Gitignore::parse(absent.ignore.as_slice()).is_ignored("target/x.rs"));

        let present_json =
            r#"{"default": "src", "types": [], "ignore": ["target/", "*.tmp", "!keep.tmp"]}"#;
        let present: ApgConfig =
            serde_json::from_str(present_json).expect("a config with `ignore` deserializes");
        assert_eq!(present.ignore, ["target/", "*.tmp", "!keep.tmp"]);
        let matcher = Gitignore::parse(present.ignore.as_slice());
        assert!(matcher.is_ignored("target/debug/x"));
        assert!(matcher.is_ignored("a.tmp"));
        assert!(!matcher.is_ignored("keep.tmp"));
        assert!(!matcher.is_ignored("src/main.rs"));
    }
}
