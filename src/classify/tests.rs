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
                classify_code_type(p, "sql"),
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

    /// The built-in classification of the bundled structural streams: the
    /// non-Markdown structural formats classify `config`; Markdown keeps its
    /// built-in `docs` classification; and an `agent` definition is a Markdown
    /// document, so it also classifies `docs`. A code stream keeps its built-in
    /// classification.
    #[test]
    fn structural_streams_take_the_configured_code_type() {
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
                classify_code_type("a/file", lang),
                "config",
                "{lang} must classify `config`"
            );
        }
        assert_eq!(
            classify_code_type("AGENTS.md", "md"),
            "docs",
            "Markdown keeps its built-in docs classification"
        );
        assert_eq!(
            classify_code_type(".opencode/agents/implementer.md", "agent"),
            "docs",
            "an agent definition classifies like Markdown"
        );
        // A code stream keeps its built-in classification.
        assert_eq!(classify_code_type("src/a.rs", "rust"), "src");
    }

    /// A `context` section this crate does not declare (the navigator's
    /// context-budget policy) must not be rejected or reinterpreted: `ApgConfig`
    /// carries no `deny_unknown_fields`, so the config still loads with its
    /// `cache`/`ignore` shape intact, and the built-in `classify_code_type`
    /// returns the same `code_type` for every kind of record whatever the loaded
    /// config — the unknown section and any legacy `default`/`types`/`structural`
    /// keys are ignored.
    #[test]
    fn unknown_context_section_cannot_change_code_type() {
        let base = r#"{
            "cache": { "project-start": "auto" },
            "ignore": ["target/"]
        }"#;
        let with_context = r#"{
            "cache": { "project-start": "auto" },
            "ignore": ["target/"],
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
        assert_eq!(
            with.cache.as_ref().and_then(|c| c.project_start.clone()),
            without.cache.as_ref().and_then(|c| c.project_start.clone())
        );
        assert_eq!(with.ignore, without.ignore);

        // The built-in classifier is the same with or without the section, and
        // matches a config-free record exactly.
        for (path, language, want) in [
            ("src/tests.rs", "rust", "test"),
            ("src/main.rs", "rust", "src"),
            ("vendor/lib.rs", "rust", "external"),
            ("config.yml", "yaml", "config"),
            ("README.md", "md", "docs"),
            (".opencode/agents/codebase-navigator.md", "agent", "docs"),
        ] {
            assert_eq!(
                classify_code_type(path, language),
                want,
                "{path} ({language}) must classify {want} with or without the context section"
            );
        }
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

    /// [`matches_glob`] takes everything but `*` and `?` literally and
    /// compares case-sensitively: an exact string matches, while a case change,
    /// a differing character, a different length and a regex-flavoured `.`
    /// (which is an ordinary character here) do not.
    #[test]
    fn matches_glob_is_literal_exact_and_case_sensitive() {
        for (pattern, path) in [("src/main.rs", "src/main.rs"), ("a.b", "a.b"), ("é", "é")] {
            assert!(matches_glob(pattern, path), "{pattern} must match {path}");
        }
        for (pattern, path) in [
            ("src/main.rs", "src/Main.rs"),
            ("src/main.rs", "src/main.rss"),
            ("src/main.rs", "src/main.r"),
            ("a.b", "axb"),
            ("é", "e"),
            ("abc", "abcd"),
        ] {
            assert!(
                !matches_glob(pattern, path),
                "{pattern} must not match {path}"
            );
        }
    }

    /// In [`matches_glob`] `*` spans any run including `/` (the whole remainder
    /// of a path, so `src/*` reaches a nested file) and matches the empty run;
    /// a mismatching tail still fails.
    #[test]
    fn matches_glob_star_spans_slash_and_matches_the_empty_run() {
        for (pattern, path) in [
            ("src/*.rs", "src/a/b.rs"),
            ("src/*.rs", "src/main.rs"),
            ("*.rs", "a/b/c.rs"),
            ("a*b", "ab"),
            ("a*b", "ax/yb"),
            ("a*", "a"),
            ("src/*", "src/a/b.rs"),
            ("*", ""),
        ] {
            assert!(matches_glob(pattern, path), "{pattern} must match {path}");
        }
        for (pattern, path) in [
            ("src/*.rs", "src/a/b.txt"),
            ("src/*.rs", "src2/a.rs"),
            ("a*b", ""),
        ] {
            assert!(
                !matches_glob(pattern, path),
                "{pattern} must not match {path}"
            );
        }
    }

    /// In [`matches_glob`] `?` matches exactly one character — a multi-byte
    /// UTF-8 scalar counts as one — and never zero characters or part of a
    /// character.
    #[test]
    fn matches_glob_question_matches_one_character_including_multibyte() {
        for (pattern, path) in [
            ("?at", "cat"),
            ("?", "a"),
            ("?", "é"),
            ("?", "🦀"),
            ("??", "éa"),
            ("a?c", "aéc"),
            ("?é", "éé"),
        ] {
            assert!(matches_glob(pattern, path), "{pattern} must match {path}");
        }
        for (pattern, path) in [
            ("?at", "at"),
            ("?at", "coat"),
            ("?", ""),
            ("??", "é"),
            ("a?c", "ac"),
            ("a?c", "aëéc"),
        ] {
            assert!(
                !matches_glob(pattern, path),
                "{pattern} must not match {path}"
            );
        }
    }

    /// [`matches_glob`] backtracks across multiple stars: `a*b*c` matches at
    /// any split, consecutive stars behave like one, and a later required
    /// literal that never appears fails rather than falsely matching.
    #[test]
    fn matches_glob_stars_backtrack_across_later_stars() {
        for (pattern, path) in [
            ("a*b*c", "aXXbYYc"),
            ("a*b*c", "abc"),
            ("a*b*c", "aYYcbZZc"),
            ("**", "a/b"),
            ("a**b", "ab"),
            ("a**b", "a/x/b"),
            ("*a*b", "xxaxxb"),
        ] {
            assert!(matches_glob(pattern, path), "{pattern} must match {path}");
        }
        for (pattern, path) in [
            ("a*b*c", "aXXbYY"),
            ("a*b*c", "aXXbYYcZ"),
            ("a**b", "a/x/c"),
            ("*a*b", "xxaxxc"),
        ] {
            assert!(
                !matches_glob(pattern, path),
                "{pattern} must not match {path}"
            );
        }
    }

    /// Empty and degenerate [`matches_glob`] patterns: the empty pattern
    /// matches only the empty path, a lone `*` (and any run of stars) matches
    /// everything including the empty run, a `?` never matches zero
    /// characters, and a trailing star is absorbed.
    #[test]
    fn matches_glob_empty_and_star_only_edges() {
        assert!(matches_glob("", ""));
        assert!(!matches_glob("", "a"));
        assert!(!matches_glob("", "/"));
        assert!(matches_glob("*", ""));
        assert!(matches_glob("*", "a/b/c"));
        assert!(matches_glob("**", ""));
        assert!(matches_glob("***", "a"));
        assert!(matches_glob("*?", "a"));
        assert!(!matches_glob("*?", ""));
        assert!(matches_glob("a*", "abc"));
        assert!(matches_glob("a*", "a"));
        assert!(!matches_glob("a*", ""));
        assert!(matches_glob("*a", "a"));
        assert!(!matches_glob("*a", ""));
    }

    /// [`matches_glob`] reads a simple glob, not gitignore syntax: `/` is an
    /// ordinary character (no anchoring), `!` is literal (no negation) and
    /// `[...]` is literal (no character class), so only `*` and `?` are
    /// special.
    #[test]
    fn matches_glob_reads_glob_syntax_not_gitignore() {
        assert!(matches_glob("/x", "/x"));
        assert!(!matches_glob("/x", "x"));
        assert!(matches_glob("!keep.log", "!keep.log"));
        assert!(!matches_glob("!keep.log", "keep.log"));
        assert!(matches_glob("[abc].txt", "[abc].txt"));
        assert!(!matches_glob("[abc].txt", "a.txt"));
        assert!(matches_glob("^a$", "^a$"));
        assert!(!matches_glob("^a$", "a"));
    }

    /// [`matches_claim_glob`] with `direct_child` true keeps `*` inside one
    /// path segment — never across `/` — while `?` still matches one
    /// character; with `direct_child` false `*` spans `/` as in
    /// [`matches_glob`].
    #[test]
    fn matches_claim_glob_direct_child_star_stays_in_one_segment() {
        for (pattern, path) in [
            (".opencode/agents/*", ".opencode/agents/a.md"),
            (".opencode/agents/*", ".opencode/agents/a"),
            (".opencode/agents/*", ".opencode/agents/"),
            ("src/*", "src/main.rs"),
            ("?at", "cat"),
            ("?", "é"),
            ("a?c", "aéc"),
        ] {
            assert!(
                matches_claim_glob(pattern, path, true),
                "{pattern} must match {path} with direct_child"
            );
        }
        for (pattern, path) in [
            (".opencode/agents/*", ".opencode/agents/nested/x.md"),
            ("src/*.rs", "src/a/b.rs"),
            ("a*b", "ax/yb"),
            ("*", "a/b"),
            ("?at", "at"),
            ("?", ""),
        ] {
            assert!(
                !matches_claim_glob(pattern, path, true),
                "{pattern} must not match {path} with direct_child"
            );
        }
        for (pattern, path) in [
            (".opencode/agents/*", ".opencode/agents/nested/x.md"),
            ("src/*.rs", "src/a/b.rs"),
            ("src/*", "src/a/b.rs"),
            ("*", "a/b/c"),
        ] {
            assert!(
                matches_claim_glob(pattern, path, false),
                "{pattern} must match {path} without direct_child"
            );
        }
        assert!(!matches_claim_glob(
            ".opencode/agents/*",
            "other/a.md",
            false
        ));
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

    /// `parse_durable` reads the committed backlog-mode flag: an absent key is
    /// `false` (local mode), an explicit boolean is that value, and a
    /// non-boolean or malformed document is an error. Pure, no filesystem.
    #[test]
    fn parse_durable_absent_true_false_and_errors() {
        assert!(!parse_durable("{}").expect("absent `durable` parses"));
        assert!(!parse_durable(r#"{"default":"src"}"#).expect("absent `durable` parses"));
        assert!(parse_durable(r#"{"durable": true}"#).expect("boolean true parses"));
        assert!(!parse_durable(r#"{"durable": false}"#).expect("boolean false parses"));
        assert!(parse_durable(r#"{"durable": "yes"}"#).is_err());
        assert!(parse_durable(r#"{"durable": 1}"#).is_err());
        assert!(parse_durable("{ not json").is_err());
    }

    /// The additive `durable` key: a config carrying it alongside the existing
    /// `cache` and `ignore` fields parses into `ApgConfig` with `durable == true`
    /// and every other field preserved — the new key disturbs nothing.
    #[test]
    fn config_durable_key_is_additive_and_preserves_other_fields() {
        let json = r#"{"cache":{"project-start":"copy"},"durable":true,"ignore":["x/**"]}"#;
        let cfg: ApgConfig =
            serde_json::from_str(json).expect("a config carrying `durable` deserializes");
        assert!(cfg.durable);
        assert_eq!(cfg.ignore, ["x/**"]);
        let cache = cfg.cache.expect("the cache section is preserved");
        assert_eq!(cache.project_start.as_deref(), Some("copy"));
    }
}
