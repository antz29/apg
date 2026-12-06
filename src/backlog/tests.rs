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
/// given id, state and rank, a body derived from the id, and no reason or
/// project link.
fn item(id: &str, state: BacklogState, rank: i64) -> BacklogItem {
    BacklogItem {
        id: id.into(),
        state,
        rank,
        body: format!("body of {id}"),
        bucket: None,
        reason: None,
        project: None,
    }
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
    fn parses_optional_reason_and_project_when_present() {
        let content =
            "---\nstate: done\nrank: 7\nreason: merged\nproject: backlog-board\n---\ndone\n";
        let item = BacklogItem::parse(Path::new("thing.md"), content).unwrap();
        assert_eq!(item.reason, Some(BacklogReason::Merged));
        assert_eq!(item.project.as_deref(), Some("backlog-board"));
    }

    #[test]
    fn parses_optional_fields_as_absent() {
        let content = "---\nstate: next\nrank: 2\n---\nan idea\n";
        let item = BacklogItem::parse(Path::new("idea.md"), content).unwrap();
        assert_eq!(item.bucket, None);
        assert_eq!(item.reason, None);
        assert_eq!(item.project, None);
    }

    #[test]
    fn parses_the_optional_release_bucket() {
        let content =
            "---\nstate: doing\nrank: 3\nbucket: next\nproject: backlog-board\n---\nbody\n";
        let item = BacklogItem::parse(Path::new("claimed.md"), content).unwrap();
        assert_eq!(item.bucket, Some(BacklogState::Next));
    }

    #[test]
    fn rejects_an_unknown_bucket_state() {
        let content = "---\nstate: doing\nrank: 3\nbucket: someday\n---\nbody\n";
        assert!(BacklogItem::parse(Path::new("claimed.md"), content).is_err());
    }

    #[test]
    fn render_emits_the_bucket_beside_reason_and_project() {
        let item = BacklogItem {
            id: "claimed".into(),
            state: BacklogState::Doing,
            rank: 4,
            body: "Claimed".into(),
            bucket: Some(BacklogState::Now),
            reason: None,
            project: Some("some-project".into()),
        };
        assert_eq!(
            item.render(),
            "---\nstate: doing\nrank: 4\nbucket: now\nproject: some-project\n---\nClaimed\n"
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
            bucket: None,
            reason: None,
            project: None,
        };
        assert_eq!(item.render(), "---\nstate: now\nrank: 5\n---\nShip it\n");
    }

    #[test]
    fn render_includes_reason_and_project_when_set() {
        let item = BacklogItem {
            id: "ignored-for-render".into(),
            state: BacklogState::Done,
            rank: 9,
            body: "Finished".into(),
            bucket: None,
            reason: Some(BacklogReason::Dropped),
            project: Some("some-project".into()),
        };
        assert_eq!(
            item.render(),
            "---\nstate: done\nrank: 9\nreason: dropped\nproject: some-project\n---\nFinished\n"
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
            bucket: None,
            reason: Some(BacklogReason::Merged),
            project: None,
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
    fn index_is_stale_follows_the_item_timestamps() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        // No item files: there is nothing newer to follow, so never stale.
        assert!(!index_is_stale(Some(at(100)), None));
        assert!(!index_is_stale(None, None));
        // Item files with a missing index: the index cannot be trusted.
        assert!(index_is_stale(None, Some(at(100))));
        // Only a strictly newer item invalidates the index.
        assert!(index_is_stale(Some(at(100)), Some(at(101))));
        assert!(!index_is_stale(Some(at(100)), Some(at(100))));
        assert!(!index_is_stale(Some(at(100)), Some(at(99))));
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
            lint(&items, &HashSet::new()),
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
        // A `doing` item naming no project is flagged, as is one naming an
        // absent project; the one naming a live project is not.
        let mut unlinked = item("unlinked", BacklogState::Doing, 1);
        unlinked.project = None;
        let mut stale = item("stale", BacklogState::Doing, 2);
        stale.project = Some("gone".into());
        let mut live = item("live", BacklogState::Doing, 3);
        live.project = Some("backlog-board".into());

        let live_projects: HashSet<String> = ["backlog-board".to_string()].into_iter().collect();
        assert_eq!(
            lint(&[unlinked, stale, live], &live_projects),
            vec![
                LintFinding::DoingWithoutLiveProject {
                    item_id: "stale".into(),
                    project: Some("gone".into()),
                },
                LintFinding::DoingWithoutLiveProject {
                    item_id: "unlinked".into(),
                    project: None,
                },
            ]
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
            lint(&[unreasoned, reasoned], &HashSet::new()),
            vec![LintFinding::DoneWithoutReason {
                item_id: "unreasoned".into(),
            }]
        );
    }

    #[test]
    fn a_consistent_queue_produces_no_findings() {
        // Equal ranks live in different states, the doing item names a live
        // project, and the done item records its reason: nothing to report.
        let mut doing = item("in-flight", BacklogState::Doing, 10);
        doing.project = Some("backlog-board".into());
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
        assert!(lint(&items, &live_projects).is_empty());
    }

    #[test]
    fn findings_are_ordered_by_kind_then_item_id() {
        // Mixed findings over a shuffled input: they come back grouped by kind
        // (duplicate rank, then doing, then done) and sorted by item id within
        // each group.
        let mut done = item("z-done", BacklogState::Done, 1);
        done.reason = None;
        let mut doing = item("m-doing", BacklogState::Doing, 2);
        doing.project = None;
        let items = vec![
            done,
            doing,
            item("dup-b", BacklogState::Next, 5),
            item("dup-a", BacklogState::Next, 5),
        ];

        assert_eq!(
            lint(&items, &HashSet::new()),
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
                    project: None,
                },
                LintFinding::DoneWithoutReason {
                    item_id: "z-done".into(),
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
            bucket: None,
            reason: None,
            project: None,
        });
    }

    #[test]
    fn round_trips_an_item_with_a_reason() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Done,
            rank: 100,
            body: "Completed".into(),
            bucket: None,
            reason: Some(BacklogReason::Merged),
            project: None,
        });
    }

    #[test]
    fn round_trips_an_item_with_a_project_link() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Doing,
            rank: 42,
            body: "Claimed by a project".into(),
            bucket: Some(BacklogState::Next),
            reason: None,
            project: Some("backlog-board".into()),
        });
    }

    #[test]
    fn round_trips_an_item_with_a_reason_and_a_project_link() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Done,
            rank: 7,
            body: "Dropped after a project link".into(),
            bucket: None,
            reason: Some(BacklogReason::Dropped),
            project: Some("some-project".into()),
        });
    }

    #[test]
    fn round_trips_a_multiline_body() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Next,
            rank: 3,
            body: "First line\nSecond line\nThird line".into(),
            bucket: None,
            reason: None,
            project: None,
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
                bucket: None,
                reason: None,
                project: None,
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
            bucket: None,
            reason: None,
            project: Some("backlog-board".into()),
        };
        let moved = move_item(&source, BacklogState::Now, Some(100), Some(200));
        assert_eq!(moved.state, BacklogState::Now);
        assert_eq!(moved.rank, 150);
        assert_eq!(moved.id, source.id);
        assert_eq!(moved.body, source.body);
        assert_eq!(moved.project, source.project);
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
}
