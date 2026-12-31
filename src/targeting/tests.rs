use super::*;
use crate::classify::gitignore::Gitignore;

fn file_map(entries: &[(&str, &str)]) -> FileMap {
    entries
        .iter()
        .map(|(path, oid)| (path.to_string(), oid.to_string()))
        .collect()
}

fn stream(language: &str, residual: bool, globs: &[&str], version: &str) -> DeclaredStream {
    DeclaredStream {
        language: language.to_string(),
        residual,
        globs: globs.iter().map(|glob| glob.to_string()).collect(),
        triggers: Vec::new(),
        version: version.to_string(),
        direct_child: false,
    }
}

fn record(
    apg_version: &str,
    scanner_version: &str,
    config_digest: &str,
    files: &[(&str, &str)],
) -> TargetRecord {
    TargetRecord {
        apg_version: apg_version.to_string(),
        scanner_version: scanner_version.to_string(),
        config_digest: config_digest.to_string(),
        file_map: file_map(files),
        trigger_map: FileMap::new(),
    }
}

fn record_with_triggers(
    apg_version: &str,
    scanner_version: &str,
    config_digest: &str,
    files: &[(&str, &str)],
    triggers: &[(&str, &str)],
) -> TargetRecord {
    let mut record = record(apg_version, scanner_version, config_digest, files);
    record.trigger_map = file_map(triggers);
    record
}

fn target_view(
    streams: Vec<DeclaredStream>,
    files: &[(&str, &str)],
    records: &[(&str, TargetRecord)],
    apg_version: &str,
    digests: &[(&str, &str)],
) -> TargetView {
    TargetView {
        streams,
        snapshot: Snapshot {
            files: file_map(files),
        },
        records: records
            .iter()
            .map(|(language, record)| (language.to_string(), record.clone()))
            .collect(),
        apg_version: apg_version.to_string(),
        config_digests: digests
            .iter()
            .map(|(language, digest)| (language.to_string(), digest.to_string()))
            .collect(),
    }
}

mod unit {
    use super::*;

    /// A stream not in play — it owns no current file and has no stored
    /// record — is skipped.
    #[test]
    fn not_in_play_stream_is_skipped() {
        let streams = vec![stream("go", false, &["*.go"], "1.0.0")];
        let view = target_view(streams.clone(), &[], &[], "0.22.0", &[]);
        assert!(!view.targets(&streams[0]));
        assert!(view.target_streams().is_empty());
    }

    /// A stream in play through a current file with no stored record targets.
    #[test]
    fn no_record_targets_a_stream_with_current_files() {
        let streams = vec![stream("go", false, &["*.go"], "1.0.0")];
        let view = target_view(
            streams.clone(),
            &[("src/main.go", "oid-main")],
            &[],
            "0.22.0",
            &[],
        );
        assert!(view.targets(&streams[0]));
    }

    /// Any stored record's `apg_version` mismatch targets every in-play stream
    /// (even one whose own record matches), while a not-in-play stream stays
    /// skipped.
    #[test]
    fn apg_version_mismatch_targets_every_in_play_stream() {
        let streams = vec![
            stream("go", false, &["*.go"], "1.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
            stream("py", false, &["*.py"], "1.0.0"),
        ];
        let files = [("src/main.go", "oid-go"), ("README.md", "oid-readme")];
        let fresh = [
            (
                "go",
                record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
        ];
        let baseline = target_view(streams.clone(), &files, &fresh, "0.22.0", &[]);
        assert!(
            baseline.target_streams().is_empty(),
            "matching apg versions skip every in-play stream"
        );

        let stale = [
            (
                "go",
                record("0.21.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
        ];
        let drifted = target_view(streams.clone(), &files, &stale, "0.22.0", &[]);
        assert!(
            drifted.targets(&streams[0]) && drifted.targets(&streams[1]),
            "one stale record targets every in-play stream"
        );
        assert!(
            !drifted.targets(&streams[2]),
            "a stream with no files and no record stays skipped"
        );
    }

    /// A `scanner_version` mismatch targets only that stream.
    #[test]
    fn scanner_version_mismatch_targets_only_that_stream() {
        let streams = vec![
            stream("go", false, &["*.go"], "2.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
        ];
        let records = [
            (
                "go",
                record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
        ];
        let view = target_view(
            streams.clone(),
            &[("src/main.go", "oid-go"), ("README.md", "oid-readme")],
            &records,
            "0.22.0",
            &[],
        );
        assert!(
            view.targets(&streams[0]),
            "declared scanner version differs"
        );
        assert!(!view.targets(&streams[1]), "matching stream skips");
    }

    /// A `config_digest` mismatch targets that stream; an absent digest key is
    /// the empty digest, so a record with an empty digest skips.
    #[test]
    fn config_digest_mismatch_targets_the_stream() {
        let streams = vec![
            stream("go", false, &["*.go"], "1.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
        ];
        let records = [
            (
                "go",
                record(
                    "0.22.0",
                    "1.0.0",
                    "old-digest",
                    &[("src/main.go", "oid-go")],
                ),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
        ];
        let view = target_view(
            streams.clone(),
            &[("src/main.go", "oid-go"), ("README.md", "oid-readme")],
            &records,
            "0.22.0",
            &[("go", "new-digest")],
        );
        assert!(view.targets(&streams[0]), "frontend option digest differs");
        assert!(
            !view.targets(&streams[1]),
            "absent digest key is the empty digest and matches"
        );
    }

    /// A file-map diff targets the stream for an added, modified or removed
    /// path; an unchanged (or reverted) OID skips.
    #[test]
    fn file_map_diff_targets_added_modified_removed_and_skips_equal_oid() {
        let streams = vec![stream("go", false, &["*.go"], "1.0.0")];
        let targets = |stored: &[(&str, &str)], current: &[(&str, &str)]| {
            let records = [("go", record("0.22.0", "1.0.0", "", stored))];
            target_view(streams.clone(), current, &records, "0.22.0", &[]).targets(&streams[0])
        };
        assert!(
            targets(
                &[("src/main.go", "oid-same")],
                &[("src/main.go", "oid-same"), ("src/new.go", "oid-add")],
            ),
            "an added path targets"
        );
        assert!(
            targets(&[("src/main.go", "oid-old")], &[("src/main.go", "oid-new")],),
            "a modified path targets"
        );
        assert!(
            targets(
                &[("src/main.go", "oid-same"), ("src/gone.go", "oid-gone")],
                &[("src/main.go", "oid-same")],
            ),
            "a removed path targets"
        );
        assert!(
            !targets(
                &[("src/main.go", "oid-same")],
                &[("src/main.go", "oid-same")],
            ),
            "an equal OID skips"
        );
    }

    /// A trigger path whose OID is missing from or differs in the stored
    /// baseline targets the stream; when the baseline matches, the stream
    /// skips. Trigger matching is case-insensitive.
    #[test]
    fn trigger_oid_missing_or_differing_targets_and_matching_skips() {
        let mut go = stream("go", false, &["*.go"], "1.0.0");
        go.triggers = vec!["readme.md".to_string()];
        let streams = vec![go, stream("md", false, &["*.md"], "1.0.0")];
        let files = [("src/main.go", "oid-go"), ("README.md", "oid-readme")];

        let matching = [
            (
                "go",
                record_with_triggers(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[("src/main.go", "oid-go")],
                    &[("README.md", "oid-readme")],
                ),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
        ];
        let view = target_view(streams.clone(), &files, &matching, "0.22.0", &[]);
        assert!(
            view.target_streams().is_empty(),
            "a trigger whose stored OID matches the current OID skips"
        );

        let differing = [
            (
                "go",
                record_with_triggers(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[("src/main.go", "oid-go")],
                    &[("README.md", "oid-old")],
                ),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
        ];
        let view = target_view(streams.clone(), &files, &differing, "0.22.0", &[]);
        assert!(
            view.targets(&streams[0]),
            "the trigger path's OID differs in the stream's own trigger baseline"
        );

        let missing = [(
            "go",
            record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
        )];
        let view = target_view(streams.clone(), &files, &missing, "0.22.0", &[]);
        assert!(
            view.targets(&streams[0]),
            "the trigger path's OID is missing from the stream's trigger baseline"
        );
    }

    /// A trigger path claimed by another stream is baselined in the triggering
    /// stream's own `trigger_map`: the claiming stream recording the changed
    /// trigger path does not retire the divergence, so the failed stream is
    /// still targeted on the next scan until it succeeds and records the new
    /// trigger baseline.
    #[test]
    fn trigger_baseline_belongs_to_the_triggering_stream() {
        let mut go = stream("go", false, &["*.go"], "1.0.0");
        go.triggers = vec!["go.mod".to_string()];
        let streams = vec![go, stream("misc", true, &["*"], "1.0.0")];
        let files = [("src/f0.go", "oid-go"), ("go.mod", "oid-2")];
        let records = [
            (
                "go",
                record_with_triggers(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[("src/f0.go", "oid-go")],
                    &[("go.mod", "oid-1")],
                ),
            ),
            (
                "misc",
                record("0.22.0", "1.0.0", "", &[("go.mod", "oid-2")]),
            ),
        ];
        let view = target_view(streams.clone(), &files, &records, "0.22.0", &[]);
        assert_eq!(
            view.target_streams(),
            vec!["go".to_string()],
            "go's own trigger baseline still differs after misc recorded the new go.mod"
        );

        let mut caught_up = records.clone();
        caught_up[0].1.trigger_map = file_map(&[("go.mod", "oid-2")]);
        let view = target_view(streams.clone(), &files, &caught_up, "0.22.0", &[]);
        assert!(
            view.target_streams().is_empty(),
            "once go records the new trigger baseline the stream skips"
        );
    }

    /// A trigger file removed from the tree — held by the stored baseline but
    /// absent from the current snapshot — targets its stream even when that
    /// stream's own file map is unchanged (the rust `Cargo.toml` trigger with
    /// the `.rs` files untouched).
    #[test]
    fn removed_stored_trigger_targets_the_stream() {
        let mut rust = stream("rust", false, &["*.rs"], "1.0.0");
        rust.triggers = vec!["Cargo.toml".to_string()];
        let streams = vec![rust, stream("toml", false, &["*.toml"], "1.0.0")];
        let records = [
            (
                "rust",
                record_with_triggers(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[("src/lib.rs", "oid-rs")],
                    &[("Cargo.toml", "oid-toml")],
                ),
            ),
            (
                "toml",
                record("0.22.0", "1.0.0", "", &[("Cargo.toml", "oid-toml")]),
            ),
        ];
        let present = target_view(
            streams.clone(),
            &[("src/lib.rs", "oid-rs"), ("Cargo.toml", "oid-toml")],
            &records,
            "0.22.0",
            &[],
        );
        assert!(
            present.target_streams().is_empty(),
            "with the trigger present and unchanged every stream skips"
        );
        let removed = target_view(
            streams.clone(),
            &[("src/lib.rs", "oid-rs")],
            &records,
            "0.22.0",
            &[],
        );
        assert!(
            removed.targets(&streams[0]),
            "the removed Cargo.toml trigger targets rust although its .rs map is unchanged"
        );
    }

    /// Stored stream ids no installed claim declares are returned sorted;
    /// declared stored ids and undeclared claims are not.
    #[test]
    fn undeclared_streams_are_stored_ids_minus_declared_claims_sorted() {
        let streams = vec![
            stream("go", false, &["*.go"], "1.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
        ];
        let stored = vec!["py".to_string(), "go".to_string(), "cobol".to_string()];
        assert_eq!(
            undeclared_streams(&stored, &streams),
            vec!["cobol".to_string(), "py".to_string()],
            "only stored ids no claim declares are returned, sorted"
        );
        let all_declared = vec!["go".to_string(), "md".to_string()];
        assert!(
            undeclared_streams(&all_declared, &streams).is_empty(),
            "stored ids every claim declares are not returned"
        );
        assert!(
            undeclared_streams(&[], &streams).is_empty(),
            "no stored stream leaves nothing to clear"
        );
    }

    /// A fresh in-play record with matching versions, digest and file map
    /// skips with its stored fact set used as-is.
    #[test]
    fn fresh_matching_record_is_skipped() {
        let streams = vec![stream("go", false, &["*.go"], "1.0.0")];
        let records = [(
            "go",
            record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
        )];
        let view = target_view(
            streams.clone(),
            &[("src/main.go", "oid-go")],
            &records,
            "0.22.0",
            &[],
        );
        assert!(!view.targets(&streams[0]));
        assert!(view.target_streams().is_empty());
    }
}

mod int {
    use super::*;

    /// The decision table over a multi-stream view selects only the targeted
    /// streams, in claim order: a fresh store skips every stream, one file
    /// edit targets only the owning stream, and an `apg_version` drift targets
    /// every in-play stream.
    #[test]
    fn target_streams_lists_only_targeted_streams_in_claim_order() {
        let streams = vec![
            stream("go", false, &["*.go"], "1.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
            stream("misc", true, &["*"], "1.0.0"),
        ];
        let records = [
            (
                "go",
                record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
            ),
            (
                "md",
                record("0.22.0", "1.0.0", "", &[("README.md", "oid-readme")]),
            ),
            (
                "misc",
                record("0.22.0", "1.0.0", "", &[("notes.txt", "oid-notes")]),
            ),
        ];
        let base_files = [
            ("src/main.go", "oid-go"),
            ("README.md", "oid-readme"),
            ("notes.txt", "oid-notes"),
        ];

        let fresh = target_view(streams.clone(), &base_files, &records, "0.22.0", &[]);
        assert!(
            fresh.target_streams().is_empty(),
            "a fresh store skips every stream"
        );

        let md_edited = [
            ("src/main.go", "oid-go"),
            ("README.md", "oid-readme-new"),
            ("notes.txt", "oid-notes"),
        ];
        let edited = target_view(streams.clone(), &md_edited, &records, "0.22.0", &[]);
        assert_eq!(edited.target_streams(), vec!["md".to_string()]);

        let both_edited = [
            ("src/main.go", "oid-go-new"),
            ("README.md", "oid-readme-new"),
            ("notes.txt", "oid-notes"),
        ];
        let both = target_view(streams.clone(), &both_edited, &records, "0.22.0", &[]);
        assert_eq!(
            both.target_streams(),
            vec!["go".to_string(), "md".to_string()],
            "target streams keep claim order"
        );

        let mut stale_records = records.clone();
        stale_records[0].1.apg_version = "0.21.0".to_string();
        let drifted = target_view(streams.clone(), &base_files, &stale_records, "0.22.0", &[]);
        assert_eq!(
            drifted.target_streams(),
            vec!["go".to_string(), "md".to_string(), "misc".to_string()],
            "an apg version drift targets every in-play stream"
        );
    }

    /// A config ignore-list edit changes the filtered snapshot, so the streams
    /// whose owned files vanish target through the file-map diff while a stream
    /// whose files are unchanged skips.
    #[test]
    fn ignore_change_in_filtered_snapshot_targets_the_owning_streams() {
        let streams = vec![
            stream("go", false, &["*.go"], "1.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
            stream("misc", true, &["*"], "1.0.0"),
        ];
        let entries = file_map(&[
            ("src/main.go", "oid-go"),
            ("README.md", "oid-readme"),
            ("notes.txt", "oid-notes"),
            ("ignored/doc.md", "oid-doc"),
            ("ignored/extra.txt", "oid-extra"),
        ]);
        let ignore = Gitignore::parse(&["ignored/"]);
        let snapshot = Snapshot::filter(&entries, Some(&ignore), &|_| false);
        let records = BTreeMap::from([
            (
                "go".to_string(),
                record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
            ),
            (
                "md".to_string(),
                record(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[("README.md", "oid-readme"), ("ignored/doc.md", "oid-doc")],
                ),
            ),
            (
                "misc".to_string(),
                record(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[
                        ("notes.txt", "oid-notes"),
                        ("ignored/extra.txt", "oid-extra"),
                    ],
                ),
            ),
        ]);
        let view = TargetView {
            streams: streams.clone(),
            snapshot,
            records,
            apg_version: "0.22.0".to_string(),
            config_digests: BTreeMap::new(),
        };
        assert!(
            !view.targets(&streams[0]),
            "the go stream's owned files are unchanged"
        );
        assert_eq!(
            view.target_streams(),
            vec!["md".to_string(), "misc".to_string()],
            "the streams that lost ignored files target through the file-map diff"
        );
    }

    /// A trigger glob honours the stream's `direct_child` flag: the agent
    /// stream's `.opencode/agents/*` trigger fires only for a direct child, so
    /// a nested path change targets only the stream that owns it.
    #[test]
    fn direct_child_trigger_matches_only_direct_children() {
        let mut agent = stream("agent", false, &[".opencode/agents/*"], "1.0.0");
        agent.triggers = vec![".opencode/agents/*".to_string()];
        agent.direct_child = true;
        let streams = vec![agent, stream("md", false, &["*.md"], "1.0.0")];
        let records = [
            (
                "agent",
                record_with_triggers(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[(".opencode/agents/a.md", "oid-a")],
                    &[(".opencode/agents/a.md", "oid-a")],
                ),
            ),
            (
                "md",
                record(
                    "0.22.0",
                    "1.0.0",
                    "",
                    &[(".opencode/agents/nested/b.md", "oid-b")],
                ),
            ),
        ];
        let files = [
            (".opencode/agents/a.md", "oid-a"),
            (".opencode/agents/nested/b.md", "oid-b-new"),
        ];
        let view = target_view(streams.clone(), &files, &records, "0.22.0", &[]);
        assert_eq!(
            view.target_streams(),
            vec!["md".to_string()],
            "a nested path change is not a direct-child trigger, so the agent stream skips"
        );
    }

    /// The pre-resolved-map target selection agrees with the self-resolving
    /// `target_streams` and keeps claim order.
    #[test]
    fn target_streams_with_maps_agrees_with_target_streams() {
        let streams = vec![
            stream("go", false, &["*.go"], "1.0.0"),
            stream("md", false, &["*.md"], "1.0.0"),
        ];
        let records = [(
            "go",
            record("0.22.0", "1.0.0", "", &[("src/main.go", "oid-go")]),
        )];
        let view = target_view(
            streams.clone(),
            &[("src/main.go", "oid-go"), ("README.md", "oid-readme")],
            &records,
            "0.22.0",
            &[],
        );
        let maps = view.snapshot.stream_maps(&view.streams);
        assert_eq!(
            view.target_streams_with(&maps),
            vec!["md".to_string()],
            "the unchanged go stream skips while the unrecorded md stream targets"
        );
        assert_eq!(
            view.target_streams_with(&maps),
            view.target_streams(),
            "pre-resolved maps select the same streams"
        );
    }
}
