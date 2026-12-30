use super::*;

fn file_map(entries: &[(&str, &str)]) -> FileMap {
    entries
        .iter()
        .map(|(path, oid)| (path.to_string(), oid.to_string()))
        .collect()
}

fn declared(language: &str, residual: bool, globs: &[&str], version: &str) -> DeclaredStream {
    DeclaredStream {
        language: language.to_string(),
        residual,
        globs: globs.iter().map(|glob| glob.to_string()).collect(),
        triggers: Vec::new(),
        version: version.to_string(),
        direct_child: false,
    }
}

mod unit {
    use super::*;

    /// The file-map diff marks added (current only), modified (both, OID
    /// differs) and removed (stored only) paths, and an unchanged or reverted
    /// OID (current equals stored) is skipped.
    #[test]
    fn diff_file_map_targets_added_modified_removed_and_skips_reverted_oid() {
        let stored = file_map(&[
            ("src/modified.go", "oid-old"),
            ("src/unchanged.go", "oid-same"),
            ("src/removed.go", "oid-gone"),
        ]);
        let current = file_map(&[
            ("src/modified.go", "oid-new"),
            ("src/unchanged.go", "oid-same"),
            ("src/added.go", "oid-add"),
        ]);

        let diff = diff_file_map(&current, &stored);
        assert_eq!(
            diff.added,
            BTreeSet::from(["src/added.go".to_string()]),
            "a current-only path is added"
        );
        assert_eq!(
            diff.modified,
            BTreeSet::from(["src/modified.go".to_string()]),
            "a path whose OID differs is modified"
        );
        assert_eq!(
            diff.removed,
            BTreeSet::from(["src/removed.go".to_string()]),
            "a stored-only path is removed"
        );
        assert!(!diff.changed().contains("src/unchanged.go"));
        assert_eq!(diff.len(), 3, "added + modified + removed");
        assert!(!diff.is_empty());

        // A reverted edit: the current OID equals the stored OID, so no path
        // differs and the diff is empty.
        let reverted = diff_file_map(
            &file_map(&[("src/main.go", "oid-original")]),
            &file_map(&[("src/main.go", "oid-original")]),
        );
        assert!(reverted.is_empty(), "equal OIDs are not a difference");
        assert_eq!(reverted.len(), 0);
        assert!(reverted.changed().is_empty());
    }

    /// The built-in prunes exclude the tool-owned top-level `apg/` layout,
    /// `.git`/`target` build-output trees, `node_modules`, `.worktrees` and
    /// `.terraform` (any case), while ordinary source stays unpruned.
    #[test]
    fn is_builtin_prune_excludes_tool_and_build_trees() {
        for path in [
            "apg",
            "apg/config.json",
            "apg/layers/domain/service/demo.md",
            ".git/index",
            "target/debug/frontends/tsfrontend/scanner.mjs",
            "nested/target/out.rs",
            "node_modules/pkg/index.js",
            ".worktrees/demo/src/main.rs",
            ".terraform/modules/vpc/main.tf",
            "foo/.TERRAFORM/bar.tf",
        ] {
            assert!(
                is_builtin_prune(path),
                "{path} must be excluded by a built-in prune"
            );
        }
        for path in [
            "src/main.go",
            "src/apg/nested.rs",
            "apgfile.md",
            ".gitignore",
            "targets/release.rs",
            "src/target_file.go",
        ] {
            assert!(!is_builtin_prune(path), "{path} must stay authored source");
        }
    }

    /// A stale stream's verdict names the recorded triple
    /// `(apg_version, scanner_version, git_sha)` beside the current values and
    /// the differing-file count (added/modified/removed) — the recorded
    /// `git_sha` is provenance even when another term made the stream stale.
    #[test]
    fn stale_languages_names_recorded_triple_and_differing_file_count() {
        let streams = vec![
            declared("go", false, &["*.go"], "2.0.0"),
            declared("misc", true, &["*"], "2.0.0"),
        ];
        let snapshot = Snapshot {
            files: file_map(&[("main.go", "oid-new"), ("new.go", "oid-add")]),
        };
        let records = BTreeMap::from([(
            "go".to_string(),
            StoredRecord {
                apg_version: "0.1.0".to_string(),
                scanner_version: "1.0.0".to_string(),
                git_sha: "aaa".to_string(),
                scanned_at: "2026-01-01T00:00:00Z".to_string(),
                file_map: file_map(&[("main.go", "oid-old"), ("gone.go", "oid-gone")]),
                trigger_map: FileMap::new(),
            },
        )]);

        let maps = snapshot.stream_maps(&streams);
        let verdicts = stale_languages(&streams, &maps, &records, "0.2.0", "bbb", &[]);
        assert_eq!(verdicts.len(), 1, "only the recorded stale stream reports");
        let verdict = &verdicts[0];
        assert!(
            verdict.contains("language `go` is stale"),
            "verdict names the stream: {verdict}"
        );
        assert!(
            verdict.contains(
                "last successful scan: apg 0.1.0, scanner 1.0.0, sha aaa (2026-01-01T00:00:00Z)"
            ),
            "verdict names the recorded triple and scanned_at: {verdict}"
        );
        assert!(
            verdict.contains("3 file(s) differ (1 added, 1 modified, 1 removed)"),
            "verdict carries the differing-file count: {verdict}"
        );
        assert!(
            verdict.contains("current: apg 0.2.0, scanner 2.0.0, sha bbb"),
            "verdict names the current values: {verdict}"
        );
    }

    /// A stream whose record matches the current apg version, scanner version
    /// and file map is not stale even when the current git sha differs — a
    /// skipped language keeps its recorded sha — and a stream with no record is
    /// skipped as well.
    #[test]
    fn stale_languages_reports_nothing_for_fresh_or_unrecorded_streams() {
        let streams = vec![
            declared("go", false, &["*.go"], "2.0.0"),
            declared("misc", true, &["*"], "2.0.0"),
        ];
        let snapshot = Snapshot {
            files: file_map(&[("main.go", "oid-new")]),
        };
        let records = BTreeMap::from([(
            "go".to_string(),
            StoredRecord {
                apg_version: "0.2.0".to_string(),
                scanner_version: "2.0.0".to_string(),
                git_sha: "aaa".to_string(),
                scanned_at: "2026-01-02T00:00:00Z".to_string(),
                file_map: file_map(&[("main.go", "oid-new")]),
                trigger_map: FileMap::new(),
            },
        )]);

        let maps = snapshot.stream_maps(&streams);
        let verdicts = stale_languages(&streams, &maps, &records, "0.2.0", "bbb", &[]);
        assert!(
            verdicts.is_empty(),
            "a matching record (git-sha-only difference) and an unrecorded stream produce no verdict: {verdicts:?}"
        );
    }

    /// A stream whose trigger baseline differs from the snapshot is stale even
    /// when its claimed file map matches; a failed stream whose record matches
    /// the snapshot (a trigger-only or config-digest-only divergence) reports
    /// stale too, as does a failed stream with no record.
    #[test]
    fn stale_languages_reports_trigger_divergence_and_failed_streams() {
        let mut go = declared("go", false, &["*.go"], "2.0.0");
        go.triggers = vec!["go.mod".to_string()];
        let streams = vec![go, declared("misc", true, &["*"], "2.0.0")];
        let snapshot = Snapshot {
            files: file_map(&[("main.go", "oid-go"), ("go.mod", "oid-new")]),
        };
        let recorded = BTreeMap::from([(
            "go".to_string(),
            StoredRecord {
                apg_version: "0.2.0".to_string(),
                scanner_version: "2.0.0".to_string(),
                git_sha: "aaa".to_string(),
                scanned_at: "2026-01-01T00:00:00Z".to_string(),
                file_map: file_map(&[("main.go", "oid-go")]),
                trigger_map: file_map(&[("go.mod", "oid-old")]),
            },
        )]);
        let maps = snapshot.stream_maps(&streams);
        let verdicts = stale_languages(&streams, &maps, &recorded, "0.2.0", "bbb", &[]);
        assert_eq!(verdicts.len(), 1, "the trigger-only divergence reports");
        assert!(verdicts[0].contains("language `go` is stale"));
        assert!(verdicts[0].contains("1 file(s) differ (0 added, 1 modified, 0 removed)"));

        let matching = BTreeMap::from([(
            "go".to_string(),
            StoredRecord {
                apg_version: "0.2.0".to_string(),
                scanner_version: "2.0.0".to_string(),
                git_sha: "aaa".to_string(),
                scanned_at: "2026-01-01T00:00:00Z".to_string(),
                file_map: file_map(&[("main.go", "oid-go")]),
                trigger_map: file_map(&[("go.mod", "oid-new")]),
            },
        )]);
        assert!(stale_languages(&streams, &maps, &matching, "0.2.0", "bbb", &[]).is_empty());
        let failed = stale_languages(
            &streams,
            &maps,
            &matching,
            "0.2.0",
            "bbb",
            &["go".to_string()],
        );
        assert_eq!(
            failed.len(),
            1,
            "a failed stream reports stale even when its record matches"
        );
        assert!(failed[0].contains("language `go` is stale"));
        assert!(failed[0].contains("0 file(s) differ (0 added, 0 modified, 0 removed)"));

        let unrecorded = stale_languages(
            &streams,
            &maps,
            &BTreeMap::new(),
            "0.2.0",
            "bbb",
            &["go".to_string()],
        );
        assert_eq!(
            unrecorded.len(),
            1,
            "a failed unrecorded stream reports stale"
        );
        assert!(unrecorded[0].contains("language `go` is stale"));
        assert!(unrecorded[0].contains("no successful scan recorded"));
    }
}

mod int {
    use super::*;

    /// Built-in prunes and the config `ignore` list are applied to the
    /// snapshot before any claim glob matches, so an excluded path selects no
    /// stream even when a declared glob would match it.
    #[test]
    fn prunes_and_config_ignore_apply_before_glob_matching_select_no_stream() {
        let claims = vec![
            declared("go", false, &["*.go"], "1.0.0"),
            declared("md", false, &["*.md"], "1.0.0"),
            declared("misc", true, &["*"], "1.0.0"),
        ];
        let entries = file_map(&[
            ("src/main.go", "oid-main"),
            ("README.md", "oid-readme"),
            ("notes.txt", "oid-notes"),
            ("target/debug/generated.go", "oid-target"),
            ("apg/layers/domain/demo.md", "oid-apg"),
            ("node_modules/pkg/index.go", "oid-node-modules"),
            ("ignored/skip.go", "oid-ignored"),
            ("ignored/doc.md", "oid-ignored-md"),
            ("checkout-tmp/tmp.go", "oid-checkout"),
        ]);
        let ignore = Gitignore::parse(&["ignored/"]);
        let snapshot = Snapshot::filter(&entries, Some(&ignore), &|path| {
            path.starts_with("checkout-")
        });

        assert_eq!(
            snapshot.files,
            file_map(&[
                ("src/main.go", "oid-main"),
                ("README.md", "oid-readme"),
                ("notes.txt", "oid-notes"),
            ]),
            "only unpruned, unignored paths remain in the snapshot"
        );

        let go_map = snapshot.stream_file_map(&claims[0], &claims);
        assert_eq!(go_map, file_map(&[("src/main.go", "oid-main")]));
        assert!(
            !go_map.keys().any(|path| path.contains("target")
                || path.contains("ignored")
                || path.contains("checkout-")),
            "an excluded path matches no stream: {go_map:?}"
        );

        let md_map = snapshot.stream_file_map(&claims[1], &claims);
        assert_eq!(md_map, file_map(&[("README.md", "oid-readme")]));

        let misc_map = snapshot.stream_file_map(&claims[2], &claims);
        assert_eq!(
            misc_map,
            file_map(&[("notes.txt", "oid-notes")]),
            "the residual claims only the remaining unexcluded path"
        );

        let diff = snapshot.stream_diff(&claims[0], &claims, &FileMap::new());
        assert_eq!(
            diff.added,
            BTreeSet::from(["src/main.go".to_string()]),
            "the diff of an empty baseline sees only the included go path"
        );
    }

    /// `stream_maps` resolves each snapshot path's owning stream once,
    /// partitioning the snapshot into per-stream file maps and trigger maps
    /// beside each claimed path's claim class, and agrees with the per-stream
    /// lookups.
    #[test]
    fn stream_maps_partitions_paths_and_matches_single_stream_views() {
        let mut go = declared("go", false, &["*.go"], "1.0.0");
        go.triggers = vec!["go.mod".to_string()];
        let agent = DeclaredStream {
            language: "agent".to_string(),
            residual: false,
            globs: vec![".opencode/agents/*".to_string()],
            triggers: Vec::new(),
            version: "1.0.0".to_string(),
            direct_child: true,
        };
        let streams = vec![go, agent, declared("misc", true, &["*"], "1.0.0")];
        let snapshot = Snapshot {
            files: file_map(&[
                ("src/main.go", "oid-go"),
                ("go.mod", "oid-go-mod"),
                (".opencode/agents/a.md", "oid-agent"),
                (".opencode/agents/nested/b.md", "oid-misc"),
            ]),
        };
        let maps = snapshot.stream_maps(&streams);
        assert_eq!(maps.files["go"], file_map(&[("src/main.go", "oid-go")]));
        assert_eq!(
            maps.files["agent"],
            file_map(&[(".opencode/agents/a.md", "oid-agent")])
        );
        assert_eq!(
            maps.files["misc"],
            file_map(&[
                ("go.mod", "oid-go-mod"),
                (".opencode/agents/nested/b.md", "oid-misc"),
            ])
        );
        assert_eq!(
            maps.triggers["go"],
            file_map(&[("go.mod", "oid-go-mod")]),
            "the trigger baseline is independent of the claiming stream"
        );
        assert!(maps.triggers["agent"].is_empty());
        assert_eq!(maps.owners[".opencode/agents/a.md"], ClaimOwner::Agent);
        assert_eq!(
            maps.owners[".opencode/agents/nested/b.md"],
            ClaimOwner::Residual
        );
        assert_eq!(
            maps.files["go"],
            snapshot.stream_file_map(&streams[0], &streams)
        );
        assert_eq!(
            maps.triggers["go"],
            snapshot.stream_trigger_map(&streams[0])
        );
    }

    /// A stream's current file map is filtered to the paths its claim owns and
    /// diffed against its stored file map by content OID: added, modified and
    /// removed paths only.
    #[test]
    fn stream_diff_compares_owned_current_paths_against_stored_by_oid() {
        let claims = vec![
            declared("go", false, &["*.go"], "1.0.0"),
            declared("md", false, &["*.md"], "1.0.0"),
            declared("misc", true, &["*"], "1.0.0"),
        ];
        let snapshot = Snapshot {
            files: file_map(&[
                ("src/main.go", "oid-new"),
                ("src/keep.go", "oid-same"),
                ("src/new.go", "oid-add"),
                ("README.md", "oid-readme"),
            ]),
        };
        let stored = file_map(&[
            ("src/main.go", "oid-old"),
            ("src/keep.go", "oid-same"),
            ("src/old.go", "oid-gone"),
        ]);

        let go_diff = snapshot.stream_diff(&claims[0], &claims, &stored);
        assert_eq!(go_diff.added, BTreeSet::from(["src/new.go".to_string()]));
        assert_eq!(
            go_diff.modified,
            BTreeSet::from(["src/main.go".to_string()])
        );
        assert_eq!(go_diff.removed, BTreeSet::from(["src/old.go".to_string()]));
        assert!(
            !go_diff.changed().contains("README.md"),
            "another stream's path is outside this stream's diff"
        );

        let md_diff = snapshot.stream_diff(&claims[1], &claims, &FileMap::new());
        assert_eq!(md_diff.added, BTreeSet::from(["README.md".to_string()]));
        assert!(md_diff.modified.is_empty());
        assert!(md_diff.removed.is_empty());
    }
}
