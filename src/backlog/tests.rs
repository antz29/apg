//! Unit and integration tests for the backlog item store: parsing an
//! `apg/backlog/<id>.md` item file and rendering an item back to markdown.
//!
//! The file name is the item identity, so the parser derives `id` from the
//! file name and never from the body. These tests are pure in-memory: they
//! exercise the renderer and the parser, never the directory walk.

use super::*;
use std::path::Path;

/// Assert that rendering `item` and parsing the result at a matching file name
/// reproduces the item exactly (the id round-trips through the file name).
fn assert_round_trip(item: BacklogItem) {
    let rendered = item.render();
    let parsed = BacklogItem::parse(Path::new("round-trip.md"), &rendered).unwrap();
    assert_eq!(parsed, item);
}

/// Builds a minimal backlog item for the ordering and transition tests: the
/// given id, state and rank, a body derived from the id, a defined `feature`
/// kind, and no reason or release bucket.
fn item(id: &str, state: BacklogState, rank: i64) -> BacklogItem {
    BacklogItem {
        id: id.into(),
        state,
        rank,
        body: format!("body of {id}"),
        reason: None,
        depends_on: Vec::new(),
        kind: Some("feature".into()),
        ..Default::default()
    }
}

/// The defined kind set every lint fixture resolves against: the shared `item`
/// helper's `feature` stem.
fn defined_kinds() -> HashSet<String> {
    ["feature".to_string()].into_iter().collect()
}

/// Single-unit behaviour: the item parser alone, the renderer alone, and the
/// state/reason wire words. Pure in-memory.
mod unit {
    use super::*;

    #[test]
    fn parses_each_of_the_five_states() {
        for (word, expected) in [
            ("later", BacklogState::Later),
            ("next", BacklogState::Next),
            ("now", BacklogState::Now),
            ("doing", BacklogState::Doing),
            ("done", BacklogState::Done),
        ] {
            let content = format!("---\nstate: {word}\nrank: 1\n---\nbody\n");
            let item = BacklogItem::parse(Path::new("item.md"), &content).unwrap();
            assert_eq!(item.state, expected, "state word `{word}`");
        }
    }

    #[test]
    fn state_wire_words_are_stable() {
        assert_eq!(BacklogState::Later.as_str(), "later");
        assert_eq!(BacklogState::Next.as_str(), "next");
        assert_eq!(BacklogState::Now.as_str(), "now");
        assert_eq!(BacklogState::Doing.as_str(), "doing");
        assert_eq!(BacklogState::Done.as_str(), "done");
    }

    #[test]
    fn reason_wire_words_are_stable() {
        assert_eq!(BacklogReason::Merged.as_str(), "merged");
        assert_eq!(BacklogReason::Dropped.as_str(), "dropped");
    }

    #[test]
    fn parses_reason_and_ignores_a_legacy_project_line() {
        // A pre-existing item file may still carry a `project:` line; it is
        // tolerated and ignored — the id is the project identity.
        let content =
            "---\nstate: done\nrank: 7\nreason: merged\nproject: backlog-board\n---\ndone\n";
        let item = BacklogItem::parse(Path::new("thing.md"), content).unwrap();
        assert_eq!(item.reason, Some(BacklogReason::Merged));
    }

    #[test]
    fn parses_optional_fields_as_absent() {
        let content = "---\nstate: next\nrank: 2\n---\nan idea\n";
        let item = BacklogItem::parse(Path::new("idea.md"), content).unwrap();
        assert_eq!(item.bucket, None);
        assert_eq!(item.reason, None);
    }

    #[test]
    fn parses_and_renders_the_item_kind() {
        let content = "---\nstate: now\nrank: 1\nkind: feature\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("kinded.md"), content).unwrap();
        assert_eq!(item.kind, Some("feature".to_string()));
        let rendered = item.render();
        assert!(rendered.contains("kind: feature\n"), "{rendered}");
        let reparsed = BacklogItem::parse(Path::new("kinded.md"), &rendered).unwrap();
        assert_eq!(reparsed, item);
    }

    #[test]
    fn parses_a_type_definition_and_its_merge_flag() {
        let merging = "---\nmerge: true\n---\n";
        let parsed = types::BacklogType::parse("feature", merging).unwrap();
        assert_eq!(parsed.stem, "feature");
        assert!(parsed.merge);

        let non_merging = "---\nmerge: false\n---\n";
        let parsed = types::BacklogType::parse("spike", non_merging).unwrap();
        assert_eq!(parsed.stem, "spike");
        assert!(!parsed.merge);

        // A definition with no `merge:` line is refused.
        let absent = "---\nnote: no merge flag\n---\n";
        assert!(types::BacklogType::parse("broken", absent).is_err());
    }

    #[test]
    fn parses_the_optional_release_bucket() {
        let content = "---\nstate: doing\nrank: 3\nbucket: next\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("claimed.md"), content).unwrap();
        assert_eq!(item.bucket, Some(BacklogState::Next));
    }

    #[test]
    fn rejects_an_unknown_bucket_state() {
        let content = "---\nstate: doing\nrank: 3\nbucket: someday\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("claimed.md"), content).is_err());
    }

    #[test]
    fn render_emits_the_bucket() {
        let item = BacklogItem {
            id: "claimed".into(),
            state: BacklogState::Doing,
            rank: 4,
            body: "Claimed".into(),
            bucket: Some(BacklogState::Now),
            reason: None,
            depends_on: Vec::new(),
            ..Default::default()
        };
        assert_eq!(
            item.render(),
            "---\nstate: doing\nrank: 4\nbucket: now\n---\nClaimed\n"
        );
    }

    #[test]
    fn derives_the_id_from_the_file_name_not_the_body() {
        // The body carries text that looks like an id; only the file name wins.
        let content = "---\nstate: now\nrank: 3\n---\nid: some-other-id\n";
        let item = BacklogItem::parse(Path::new("real-id.md"), content).unwrap();
        assert_eq!(item.id, "real-id");
    }

    #[test]
    fn derives_the_id_from_the_last_path_segment() {
        let content = "---\nstate: later\nrank: 0\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("apg/backlog/nested-id.md"), content).unwrap();
        assert_eq!(item.id, "nested-id");
    }

    #[test]
    fn render_emits_the_canonical_markdown() {
        // `id` is carried by the file name, so it never appears in the body.
        let item = BacklogItem {
            id: "ignored-for-render".into(),
            state: BacklogState::Now,
            rank: 5,
            body: "Ship it".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        assert_eq!(item.render(), "---\nstate: now\nrank: 5\n---\nShip it\n");
    }

    #[test]
    fn render_includes_reason_when_set() {
        let item = BacklogItem {
            id: "ignored-for-render".into(),
            state: BacklogState::Done,
            rank: 9,
            body: "Finished".into(),
            reason: Some(BacklogReason::Dropped),
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        assert_eq!(
            item.render(),
            "---\nstate: done\nrank: 9\nreason: dropped\n---\nFinished\n"
        );
    }

    #[test]
    fn rejects_missing_state() {
        let content = "---\nrank: 1\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());
    }

    #[test]
    fn rejects_unknown_state() {
        let content = "---\nstate: someday\nrank: 1\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());
    }

    #[test]
    fn rejects_missing_rank() {
        let content = "---\nstate: now\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());
    }

    #[test]
    fn rejects_non_numeric_rank() {
        let content = "---\nstate: now\nrank: high\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());
    }

    #[test]
    fn rejects_a_missing_body_marker() {
        // No closing `---` fence, so there is nowhere for the body to begin.
        let content = "---\nstate: now\nrank: 1\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());
    }

    #[test]
    fn ordinal_maps_the_five_states_to_board_order() {
        assert_eq!(BacklogState::Later.ordinal(), 0);
        assert_eq!(BacklogState::Next.ordinal(), 1);
        assert_eq!(BacklogState::Now.ordinal(), 2);
        assert_eq!(BacklogState::Doing.ordinal(), 3);
        assert_eq!(BacklogState::Done.ordinal(), 4);
    }

    #[test]
    fn sparse_rank_between_places_a_rank_between_neighbours() {
        // A wide gap uses the integer midpoint, strictly between the two.
        assert_eq!(sparse_rank_between(Some(10), Some(20)), 15);
        // A narrow but real gap still lands strictly between the neighbours.
        let rank = sparse_rank_between(Some(10), Some(13));
        assert!(10 < rank && rank < 13, "rank {rank} lies between 10 and 13");
    }

    #[test]
    fn sparse_rank_between_appends_and_prepends_at_bucket_ends() {
        // Only `prev`: above the largest rank by one step.
        let above = sparse_rank_between(Some(100), None);
        assert_eq!(above, 100 + 1024);
        assert!(above > 100);
        // Only `next`: below the smallest rank by one step.
        let below = sparse_rank_between(None, Some(100));
        assert_eq!(below, 100 - 1024);
        assert!(below < 100);
    }

    #[test]
    fn sparse_rank_between_seeds_an_empty_bucket() {
        assert_eq!(sparse_rank_between(None, None), 1024);
    }

    #[test]
    fn sparse_rank_between_returns_prev_when_no_gap_remains() {
        // Equal and adjacent neighbours leave no integer between them, so the
        // documented exhaustion behaviour returns `prev` unchanged.
        assert_eq!(sparse_rank_between(Some(7), Some(7)), 7);
        assert_eq!(sparse_rank_between(Some(5), Some(6)), 5);
    }

    #[test]
    fn promote_advances_one_state_and_is_idempotent_at_done() {
        let mut promoted = item("promote-me", BacklogState::Later, 5);
        for expected in [
            BacklogState::Next,
            BacklogState::Now,
            BacklogState::Doing,
            BacklogState::Done,
        ] {
            promoted = promote(&promoted);
            assert_eq!(promoted.state, expected);
            // The rank (position within the destination bucket) carries over.
            assert_eq!(promoted.rank, 5);
            assert_eq!(promoted.id, "promote-me");
            assert_eq!(promoted.body, "body of promote-me");
        }
        // Already done: idempotent, no further advance.
        assert_eq!(promote(&promoted).state, BacklogState::Done);
    }

    #[test]
    fn complete_lands_any_state_in_done() {
        for state in [
            BacklogState::Later,
            BacklogState::Next,
            BacklogState::Now,
            BacklogState::Doing,
            BacklogState::Done,
        ] {
            let original = item("complete-me", state, 7);
            let done = complete(&original, Some(BacklogReason::Merged));
            assert_eq!(done.state, BacklogState::Done, "from {state:?}");
            assert_eq!(done.reason, Some(BacklogReason::Merged));
            // The item keeps its rank, id and body; only state and reason change.
            assert_eq!(done.rank, 7);
            assert_eq!(done.id, "complete-me");
            assert_eq!(done.body, "body of complete-me");
        }
    }

    #[test]
    fn complete_records_and_replaces_the_reason() {
        // No reason supplied: the completion stays unrecorded.
        let bare = complete(&item("bare", BacklogState::Now, 1), None);
        assert_eq!(bare.state, BacklogState::Done);
        assert_eq!(bare.reason, None);
        // A supplied reason is recorded, replacing any previously recorded one.
        let already_done = BacklogItem {
            id: "already".into(),
            state: BacklogState::Done,
            rank: 3,
            body: "done".into(),
            reason: Some(BacklogReason::Merged),
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        let dropped = complete(&already_done, Some(BacklogReason::Dropped));
        assert_eq!(dropped.state, BacklogState::Done);
        assert_eq!(dropped.reason, Some(BacklogReason::Dropped));
    }

    #[test]
    fn index_path_resolves_the_apg_trans_layout() {
        let root = Path::new("/repo");
        assert_eq!(
            index_path(root).strip_prefix(root).unwrap(),
            Path::new("apg").join(".trans").join("backlog.db")
        );
    }

    #[test]
    fn index_is_stale_follows_the_item_contents() {
        let key = |byte: u8| [byte; 32];
        // No recorded key (a fresh index, or one from before the key existed):
        // it cannot be trusted.
        assert!(index_is_stale(None, &key(7)));
        // An unchanged queue is current, so the index is served, not rebuilt.
        assert!(!index_is_stale(Some(&key(7)), &key(7)));
        // Any content change (an edit, a deletion, a pull) is stale — including
        // one the file's modification time cannot show.
        assert!(index_is_stale(Some(&key(7)), &key(8)));
        // An empty queue folds to its own stable key and reads as current.
        assert!(!index_is_stale(Some(&key(0)), &key(0)));
        assert!(index_is_stale(Some(&key(0)), &key(7)));
        assert!(index_is_stale(None, &key(0)));
    }

    #[test]
    fn flags_duplicate_rank_within_a_state_but_not_across_states() {
        // Two `next` items share rank 10, so both are flagged; a `later` item
        // carrying the same rank is a different bucket and is never a finding.
        let items = vec![
            item("a", BacklogState::Next, 10),
            item("b", BacklogState::Next, 10),
            item("c", BacklogState::Later, 10),
        ];
        assert_eq!(
            lint(&items, &HashSet::new(), &defined_kinds()),
            vec![
                LintFinding::DuplicateRank {
                    item_id: "a".into(),
                    state: BacklogState::Next,
                    rank: 10,
                },
                LintFinding::DuplicateRank {
                    item_id: "b".into(),
                    state: BacklogState::Next,
                    rank: 10,
                },
            ]
        );
    }

    #[test]
    fn flags_doing_without_a_live_project() {
        // A `doing` item whose id is not a live project is flagged; the one
        // whose id names a live project is not.
        let mut absent = item("gone", BacklogState::Doing, 1);
        absent.substate = Some(DoingStatus::Active);
        let mut live = item("backlog-board", BacklogState::Doing, 2);
        live.substate = Some(DoingStatus::Blocked);
        live.blocked_reason = Some(BlockedReason::Explicit("reprioritised".into()));

        let live_projects: HashSet<String> = ["backlog-board".to_string()].into_iter().collect();
        assert_eq!(
            lint(&[absent, live], &live_projects, &defined_kinds()),
            vec![LintFinding::DoingWithoutLiveProject {
                item_id: "gone".into(),
            }]
        );
    }

    #[test]
    fn flags_done_without_a_recorded_reason() {
        // Only the `done` item with no reason is flagged; one recording a
        // reason is consistent.
        let mut unreasoned = item("unreasoned", BacklogState::Done, 1);
        unreasoned.reason = None;
        let mut reasoned = item("reasoned", BacklogState::Done, 2);
        reasoned.reason = Some(BacklogReason::Merged);

        assert_eq!(
            lint(&[unreasoned, reasoned], &HashSet::new(), &defined_kinds()),
            vec![LintFinding::DoneWithoutReason {
                item_id: "unreasoned".into(),
            }]
        );
    }

    #[test]
    fn flags_a_reason_on_a_non_done_item() {
        // Only the non-done item recording a reason is flagged; a done item
        // recording the same reason is consistent.
        let mut reopened = item("reopened", BacklogState::Next, 1);
        reopened.reason = Some(BacklogReason::Merged);
        let mut finished = item("finished", BacklogState::Done, 2);
        finished.reason = Some(BacklogReason::Merged);

        assert_eq!(
            lint(&[reopened, finished], &HashSet::new(), &defined_kinds()),
            vec![LintFinding::NotDoneWithReason {
                item_id: "reopened".into(),
            }]
        );
    }

    #[test]
    fn a_consistent_queue_produces_no_findings() {
        // Equal ranks live in different states, the doing item's id names a
        // live project, and the done item records its reason: nothing to report.
        let doing = item("backlog-board", BacklogState::Doing, 10);
        let mut done = item("finished", BacklogState::Done, 20);
        done.reason = Some(BacklogReason::Merged);
        let items = vec![
            item("later-1", BacklogState::Later, 10),
            item("later-2", BacklogState::Later, 20),
            item("next-1", BacklogState::Next, 10),
            item("now-1", BacklogState::Now, 10),
            doing,
            done,
        ];

        let live_projects: HashSet<String> = ["backlog-board".to_string()].into_iter().collect();
        assert!(lint(&items, &live_projects, &defined_kinds()).is_empty());
    }

    #[test]
    fn findings_are_ordered_by_kind_then_item_id() {
        // Mixed findings over a shuffled input: they come back grouped by kind
        // (duplicate rank, then doing, then done) and sorted by item id within
        // each group.
        let mut done = item("z-done", BacklogState::Done, 1);
        done.reason = None;
        let doing = item("m-doing", BacklogState::Doing, 2);
        let items = vec![
            done,
            doing,
            item("dup-b", BacklogState::Next, 5),
            item("dup-a", BacklogState::Next, 5),
        ];

        assert_eq!(
            lint(&items, &HashSet::new(), &defined_kinds()),
            vec![
                LintFinding::DuplicateRank {
                    item_id: "dup-a".into(),
                    state: BacklogState::Next,
                    rank: 5,
                },
                LintFinding::DuplicateRank {
                    item_id: "dup-b".into(),
                    state: BacklogState::Next,
                    rank: 5,
                },
                LintFinding::DoingWithoutLiveProject {
                    item_id: "m-doing".into(),
                },
                LintFinding::DoneWithoutReason {
                    item_id: "z-done".into(),
                },
            ]
        );
    }

    #[test]
    fn flags_an_absent_or_undefined_kind() {
        // A legacy item with no `kind:` line and an item naming a stem outside
        // the defined set are each reported; an item carrying a defined kind is
        // not. All three are `later` with distinct ranks, so the kind check is
        // the only finding.
        let defined = item("defined", BacklogState::Later, 1);
        let absent = BacklogItem {
            id: "absent".into(),
            state: BacklogState::Later,
            rank: 2,
            body: "body of absent".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        let undefined = BacklogItem {
            id: "undefined".into(),
            state: BacklogState::Later,
            rank: 3,
            body: "body of undefined".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: Some("unlisted".into()),
            ..Default::default()
        };

        assert_eq!(
            lint(
                &[defined, absent, undefined],
                &HashSet::new(),
                &defined_kinds()
            ),
            vec![
                LintFinding::UnknownKind {
                    item_id: "absent".into(),
                    kind: None,
                },
                LintFinding::UnknownKind {
                    item_id: "undefined".into(),
                    kind: Some("unlisted".into()),
                },
            ]
        );
    }

    #[test]
    fn parses_and_renders_depends_on() {
        // A `depends-on:` metadata line reads into the id list, comma and
        // single space separated and kept in file order.
        let content = "---\nstate: now\nrank: 1\ndepends-on: a, b\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("dependent.md"), content).unwrap();
        assert_eq!(item.depends_on, ["a", "b"]);

        // A single id yields a one-element list.
        let content = "---\nstate: now\nrank: 1\ndepends-on: only\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("dependent.md"), content).unwrap();
        assert_eq!(item.depends_on, ["only"]);

        // An item file predating the field carries no `depends-on:` line and
        // parses to an empty list.
        let content = "---\nstate: now\nrank: 1\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("legacy.md"), content).unwrap();
        assert!(item.depends_on.is_empty());

        // An empty entry — a blank value, or a doubled, leading or trailing
        // comma — is refused, the message naming the item path and the value.
        let path = Path::new("dependent.md");
        for value in ["", "a,,b", ",a", "a,"] {
            let err = parse_depends_on(path, value)
                .expect_err("an empty `depends-on` entry must be refused");
            let message = err.to_string();
            assert!(
                message.contains("`dependent.md`"),
                "the refusal names the item path: {message}"
            );
            assert!(
                message.contains(&format!("empty `depends-on` id in `{value}`")),
                "the refusal names the offending value: {message}"
            );
        }

        // A non-empty list renders exactly one `depends-on:` line, ids in
        // list order, comma plus single space between them.
        let item = BacklogItem {
            id: "dependent".into(),
            state: BacklogState::Now,
            rank: 1,
            body: "Body".into(),
            reason: None,
            depends_on: vec!["a".into(), "b".into()],
            kind: None,
            ..Default::default()
        };
        let rendered = item.render();
        assert_eq!(rendered.matches("depends-on:").count(), 1);
        assert!(rendered.contains("depends-on: a, b\n"));

        // An empty list writes no `depends-on:` line at all.
        let mut empty = item.clone();
        empty.depends_on = Vec::new();
        assert!(!empty.render().contains("depends-on:"));

        // Round-trip: `parse(render(item))` reproduces the same id list.
        let reparsed = BacklogItem::parse(Path::new("dependent.md"), &rendered).unwrap();
        assert_eq!(reparsed.depends_on, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn derives_blocked_until_every_dependency_is_done() {
        // Two unfinished dependencies are both returned, in `depends-on` order.
        let mut dependent = item("dependent", BacklogState::Now, 1);
        dependent.depends_on = vec!["a".into(), "b".into()];
        let all = vec![
            item("a", BacklogState::Now, 1),
            item("b", BacklogState::Next, 2),
            dependent.clone(),
        ];
        assert_eq!(unfinished_depends_on(&dependent, &all), ["a", "b"]);

        // One dependency `done` clears only itself; the other still blocks.
        let all = vec![
            item("a", BacklogState::Done, 1),
            item("b", BacklogState::Next, 2),
            dependent.clone(),
        ];
        assert_eq!(unfinished_depends_on(&dependent, &all), ["b"]);

        // Every dependency `done` leaves the item unblocked.
        let all = vec![
            item("a", BacklogState::Done, 1),
            item("b", BacklogState::Done, 2),
            dependent.clone(),
        ];
        assert!(unfinished_depends_on(&dependent, &all).is_empty());

        // An id naming no item counts as unfinished: a dangling dependency
        // blocks the item.
        let all = vec![item("a", BacklogState::Done, 1), dependent.clone()];
        assert_eq!(unfinished_depends_on(&dependent, &all), ["b"]);

        // An item with no dependencies is never blocked.
        let bare = item("bare", BacklogState::Now, 1);
        assert!(unfinished_depends_on(&bare, std::slice::from_ref(&bare)).is_empty());
    }

    #[test]
    fn refuses_a_self_edge_or_a_cycle_at_write() {
        // The write-time dependency validator is the pair
        // `validate_depends_on(id, depends_on, all) -> Result<()>` (the refused
        // write, message included) over `dependency_cycle(id, depends_on, all)
        // -> Option<Vec<String>>` (the cycle path, `id` first and last).

        // A self-edge is refused, and the message names the item.
        let all = vec![item("x", BacklogState::Now, 1)];
        let err =
            validate_depends_on("x", &["x".into()], &all).expect_err("a self-edge must be refused");
        assert!(err.to_string().contains("`x`"), "{err}");
        assert_eq!(
            dependency_cycle("x", &["x".into()], &all),
            Some(vec!["x".to_string(), "x".to_string()])
        );

        // A two-item cycle is refused: `a` names `b`, the proposal makes `b`
        // name `a` back.
        let mut a = item("a", BacklogState::Now, 1);
        a.depends_on = vec!["b".into()];
        let all = vec![a, item("b", BacklogState::Next, 2)];
        let err = validate_depends_on("b", &["a".into()], &all)
            .expect_err("a two-item cycle must be refused");
        assert!(err.to_string().contains("`b`"), "{err}");
        assert_eq!(
            dependency_cycle("b", &["a".into()], &all),
            Some(vec!["b".to_string(), "a".to_string(), "b".to_string()])
        );

        // A longer cycle is refused the same way: a three-item ring closed by
        // the proposal, with the whole path named in the message.
        let mut a = item("a", BacklogState::Now, 1);
        a.depends_on = vec!["b".into()];
        let mut b = item("b", BacklogState::Now, 2);
        b.depends_on = vec!["c".into()];
        let all = vec![a, b, item("c", BacklogState::Now, 3)];
        let err = validate_depends_on("c", &["a".into()], &all)
            .expect_err("a three-item cycle must be refused");
        assert!(err.to_string().contains("c -> a -> b -> c"), "{err}");

        // An acyclic diamond is accepted: `d` names `b` and `c`, both naming
        // the shared `a` — a shared dependency is not a cycle.
        let mut b = item("b", BacklogState::Now, 1);
        b.depends_on = vec!["a".into()];
        let mut c = item("c", BacklogState::Now, 2);
        c.depends_on = vec!["a".into()];
        let all = vec![item("a", BacklogState::Later, 3), b, c];
        validate_depends_on("d", &["b".into(), "c".into()], &all).expect("a diamond is accepted");
        assert_eq!(dependency_cycle("d", &["b".into(), "c".into()], &all), None);

        // An id naming no item is accepted here: a dangling dependency is
        // lint's finding, never a write refusal.
        validate_depends_on("e", &["ghost".into()], &all)
            .expect("a dangling id is not refused by the write validator");
    }

    #[test]
    fn flags_a_depends_on_self_edge_cycle_and_dangling_id() {
        // One item set carrying every `depends-on` finding kind beside a clean
        // item that contributes nothing. Distinct states and ranks keep the
        // older checks quiet, so these findings are the dependency ones alone.
        let mut self_edge = item("a-self", BacklogState::Now, 1);
        self_edge.depends_on = vec!["a-self".into()];

        let mut a_cycle = item("a-cycle", BacklogState::Now, 2);
        a_cycle.depends_on = vec!["b-cycle".into()];
        let mut b_cycle = item("b-cycle", BacklogState::Now, 3);
        b_cycle.depends_on = vec!["a-cycle".into()];

        let mut one_dangling = item("a-dangling", BacklogState::Now, 4);
        one_dangling.depends_on = vec!["ghost-one".into()];
        let mut two_dangling = item("b-dangling", BacklogState::Now, 5);
        two_dangling.depends_on = vec!["ghost-two".into(), "ghost-three".into()];

        let clean = item("clean", BacklogState::Now, 6);

        let items = vec![
            self_edge,
            a_cycle,
            b_cycle,
            one_dangling,
            two_dangling,
            clean,
        ];

        let findings = lint(&items, &HashSet::new(), &defined_kinds());

        // A self-edge is the precise finding only: the one-element cycle
        // `dependency_cycle` also sees never rides along beside it.
        assert_eq!(
            findings
                .iter()
                .filter(|finding| finding.item_id() == "a-self")
                .collect::<Vec<_>>(),
            [&LintFinding::DependsOnSelfEdge {
                item_id: "a-self".into(),
            }]
        );

        // The two-item ring reports the walked path on both items, its own id
        // first and last, and the whole list comes back ordered by kind then
        // item id: self-edge (3), then the cycle (4), then the dangling ids
        // (5) — the two for `b-dangling` kept in its own `depends-on` order.
        assert_eq!(
            findings,
            vec![
                LintFinding::DependsOnSelfEdge {
                    item_id: "a-self".into(),
                },
                LintFinding::DependsOnCycle {
                    item_id: "a-cycle".into(),
                    path: vec!["a-cycle".into(), "b-cycle".into(), "a-cycle".into()],
                },
                LintFinding::DependsOnCycle {
                    item_id: "b-cycle".into(),
                    path: vec!["b-cycle".into(), "a-cycle".into(), "b-cycle".into()],
                },
                LintFinding::DependsOnDangling {
                    item_id: "a-dangling".into(),
                    missing: "ghost-one".into(),
                },
                LintFinding::DependsOnDangling {
                    item_id: "b-dangling".into(),
                    missing: "ghost-two".into(),
                },
                LintFinding::DependsOnDangling {
                    item_id: "b-dangling".into(),
                    missing: "ghost-three".into(),
                },
            ]
        );

        // The clean item contributes nothing.
        assert!(findings.iter().all(|finding| finding.item_id() != "clean"));
    }

    #[test]
    fn done_satisfies_dependency_whatever_its_reason() {
        // One target per shape: `merged`/`dropped` are done and satisfied,
        // `open` is not done, `ghost` names no item.
        let mut merged = item("merged", BacklogState::Done, 1);
        merged.reason = Some(BacklogReason::Merged);
        let mut dropped = item("dropped", BacklogState::Done, 2);
        dropped.reason = Some(BacklogReason::Dropped);
        let open = item("open", BacklogState::Doing, 3);
        let all = vec![merged, dropped, open];

        let mut dependent = item("dependent", BacklogState::Now, 4);
        dependent.depends_on = vec![
            "merged".into(),
            "dropped".into(),
            "open".into(),
            "ghost".into(),
        ];
        assert_eq!(unfinished_depends_on(&dependent, &all), ["open", "ghost"]);

        // Each done target clears its own dependency on its own.
        let mut on_merged = item("on-merged", BacklogState::Now, 5);
        on_merged.depends_on = vec!["merged".into()];
        assert!(unfinished_depends_on(&on_merged, &all).is_empty());

        let mut on_dropped = item("on-dropped", BacklogState::Now, 6);
        on_dropped.depends_on = vec!["dropped".into()];
        assert!(unfinished_depends_on(&on_dropped, &all).is_empty());
    }

    #[test]
    fn parses_doing_substate_and_blocked_reason() {
        // A `doing` item with no `substate:` line parses to `None` and reads active.
        let content = "---\nstate: doing\nrank: 1\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("item.md"), content).unwrap();
        assert_eq!(item.substate, None);
        assert_eq!(item.effective_doing_status(), DoingStatus::Active);
        assert_eq!(item.blocked_reason, None);

        // An explicit `substate: active`.
        let content = "---\nstate: doing\nrank: 1\nsubstate: active\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("item.md"), content).unwrap();
        assert_eq!(item.substate, Some(DoingStatus::Active));
        assert_eq!(item.effective_doing_status(), DoingStatus::Active);

        // `substate: blocked` with the dependency marker.
        let content =
            "---\nstate: doing\nrank: 1\nsubstate: blocked\nblocked: dependency\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("item.md"), content).unwrap();
        assert_eq!(item.substate, Some(DoingStatus::Blocked));
        assert_eq!(item.blocked_reason, Some(BlockedReason::Dependency));
        assert_eq!(item.effective_doing_status(), DoingStatus::Blocked);

        // `substate: blocked` with an explicit reason text.
        let content = "---\nstate: doing\nrank: 1\nsubstate: blocked\nblocked: reason reprioritised\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("item.md"), content).unwrap();
        assert_eq!(item.substate, Some(DoingStatus::Blocked));
        assert_eq!(
            item.blocked_reason,
            Some(BlockedReason::Explicit("reprioritised".into()))
        );

        // An unknown `substate:` word is refused.
        let content = "---\nstate: doing\nrank: 1\nsubstate: paused\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());

        // An unknown `blocked:` record is refused.
        let content =
            "---\nstate: doing\nrank: 1\nsubstate: blocked\nblocked: waiting\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("item.md"), content).is_err());
    }

    #[test]
    fn reports_a_legacy_two_doing_queue_without_coercing() {
        // Two parsed `doing` files with no `substate:` line form a legacy
        // two-doing queue: `legacy_doing_ids` reports both ids in queue order,
        // and `lint` flags each as a legacy doing item with no sub-state.
        // An absent sub-state reads as active, so each item is also a
        // multiple-active doing finding (kind rank 8 before legacy rank 10,
        // item id sorted within each rank).
        let zeta_content = "---\nstate: doing\nrank: 1\nkind: feature\n---\nbody of zeta\n";
        let alpha_content = "---\nstate: doing\nrank: 2\nkind: feature\n---\nbody of alpha\n";
        let legacy = vec![
            BacklogItem::parse(Path::new("zeta.md"), zeta_content).unwrap(),
            BacklogItem::parse(Path::new("alpha.md"), alpha_content).unwrap(),
        ];

        assert_eq!(legacy_doing_ids(&legacy), ["zeta", "alpha"]);

        let live_projects: HashSet<String> = ["zeta".to_string(), "alpha".to_string()]
            .into_iter()
            .collect();
        let findings = lint(&legacy, &live_projects, &defined_kinds());
        assert_eq!(
            findings,
            vec![
                LintFinding::MultipleActiveDoing {
                    item_id: "alpha".into(),
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "zeta".into(),
                },
                LintFinding::LegacyDoingWithoutSubstate {
                    item_id: "alpha".into(),
                },
                LintFinding::LegacyDoingWithoutSubstate {
                    item_id: "zeta".into(),
                },
            ]
        );

        // `lint` neither coerces nor writes a sub-state: the parsed items keep
        // their raw absent sub-state and still read as active.
        for item in &legacy {
            assert_eq!(item.substate, None);
            assert_eq!(item.effective_doing_status(), DoingStatus::Active);
        }

        // A single sub-state-less `doing` item is threshold-free in
        // `legacy_doing_ids` but below the two-item threshold `lint` applies,
        // so `lint` emits no legacy finding (nor a multiple-active one).
        let solo_content = "---\nstate: doing\nrank: 1\nkind: feature\n---\nbody of solo\n";
        let solo = vec![BacklogItem::parse(Path::new("solo.md"), solo_content).unwrap()];

        assert_eq!(legacy_doing_ids(&solo), ["solo"]);

        let live_projects: HashSet<String> = ["solo".to_string()].into_iter().collect();
        let findings = lint(&solo, &live_projects, &defined_kinds());
        assert!(findings.is_empty(), "findings: {findings:?}");
        assert_eq!(solo[0].substate, None);
        assert_eq!(solo[0].effective_doing_status(), DoingStatus::Active);
    }

    #[test]
    fn flags_multiple_active_and_unrecorded_blocked_doing() {
        // Two explicit `doing.active` items: each gets a `MultipleActiveDoing`
        // finding, and neither is legacy because both record a sub-state.
        let active_a = BacklogItem::parse(
            Path::new("active-a.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\nsubstate: active\n---\nbody of active-a\n",
        )
        .unwrap();
        let active_b = BacklogItem::parse(
            Path::new("active-b.md"),
            "---\nstate: doing\nrank: 2\nkind: feature\nsubstate: active\n---\nbody of active-b\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["active-a".to_string(), "active-b".to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            lint(&[active_a, active_b], &live_projects, &defined_kinds()),
            vec![
                LintFinding::MultipleActiveDoing {
                    item_id: "active-a".into(),
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "active-b".into(),
                },
            ]
        );

        // The same pair with no `substate:` line reads as active and is also
        // legacy: each gets a `LegacyDoingWithoutSubstate` beside its
        // `MultipleActiveDoing` finding.
        let legacy_a = BacklogItem::parse(
            Path::new("legacy-a.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\n---\nbody of legacy-a\n",
        )
        .unwrap();
        let legacy_b = BacklogItem::parse(
            Path::new("legacy-b.md"),
            "---\nstate: doing\nrank: 2\nkind: feature\n---\nbody of legacy-b\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["legacy-a".to_string(), "legacy-b".to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            lint(&[legacy_a, legacy_b], &live_projects, &defined_kinds()),
            vec![
                LintFinding::MultipleActiveDoing {
                    item_id: "legacy-a".into(),
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "legacy-b".into(),
                },
                LintFinding::LegacyDoingWithoutSubstate {
                    item_id: "legacy-a".into(),
                },
                LintFinding::LegacyDoingWithoutSubstate {
                    item_id: "legacy-b".into(),
                },
            ]
        );

        // A single `doing.active` item yields no finding.
        let solo = BacklogItem::parse(
            Path::new("solo.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\nsubstate: active\n---\nbody of solo\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["solo".to_string()].into_iter().collect();
        assert!(lint(&[solo], &live_projects, &defined_kinds()).is_empty());

        // A `doing.blocked` item with neither a recorded reason nor a
        // dependency-blocked marker is flagged.
        let unrecorded = BacklogItem::parse(
            Path::new("unrecorded.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\nsubstate: blocked\n---\nbody of unrecorded\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["unrecorded".to_string()].into_iter().collect();
        assert_eq!(
            lint(&[unrecorded], &live_projects, &defined_kinds()),
            vec![LintFinding::BlockedWithoutReason {
                item_id: "unrecorded".into(),
            }]
        );

        // A recorded explicit reason makes the blocked item valid.
        let reasoned = BacklogItem::parse(
            Path::new("reasoned.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\nsubstate: blocked\nblocked: reason reprioritised\n---\nbody of reasoned\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["reasoned".to_string()].into_iter().collect();
        assert!(lint(&[reasoned], &live_projects, &defined_kinds()).is_empty());

        // A dependency-blocked marker makes the blocked item valid with an
        // unfinished dependency and with every dependency done.
        let next_dep = BacklogItem::parse(
            Path::new("next-dep.md"),
            "---\nstate: next\nrank: 1\nkind: feature\n---\nbody of next-dep\n",
        )
        .unwrap();
        let waiting = BacklogItem::parse(
            Path::new("waiting.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\nsubstate: blocked\nblocked: dependency\ndepends-on: next-dep\n---\nbody of waiting\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["waiting".to_string()].into_iter().collect();
        assert!(lint(&[waiting, next_dep], &live_projects, &defined_kinds()).is_empty());

        let finished = BacklogItem::parse(
            Path::new("finished.md"),
            "---\nstate: done\nrank: 1\nkind: feature\nreason: merged\n---\nbody of finished\n",
        )
        .unwrap();
        let resolved = BacklogItem::parse(
            Path::new("resolved.md"),
            "---\nstate: doing\nrank: 2\nkind: feature\nsubstate: blocked\nblocked: dependency\ndepends-on: finished\n---\nbody of resolved\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["resolved".to_string()].into_iter().collect();
        assert!(lint(&[resolved, finished], &live_projects, &defined_kinds()).is_empty());

        // Existing lint findings still appear beside the new ones: two `now`
        // items sharing a rank report `DuplicateRank` (kind rank 0) ahead of
        // the two `MultipleActiveDoing` findings (kind rank 8).
        let active_a = BacklogItem::parse(
            Path::new("active-a.md"),
            "---\nstate: doing\nrank: 1\nkind: feature\nsubstate: active\n---\nbody of active-a\n",
        )
        .unwrap();
        let active_b = BacklogItem::parse(
            Path::new("active-b.md"),
            "---\nstate: doing\nrank: 2\nkind: feature\nsubstate: active\n---\nbody of active-b\n",
        )
        .unwrap();
        let now_a = BacklogItem::parse(
            Path::new("now-a.md"),
            "---\nstate: now\nrank: 7\nkind: feature\n---\nbody of now-a\n",
        )
        .unwrap();
        let now_b = BacklogItem::parse(
            Path::new("now-b.md"),
            "---\nstate: now\nrank: 7\nkind: feature\n---\nbody of now-b\n",
        )
        .unwrap();
        let live_projects: HashSet<String> = ["active-a".to_string(), "active-b".to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            lint(
                &[active_a, active_b, now_a, now_b],
                &live_projects,
                &defined_kinds()
            ),
            vec![
                LintFinding::DuplicateRank {
                    item_id: "now-a".into(),
                    state: BacklogState::Now,
                    rank: 7,
                },
                LintFinding::DuplicateRank {
                    item_id: "now-b".into(),
                    state: BacklogState::Now,
                    rank: 7,
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "active-a".into(),
                },
                LintFinding::MultipleActiveDoing {
                    item_id: "active-b".into(),
                },
            ]
        );
    }
}

/// Two-or-more-unit wiring: the renderer feeding the parser, asserted as an
/// exact round-trip back to the same item model.
mod int {
    use super::*;

    #[test]
    fn round_trips_a_minimal_item() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Later,
            rank: 0,
            body: "A minimal item".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        });
    }

    #[test]
    fn round_trips_an_item_with_a_kind() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Next,
            rank: 9,
            body: "A spike to investigate".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: Some("spike".to_string()),
            ..Default::default()
        });
    }

    #[test]
    fn round_trips_an_item_with_a_reason() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Done,
            rank: 100,
            body: "Completed".into(),
            reason: Some(BacklogReason::Merged),
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        });
    }

    #[test]
    fn round_trips_an_item_with_a_release_bucket() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Doing,
            rank: 42,
            body: "Claimed by a project".into(),
            bucket: Some(BacklogState::Next),
            reason: None,
            depends_on: Vec::new(),
            ..Default::default()
        });
    }

    #[test]
    fn round_trips_an_item_with_a_dropped_reason() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Done,
            rank: 7,
            body: "Dropped after a project link".into(),
            reason: Some(BacklogReason::Dropped),
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        });
    }

    #[test]
    fn round_trips_a_multiline_body() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Next,
            rank: 3,
            body: "First line\nSecond line\nThird line".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        });
    }

    #[test]
    fn round_trips_every_state() {
        for state in [
            BacklogState::Later,
            BacklogState::Next,
            BacklogState::Now,
            BacklogState::Doing,
            BacklogState::Done,
        ] {
            assert_round_trip(BacklogItem {
                id: "round-trip".into(),
                state,
                rank: 11,
                body: "Body".into(),
                reason: None,
                depends_on: Vec::new(),
                kind: None,
                ..Default::default()
            });
        }
    }

    #[test]
    fn ordered_walks_states_then_rank_then_id() {
        // Deliberately shuffled across all five states, with equal-rank items
        // in `now` to exercise the id tiebreak.
        let items = vec![
            item("done-8", BacklogState::Done, 8),
            item("later-5", BacklogState::Later, 5),
            item("next-3", BacklogState::Next, 3),
            item("now-10", BacklogState::Now, 10),
            item("doing-0", BacklogState::Doing, 0),
            item("later-1", BacklogState::Later, 1),
            item("now-2", BacklogState::Now, 2),
            item("tie-b", BacklogState::Now, 5),
            item("tie-a", BacklogState::Now, 5),
        ];

        let ids: Vec<&str> = ordered(&items)
            .into_iter()
            .map(|item| item.id.as_str())
            .collect();

        assert_eq!(
            ids,
            vec![
                "later-1", "later-5", // later, rank ascending
                "next-3",  // next
                "now-2", "tie-a", "tie-b", "now-10",  // now, rank then id
                "doing-0", // doing
                "done-8",  // done
            ]
        );
    }

    #[test]
    fn move_item_rebuckets_only_the_moved_item() {
        // Move into `now` when it already holds neighbours at ranks 100 and
        // 200: the moved item slots between them, carrying its identity over.
        let source = BacklogItem {
            id: "move-me".into(),
            state: BacklogState::Later,
            rank: 1,
            body: "Move me".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            ..Default::default()
        };
        let moved = move_item(&source, BacklogState::Now, Some(100), Some(200));
        assert_eq!(moved.state, BacklogState::Now);
        assert_eq!(moved.rank, 150);
        assert_eq!(moved.id, source.id);
        assert_eq!(moved.body, source.body);
        assert_eq!(moved.reason, source.reason);
        // The source is untouched, so no other item is renumbered.
        assert_eq!(source.state, BacklogState::Later);
        assert_eq!(source.rank, 1);

        // Move back out of `now` to the top of `later` (no `prev` neighbour).
        let leaving_now = item("leaving-now", BacklogState::Now, 200);
        let moved_out = move_item(&leaving_now, BacklogState::Later, None, Some(10));
        assert_eq!(moved_out.state, BacklogState::Later);
        assert_eq!(moved_out.rank, 10 - 1024);
        assert_eq!(moved_out.id, "leaving-now");
        assert_eq!(leaving_now.state, BacklogState::Now);
        assert_eq!(leaving_now.rank, 200);
    }

    #[test]
    fn round_trips_depends_on() {
        // A two-id list survives the parse → render → parse wiring: the ids
        // come back in file order, unchanged.
        let dependent = BacklogItem {
            id: "dependent".into(),
            state: BacklogState::Now,
            rank: 1,
            body: "Waits on a and b".into(),
            reason: None,
            depends_on: vec!["a".into(), "b".into()],
            kind: None,
            ..Default::default()
        };
        let reparsed = BacklogItem::parse(Path::new("dependent.md"), &dependent.render()).unwrap();
        assert_eq!(reparsed.depends_on, ["a", "b"]);

        // Beside its two named dependencies, both unfinished, the item reports
        // both as unfinished.
        let a = item("a", BacklogState::Now, 1);
        let b = item("b", BacklogState::Next, 2);
        let queue = vec![a.clone(), b.clone(), reparsed.clone()];
        assert_eq!(unfinished_depends_on(&reparsed, &queue), ["a", "b"]);

        // Completing `a` clears only `a`: the dependent keeps both ids and only
        // `b` remains unfinished.
        let a_done = complete(&a, Some(BacklogReason::Merged));
        let queue = vec![a_done.clone(), b.clone(), reparsed.clone()];
        assert_eq!(reparsed.depends_on, ["a", "b"]);
        assert_eq!(unfinished_depends_on(&reparsed, &queue), ["b"]);

        // Completing `b` too leaves the dependent's id list intact — the edge
        // survives its targets' completion rather than being pruned — while
        // nothing is unfinished.
        let b_done = complete(&b, Some(BacklogReason::Dropped));
        let queue = vec![a_done, b_done, reparsed.clone()];
        assert_eq!(reparsed.depends_on, ["a", "b"]);
        assert!(unfinished_depends_on(&reparsed, &queue).is_empty());
    }

    #[test]
    fn round_trips_doing_substate_and_blocked_reason() {
        // An explicitly active doing item.
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Doing,
            rank: 1,
            body: "Active".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            substate: Some(DoingStatus::Active),
            blocked_reason: None,
            ..Default::default()
        });

        // A dependency-marker blocked doing item.
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Doing,
            rank: 2,
            body: "Blocked on a dependency".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            substate: Some(DoingStatus::Blocked),
            blocked_reason: Some(BlockedReason::Dependency),
            ..Default::default()
        });

        // A blocked doing item carrying an explicit reason.
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Doing,
            rank: 3,
            body: "Blocked explicitly".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            substate: Some(DoingStatus::Blocked),
            blocked_reason: Some(BlockedReason::Explicit("reprioritised".into())),
            ..Default::default()
        });

        // A sub-state-less doing item keeps `substate: None` through
        // render→parse.
        let legacy = BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Doing,
            rank: 4,
            body: "Legacy doing".into(),
            reason: None,
            depends_on: Vec::new(),
            kind: None,
            substate: None,
            blocked_reason: None,
            ..Default::default()
        };
        let parsed = BacklogItem::parse(Path::new("round-trip.md"), &legacy.render()).unwrap();
        assert_eq!(parsed.substate, None);
        assert_eq!(parsed, legacy);
    }
}
