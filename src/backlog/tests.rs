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
/// kind, and no reason.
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

/// Builds a `Vec<String>` from string literals for the pure decision-table
/// arguments (item ids, tracked paths, CLI args).
fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

/// One `mode_switch_plan` local-mode decision-table row: `(gitignore,
/// config_has_durable, backlog_dir_exists, tracked_before, expected_gitignore,
/// expected_changed)`.
type ModeSwitchLocalCase<'a> = (&'a str, bool, bool, &'a [&'a str], Option<&'a str>, bool);

/// One `dependency_cycle` decision-table row: `(id, depends_on, all, expected)`.
type DependencyCycleCase<'a> = (&'a str, Vec<String>, Vec<BacklogItem>, Option<Vec<String>>);

/// One `doing_substate_label` decision-table row: `(substate, blocked_reason,
/// depends_on, expected_label)`.
type DoingSubstateCase<'a> = (
    Option<DoingStatus>,
    Option<BlockedReason>,
    &'a [&'a str],
    &'a str,
);

/// Builds a `BacklogItem` like [`item`] but carrying the given `depends_on`
/// ids in file order.
fn depending(id: &str, state: BacklogState, rank: i64, depends_on: &[&str]) -> BacklogItem {
    BacklogItem {
        depends_on: strings(depends_on),
        ..item(id, state, rank)
    }
}

/// Builds a `doing` `BacklogItem` with the given sub-state and blocked record,
/// otherwise the shared `item` fixture (kind `feature`).
fn doing_with(
    id: &str,
    rank: i64,
    substate: Option<DoingStatus>,
    blocked_reason: Option<BlockedReason>,
) -> BacklogItem {
    BacklogItem {
        substate,
        blocked_reason,
        ..item(id, BacklogState::Doing, rank)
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
        assert_eq!(parsed.emoji, None);

        let non_merging = "---\nmerge: false\n---\n";
        let parsed = types::BacklogType::parse("spike", non_merging).unwrap();
        assert_eq!(parsed.stem, "spike");
        assert!(!parsed.merge);
        assert_eq!(parsed.emoji, None);

        let themed = "---\nmerge: true\nemoji: 📁\n---\n";
        let parsed = types::BacklogType::parse("theme", themed).unwrap();
        assert_eq!(parsed.stem, "theme");
        assert!(parsed.merge);
        assert_eq!(parsed.emoji, Some("📁".to_string()));

        // A definition with no `merge:` line is refused.
        let absent = "---\nnote: no merge flag\n---\n";
        assert!(types::BacklogType::parse("broken", absent).is_err());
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
    fn escape_decision_table() {
        for (raw, expected) in [
            ("plain", "plain"),
            ("", ""),
            ("a\\b", "a\\\\b"),
            ("a\nb", "a\\nb"),
            ("a\tb", "a\\tb"),
            ("a\\\n\tb", "a\\\\\\n\\tb"),
        ] {
            assert_eq!(escape(raw).as_str(), expected, "raw {raw:?}");
        }
    }

    #[test]
    fn done_reason_label_decision_table() {
        for (reason, expected) in [
            (None, ""),
            (Some(BacklogReason::Merged), "merged"),
            (Some(BacklogReason::Dropped), "dropped"),
        ] {
            assert_eq!(done_reason_label(reason), expected, "reason {reason:?}");
        }
    }

    #[test]
    fn mode_switch_plan_local_decision_table() {
        let cases: [ModeSwitchLocalCase; 9] = [
            ("", false, true, &[], Some("apg/backlog/\n"), true),
            (
                "target\n",
                false,
                false,
                &[],
                Some("target\napg/backlog/\n"),
                true,
            ),
            (
                "target",
                true,
                false,
                &[],
                Some("target\napg/backlog/\n"),
                true,
            ),
            ("target\napg/backlog/\n", true, false, &[], None, false),
            ("  apg/backlog  \n", true, true, &[], None, false),
            ("apg/backlog", true, true, &[], None, false),
            (
                "apg/backlog/archive/\n",
                true,
                false,
                &[],
                Some("apg/backlog/archive/\napg/backlog/\n"),
                true,
            ),
            (
                "apg/backlog/\n",
                true,
                false,
                &["apg/backlog/a.md"],
                None,
                true,
            ),
            ("apg/backlog/\n", false, true, &[], None, true),
        ];
        for (
            gitignore,
            config_has_durable,
            backlog_dir_exists,
            tracked,
            expected_gitignore,
            expected_changed,
        ) in cases
        {
            let tracked = strings(tracked);
            let plan = mode_switch_plan(
                false,
                config_has_durable,
                gitignore,
                "apg/backlog",
                backlog_dir_exists,
                &tracked,
                |_: &str| false,
            );
            assert!(!plan.0, "durable for {gitignore:?}");
            assert_eq!(
                plan.1, !config_has_durable,
                "config_changed for {gitignore:?}"
            );
            assert_eq!(
                plan.2.as_deref(),
                expected_gitignore,
                "gitignore for {gitignore:?}"
            );
            assert!(!plan.3, "stage_backlog for {gitignore:?}");
            assert!(plan.4, "untrack_backlog for {gitignore:?}");
            assert!(plan.5.is_empty(), "stranded for {gitignore:?}");
            assert_eq!(plan.6, expected_changed, "changed for {gitignore:?}");
        }
    }

    #[test]
    fn mode_switch_plan_durable_decision_table() {
        let cases: [(&str, bool, bool, Option<&str>, bool); 8] = [
            ("target\napg/backlog/\n", true, true, Some("target\n"), true),
            ("apg/backlog/\nother\n", true, true, Some("other\n"), true),
            ("apg/backlog/\n", true, true, Some(""), true),
            (
                "  apg/backlog  \ntarget\n",
                true,
                false,
                Some("target\n"),
                true,
            ),
            ("target\n", true, true, None, false),
            ("", true, true, None, false),
            ("target\n", false, true, None, true),
            (
                "target\napg/backlog\ntarget2\napg/backlog/\n",
                true,
                true,
                Some("target\ntarget2\n"),
                true,
            ),
        ];
        let tracked = strings(&["apg/backlog/archive/x.md"]);
        for (
            gitignore,
            config_has_durable,
            backlog_dir_exists,
            expected_gitignore,
            expected_changed,
        ) in cases
        {
            let plan = mode_switch_plan(
                true,
                config_has_durable,
                gitignore,
                "apg/backlog",
                backlog_dir_exists,
                &tracked,
                |_: &str| true,
            );
            assert!(plan.0, "durable for {gitignore:?}");
            assert_eq!(
                plan.1, !config_has_durable,
                "config_changed for {gitignore:?}"
            );
            assert_eq!(
                plan.2.as_deref(),
                expected_gitignore,
                "gitignore for {gitignore:?}"
            );
            assert_eq!(
                plan.3, backlog_dir_exists,
                "stage_backlog for {gitignore:?}"
            );
            assert!(!plan.4, "untrack_backlog for {gitignore:?}");
            assert!(plan.5.is_empty(), "stranded for {gitignore:?}");
            assert_eq!(plan.6, expected_changed, "changed for {gitignore:?}");
        }
    }

    #[test]
    fn mode_switch_plan_local_stranded_archive_is_sorted_deduped_and_filtered() {
        let tracked = strings(&[
            "apg/backlog/a.md",
            "apg/backlog/archive/z.md",
            "apg/backlog/archive/a.md",
            "apg/backlog/archive/a.md",
            "apg/backlog/archive/gone.md",
            "apg/backlog/archivex/keep.md",
        ]);
        let plan = mode_switch_plan(
            false,
            true,
            "apg/backlog/\n",
            "apg/backlog",
            true,
            &tracked,
            |path: &str| path != "apg/backlog/archive/gone.md",
        );
        assert_eq!(
            plan.5,
            strings(&["apg/backlog/archive/a.md", "apg/backlog/archive/z.md"])
        );

        let tracked = strings(&["custom/queue/archive/b.md", "apg/backlog/archive/a.md"]);
        let plan = mode_switch_plan(
            false,
            true,
            "custom/queue/\nignore-apg-backlog\n",
            "custom/queue",
            false,
            &tracked,
            |_: &str| true,
        );
        assert_eq!(plan.5, strings(&["custom/queue/archive/b.md"]));
        assert_eq!(
            plan.2,
            Some("custom/queue/\nignore-apg-backlog\napg/backlog/\n".to_string())
        );
    }

    #[test]
    fn parse_derives_the_id_from_each_file_name_shape_table() {
        let content = "---\nstate: now\nrank: 1\n---\nbody\n";
        for (path, expected_id) in [
            ("item.md", "item"),
            ("apg/backlog/item.md", "item"),
            ("apg/backlog/nested-id.md", "nested-id"),
            ("dir/a/b/multi.dot.id.md", "multi.dot.id"),
            ("item", "item"),
        ] {
            let parsed = BacklogItem::parse(Path::new(path), content).unwrap();
            assert_eq!(parsed.id, expected_id, "path `{path}`");
        }

        // A body that looks like an id never wins over the file name.
        let content = "---\nstate: now\nrank: 3\n---\nid: some-other-id\n";
        let parsed = BacklogItem::parse(Path::new("real-id.md"), content).unwrap();
        assert_eq!(parsed.id, "real-id");
    }

    #[test]
    fn parse_ignores_a_legacy_bucket_line_across_every_state_table() {
        for (state_word, expected) in [
            ("later", BacklogState::Later),
            ("next", BacklogState::Next),
            ("now", BacklogState::Now),
            ("doing", BacklogState::Doing),
            ("done", BacklogState::Done),
        ] {
            for bucket in ["later", "next", "now", "doing", "done", "someday", ""] {
                let content = format!(
                    "---\nstate: {state_word}\nrank: 12\nbucket: {bucket}\n---\nbody {state_word}\n"
                );
                let parsed = BacklogItem::parse(Path::new("legacy.md"), &content).unwrap();
                assert_eq!(
                    parsed.state, expected,
                    "state `{state_word}` bucket `{bucket}`"
                );
                assert_eq!(parsed.rank, 12);
                assert_eq!(parsed.body, format!("body {state_word}"));
                assert_eq!(parsed.reason, None);
                assert_eq!(parsed.kind, None);
            }
        }
    }

    #[test]
    fn render_emits_optional_fields_in_canonical_order_table() {
        let mut full = BacklogItem {
            id: "full".into(),
            state: BacklogState::Doing,
            rank: 7,
            body: "Body".into(),
            reason: Some(BacklogReason::Dropped),
            depends_on: vec!["dep-2".into(), "dep-1".into()],
            kind: Some("feature".into()),
            substate: Some(DoingStatus::Blocked),
            blocked_reason: Some(BlockedReason::Explicit("waiting".into())),
        };
        assert_eq!(
            full.render(),
            "---\nstate: doing\nrank: 7\nkind: feature\nsubstate: blocked\nblocked: reason waiting\nreason: dropped\ndepends-on: dep-2, dep-1\n---\nBody\n"
        );

        full.blocked_reason = Some(BlockedReason::Dependency);
        assert!(full.render().contains("blocked: dependency\n"));

        // Minimal canonical render: `id` is carried by the file name, so it
        // never appears in the body.
        assert_eq!(
            BacklogItem {
                id: "ignored-for-render".into(),
                state: BacklogState::Now,
                rank: 5,
                body: "Ship it".into(),
                reason: None,
                depends_on: Vec::new(),
                kind: None,
                ..Default::default()
            }
            .render(),
            "---\nstate: now\nrank: 5\n---\nShip it\n"
        );

        // A reason alone renders in canonical order after the required fields.
        assert_eq!(
            BacklogItem {
                id: "ignored-for-render".into(),
                state: BacklogState::Done,
                rank: 9,
                body: "Finished".into(),
                reason: Some(BacklogReason::Dropped),
                depends_on: Vec::new(),
                kind: None,
                ..Default::default()
            }
            .render(),
            "---\nstate: done\nrank: 9\nreason: dropped\n---\nFinished\n"
        );
    }

    #[test]
    fn render_never_emits_a_legacy_bucket_line_table() {
        for state in [
            BacklogState::Later,
            BacklogState::Next,
            BacklogState::Now,
            BacklogState::Doing,
            BacklogState::Done,
        ] {
            for kind in [None, Some("feature")] {
                let case = BacklogItem {
                    id: "bucketless".into(),
                    state,
                    rank: 3,
                    body: "body".into(),
                    reason: Some(BacklogReason::Merged),
                    depends_on: vec!["dep".into()],
                    kind: kind.map(str::to_string),
                    ..Default::default()
                };
                let rendered = case.render();
                assert!(
                    !rendered.contains("bucket:"),
                    "state {state:?} kind {kind:?}: {rendered}"
                );
                assert!(
                    rendered.contains(&format!("state: {}\n", state.as_str())),
                    "state {state:?} kind {kind:?}: {rendered}"
                );
            }
        }

        let claimed = BacklogItem {
            id: "claimed".into(),
            state: BacklogState::Doing,
            rank: 4,
            body: "Claimed".into(),
            reason: None,
            depends_on: Vec::new(),
            ..Default::default()
        };
        let rendered = claimed.render();
        assert_eq!(rendered, "---\nstate: doing\nrank: 4\n---\nClaimed\n");
        assert!(!rendered.contains("bucket:"));
    }

    #[test]
    fn ordered_decision_table() {
        let ranks = |rows: &[(&str, i64)]| -> Vec<BacklogItem> {
            rows.iter()
                .map(|(id, rank)| item(id, BacklogState::Now, *rank))
                .collect()
        };
        let cases: [(Vec<BacklogItem>, Vec<&str>); 6] = [
            (Vec::new(), Vec::new()),
            (vec![item("only", BacklogState::Now, 5)], vec!["only"]),
            // State ordinal decides before rank: a lower state outranks any rank.
            (
                vec![
                    item("done-low", BacklogState::Done, -100),
                    item("doing-low", BacklogState::Doing, -50),
                    item("now-low", BacklogState::Now, -1),
                    item("next-low", BacklogState::Next, 0),
                    item("later-high", BacklogState::Later, i64::MAX),
                ],
                vec!["later-high", "next-low", "now-low", "doing-low", "done-low"],
            ),
            // Rank then id ascend within a state.
            (
                ranks(&[("five", 5), ("neg", -1), ("zero", 0)]),
                vec!["neg", "zero", "five"],
            ),
            (
                ranks(&[("tie-b", 2), ("tie-a", 2), ("first", 1)]),
                vec!["first", "tie-a", "tie-b"],
            ),
            // Deliberately shuffled across all five states, with equal-rank
            // items in `now` to exercise the id tiebreak.
            (
                vec![
                    item("done-8", BacklogState::Done, 8),
                    item("later-5", BacklogState::Later, 5),
                    item("next-3", BacklogState::Next, 3),
                    item("now-10", BacklogState::Now, 10),
                    item("doing-0", BacklogState::Doing, 0),
                    item("later-1", BacklogState::Later, 1),
                    item("now-2", BacklogState::Now, 2),
                    item("tie-b", BacklogState::Now, 5),
                    item("tie-a", BacklogState::Now, 5),
                ],
                vec![
                    "later-1", "later-5", "next-3", "now-2", "tie-a", "tie-b", "now-10", "doing-0",
                    "done-8",
                ],
            ),
        ];
        for (items, expected) in cases {
            let ids: Vec<&str> = ordered(&items)
                .into_iter()
                .map(|item| item.id.as_str())
                .collect();
            assert_eq!(ids, expected, "items {items:?}");
        }
    }

    #[test]
    fn sparse_rank_between_midpoint_table() {
        // An empty bucket seeds the first rank.
        assert_eq!(sparse_rank_between(None, None), 1024);
        for (prev, next, expected) in [
            (10, 16, 13),
            (10, 15, 12),
            (10, 14, 12),
            (10, 12, 11),
            (-20, -10, -15),
            (-15, -10, -12),
            (-2, 0, -1),
            (0, 2, 1),
        ] {
            assert_eq!(
                sparse_rank_between(Some(prev), Some(next)),
                expected,
                "prev {prev} next {next}"
            );
        }
    }

    #[test]
    fn sparse_rank_between_bucket_end_step_table() {
        for (prev, next, expected) in [
            (Some(0), None, 1024),
            (Some(-1024), None, 0),
            (None, Some(0), -1024),
            (None, Some(1024), 0),
            (Some(100), None, 100 + 1024),
            (None, Some(100), 100 - 1024),
        ] {
            assert_eq!(
                sparse_rank_between(prev, next),
                expected,
                "prev {prev:?} next {next:?}"
            );
        }
    }

    #[test]
    fn sparse_rank_between_extreme_ranks_saturates_table() {
        for (prev, next, expected) in [
            (Some(i64::MAX), None, i64::MAX),
            (None, Some(i64::MIN), i64::MIN),
            (Some(i64::MIN), Some(i64::MAX), 0),
            (Some(i64::MIN), Some(0), i64::MIN / 2),
            (Some(0), Some(i64::MAX), i64::MAX / 2),
            (Some(i64::MIN), Some(i64::MAX - 1), -1),
            (Some(i64::MIN), Some(i64::MIN + 1), i64::MIN),
        ] {
            assert_eq!(
                sparse_rank_between(prev, next),
                expected,
                "prev {prev:?} next {next:?}"
            );
        }
    }

    #[test]
    fn sparse_rank_between_non_increasing_neighbours_returns_prev_table() {
        for (prev, next, expected) in [
            (Some(10), Some(9), 10),
            (Some(10), Some(5), 10),
            (Some(0), Some(-5), 0),
            // Equal and adjacent neighbours leave no integer between them, so
            // the documented exhaustion behaviour returns `prev` unchanged.
            (Some(7), Some(7), 7),
            (Some(5), Some(6), 5),
        ] {
            assert_eq!(
                sparse_rank_between(prev, next),
                expected,
                "prev {prev:?} next {next:?}"
            );
        }
    }

    #[test]
    fn verb_for_decision_table() {
        for (word, expected) in [
            ("add", command::BacklogVerb::Add),
            ("move", command::BacklogVerb::Move),
            ("rm", command::BacklogVerb::Rm),
            ("update", command::BacklogVerb::Update),
            ("list", command::BacklogVerb::List),
            ("board", command::BacklogVerb::Board),
            ("promote", command::BacklogVerb::Promote),
            ("complete", command::BacklogVerb::Complete),
            ("block", command::BacklogVerb::Block),
            ("unblock", command::BacklogVerb::Unblock),
            ("archive", command::BacklogVerb::Archive),
            ("prune", command::BacklogVerb::Prune),
            ("sync", command::BacklogVerb::Sync),
            ("rebuild", command::BacklogVerb::Rebuild),
            ("lint", command::BacklogVerb::Lint),
        ] {
            assert_eq!(command::verb_for(word).unwrap(), expected, "word `{word}`");
        }
    }

    #[test]
    fn verb_for_refuses_an_unknown_word_table() {
        for word in ["", "ADD", "delete", "start", "done", " add"] {
            let err = command::verb_for(word).expect_err("an unknown verb must refuse");
            assert_eq!(
                err.to_string(),
                format!("unknown apg backlog subcommand: {word}"),
                "word `{word}`"
            );
        }
    }

    #[test]
    fn doing_requires_claim_decision_table() {
        for (state, reason, allowed) in [
            (BacklogState::Later, None, true),
            (BacklogState::Next, None, true),
            (BacklogState::Now, None, true),
            (BacklogState::Now, Some(BacklogReason::Merged), true),
            (BacklogState::Doing, None, false),
            (BacklogState::Doing, Some(BacklogReason::Merged), false),
            (BacklogState::Done, None, false),
            (BacklogState::Done, Some(BacklogReason::Merged), true),
            (BacklogState::Done, Some(BacklogReason::Dropped), true),
        ] {
            let outcome = command::doing_requires_claim("item-a", state, reason);
            assert_eq!(
                outcome.is_none(),
                allowed,
                "state {state:?} reason {reason:?}"
            );
            if let Some(err) = outcome {
                let msg = err.to_string();
                match state {
                    BacklogState::Doing => {
                        assert!(msg.contains("claim-only destination"), "{msg}")
                    }
                    BacklogState::Done => {
                        assert!(msg.contains("`done` requires a recorded reason"), "{msg}")
                    }
                    _ => panic!("unexpected refusal for {state:?}: {msg}"),
                }
            }
        }
    }

    #[test]
    fn move_item_decision_table() {
        let mut source = item("mover", BacklogState::Later, 5);
        source.depends_on = vec!["dep".into()];
        for (dest, prev, next, expected_rank) in [
            (BacklogState::Next, None, None, 1024),
            (BacklogState::Now, Some(10), Some(20), 15),
            (BacklogState::Now, Some(100), Some(200), 150),
            (BacklogState::Now, Some(10), None, 1034),
            (BacklogState::Now, None, Some(20), -1004),
            (BacklogState::Later, Some(7), Some(7), 7),
            // Moving out of `now` to the top of `later` (no `prev` neighbour).
            (BacklogState::Later, None, Some(10), 10 - 1024),
            (BacklogState::Doing, Some(0), None, 1024),
            (BacklogState::Done, Some(i64::MAX), None, i64::MAX),
        ] {
            let moved = move_item(&source, dest, prev, next);
            assert_eq!(moved.state, dest, "dest {dest:?}");
            assert_eq!(
                moved.rank, expected_rank,
                "dest {dest:?} prev {prev:?} next {next:?}"
            );
            assert_eq!(moved.id, source.id);
            assert_eq!(moved.body, source.body);
            assert_eq!(moved.kind, source.kind);
            assert_eq!(moved.reason, source.reason);
            assert_eq!(moved.depends_on, source.depends_on);
            // The source item is untouched.
            assert_eq!(source.state, BacklogState::Later);
            assert_eq!(source.rank, 5);
        }
    }

    #[test]
    fn complete_clears_doing_substate_and_blocked_record_table() {
        for (substate, blocked) in [
            (Some(DoingStatus::Active), None),
            (Some(DoingStatus::Blocked), Some(BlockedReason::Dependency)),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Explicit("waiting on review".into())),
            ),
            (None, None),
        ] {
            let doing = BacklogItem {
                id: "doing-item".into(),
                state: BacklogState::Doing,
                rank: 9,
                body: "doing".into(),
                substate,
                blocked_reason: blocked,
                ..Default::default()
            };
            let done = complete(&doing, Some(BacklogReason::Dropped));
            assert_eq!(done.state, BacklogState::Done);
            assert_eq!(done.substate, None, "substate {substate:?}");
            assert_eq!(done.blocked_reason, None, "substate {substate:?}");
            assert_eq!(done.rank, 9);
            assert_eq!(done.id, "doing-item");
            assert_eq!(done.reason, Some(BacklogReason::Dropped));
        }

        // Every source state lands in done with the supplied Merged reason,
        // keeping rank, id and body; only state and reason change.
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
            assert_eq!(done.rank, 7);
            assert_eq!(done.id, "complete-me");
            assert_eq!(done.body, "body of complete-me");
        }

        // No reason supplied: the completion stays unrecorded.
        let bare = complete(&item("bare", BacklogState::Now, 1), None);
        assert_eq!(bare.state, BacklogState::Done);
        assert_eq!(bare.reason, None);

        // A supplied reason replaces any previously recorded one.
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
    fn dependency_cycle_self_edge_decision_table() {
        let cases: [DependencyCycleCase; 1] = [(
            "a",
            strings(&["b"]),
            vec![item("a", BacklogState::Now, 1)],
            None,
        )];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependency_cycle_two_item_decision_table() {
        let cases: [DependencyCycleCase; 3] = [
            // The same proposal for a stays acyclic because b names nothing back.
            (
                "a",
                strings(&["b"]),
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    item("b", BacklogState::Now, 2),
                ],
                None,
            ),
            // Clearing the list never closes a ring.
            (
                "a",
                strings(&[]),
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    item("b", BacklogState::Now, 2),
                ],
                None,
            ),
            // A brand-new item pointing at a leaf is acyclic.
            (
                "c",
                strings(&["b"]),
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    item("b", BacklogState::Now, 2),
                ],
                None,
            ),
        ];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependency_cycle_longer_ring_decision_table() {
        // a -> b -> c (c depends on nothing yet).
        let chain3 = || {
            vec![
                depending("a", BacklogState::Now, 1, &["b"]),
                depending("b", BacklogState::Now, 2, &["c"]),
                item("c", BacklogState::Now, 3),
            ]
        };
        // a -> b -> c -> d.
        let chain4 = || {
            vec![
                depending("a", BacklogState::Now, 1, &["b"]),
                depending("b", BacklogState::Now, 2, &["c"]),
                depending("c", BacklogState::Now, 3, &["d"]),
                item("d", BacklogState::Now, 4),
            ]
        };
        let cases: [DependencyCycleCase; 4] = [
            (
                "c",
                strings(&["b"]),
                chain3(),
                Some(strings(&["c", "b", "c"])),
            ),
            (
                "d",
                strings(&["a"]),
                chain4(),
                Some(strings(&["d", "a", "b", "c", "d"])),
            ),
            (
                "d",
                strings(&["b"]),
                chain4(),
                Some(strings(&["d", "b", "c", "d"])),
            ),
            ("c", strings(&["d"]), chain4(), None),
        ];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependency_cycle_acyclic_and_unrelated_cycle_decision_table() {
        // b <-> c is an existing unrelated cycle; a is not on it.
        let unrelated = || {
            vec![
                item("a", BacklogState::Now, 1),
                depending("b", BacklogState::Now, 2, &["c"]),
                depending("c", BacklogState::Now, 3, &["b"]),
            ]
        };
        // b has a self-edge; a points into it.
        let self_loop = || {
            vec![
                item("a", BacklogState::Now, 1),
                depending("b", BacklogState::Now, 2, &["b"]),
            ]
        };
        let cases: [DependencyCycleCase; 6] = [
            ("a", strings(&[]), Vec::new(), None),
            ("a", strings(&["ghost"]), Vec::new(), None),
            ("a", strings(&["b"]), unrelated(), None),
            ("a", strings(&["b"]), self_loop(), None),
            (
                "a",
                strings(&["b", "b"]),
                vec![item("b", BacklogState::Now, 1)],
                None,
            ),
            // A queue without the proposed id still walks the rest of the queue;
            // nothing reaches back to the unknown id.
            (
                "ghost",
                strings(&["b"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["a"]),
                    item("a", BacklogState::Now, 2),
                ],
                None,
            ),
        ];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependency_cycle_proposal_replaces_existing_list_decision_table() {
        // a and b already form a two-item ring in `all`.
        let ring = || {
            vec![
                depending("a", BacklogState::Now, 1, &["b"]),
                depending("b", BacklogState::Now, 2, &["a"]),
            ]
        };
        // Acyclic seed: a depends on nothing, b depends on a, c depends on nothing.
        let seed = || {
            vec![
                item("a", BacklogState::Now, 1),
                depending("b", BacklogState::Now, 2, &["a"]),
                item("c", BacklogState::Now, 3),
            ]
        };
        let cases: [DependencyCycleCase; 6] = [
            // Replacing a's list breaks the existing ring for a.
            ("a", strings(&["c"]), ring(), None),
            ("a", strings(&[]), ring(), None),
            // Replacing b's list with a keeps the ring because a still names b.
            (
                "b",
                strings(&["a"]),
                ring(),
                Some(strings(&["b", "a", "b"])),
            ),
            // Replacing b's list with a clean id breaks the ring from b too.
            ("b", strings(&["c"]), ring(), None),
            // Making a depend on b closes a ring because b's list still names a.
            (
                "a",
                strings(&["b"]),
                seed(),
                Some(strings(&["a", "b", "a"])),
            ),
            // Replacing a's list with c stays acyclic.
            ("a", strings(&["c"]), seed(), None),
        ];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependency_cycle_breadth_first_and_file_order_decision_table() {
        let cases: [DependencyCycleCase; 5] = [
            // Two closing paths: a -> c -> x -> a (long) and a -> b -> a (short).
            // Breadth-first picks the shorter path even though `c` is listed first.
            (
                "a",
                strings(&["c", "b"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["a"]),
                    depending("c", BacklogState::Now, 2, &["x"]),
                    depending("x", BacklogState::Now, 3, &["a"]),
                ],
                Some(strings(&["a", "b", "a"])),
            ),
            // Two same-length direct paths: the first proposal id wins.
            (
                "a",
                strings(&["b", "c"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["a"]),
                    depending("c", BacklogState::Now, 2, &["a"]),
                ],
                Some(strings(&["a", "b", "a"])),
            ),
            // Same-length deeper paths: b's first listed dependency wins.
            (
                "a",
                strings(&["b"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["c", "d"]),
                    depending("c", BacklogState::Now, 2, &["a"]),
                    depending("d", BacklogState::Now, 3, &["a"]),
                ],
                Some(strings(&["a", "b", "c", "a"])),
            ),
            // The same tie with the file order reversed chooses d.
            (
                "a",
                strings(&["b"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["d", "c"]),
                    depending("c", BacklogState::Now, 2, &["a"]),
                    depending("d", BacklogState::Now, 3, &["a"]),
                ],
                Some(strings(&["a", "b", "d", "a"])),
            ),
            // Two branches tie at depth two: the earlier first-level branch wins.
            (
                "a",
                strings(&["b", "c"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["x"]),
                    depending("c", BacklogState::Now, 2, &["y"]),
                    depending("x", BacklogState::Now, 3, &["a"]),
                    depending("y", BacklogState::Now, 4, &["a"]),
                ],
                Some(strings(&["a", "b", "x", "a"])),
            ),
        ];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependency_cycle_dangling_id_decision_table() {
        let cases: [DependencyCycleCase; 4] = [
            // A dangling proposal id is ignored by the walk.
            (
                "a",
                strings(&["ghost"]),
                vec![item("b", BacklogState::Now, 1)],
                None,
            ),
            // A dangling id inside a queue item's list is ignored.
            (
                "a",
                strings(&["b"]),
                vec![depending("b", BacklogState::Now, 1, &["ghost"])],
                None,
            ),
            // A dangling id can still be the closing target another item names.
            (
                "ghost",
                strings(&["b"]),
                vec![
                    depending("b", BacklogState::Now, 1, &["a"]),
                    depending("a", BacklogState::Now, 2, &["ghost"]),
                ],
                Some(strings(&["ghost", "b", "a", "ghost"])),
            ),
            // An item naming the proposed id is unreachable from the proposal.
            (
                "a",
                strings(&["b"]),
                vec![
                    item("b", BacklogState::Now, 1),
                    depending("c", BacklogState::Now, 2, &["a"]),
                ],
                None,
            ),
        ];
        for (id, depends_on, all, expected) in cases {
            assert_eq!(
                dependency_cycle(id, &depends_on, &all),
                expected,
                "id `{id}` depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn dependents_of_decision_table() {
        let cases: [(&str, Vec<BacklogItem>, &[&str]); 8] = [
            ("target", Vec::new(), &[]),
            ("target", vec![item("solo", BacklogState::Now, 1)], &[]),
            (
                "target",
                vec![depending("dep", BacklogState::Now, 1, &["target"])],
                &["dep"],
            ),
            ("target", vec![item("target", BacklogState::Now, 1)], &[]),
            // The target naming itself makes it its own dependent.
            (
                "target",
                vec![depending("target", BacklogState::Now, 1, &["target"])],
                &["target"],
            ),
            // A repeated target id in one item is listed once.
            (
                "target",
                vec![depending(
                    "dep",
                    BacklogState::Now,
                    1,
                    &["target", "target"],
                )],
                &["dep"],
            ),
            // A dependency on another id does not make an item a dependent.
            (
                "target",
                vec![depending("dep", BacklogState::Now, 1, &["other"])],
                &[],
            ),
            // State and reason play no part: a done item can still be a dependent.
            (
                "target",
                vec![depending("finished", BacklogState::Done, 1, &["target"])],
                &["finished"],
            ),
        ];
        for (id, all, expected) in cases {
            assert_eq!(
                dependents_of(id, &all),
                strings(expected),
                "id `{id}` over {all:?}"
            );
        }
    }

    #[test]
    fn dependents_of_queue_order_decision_table() {
        // Queue order is [first, second, third, fourth].
        let all = || {
            vec![
                depending("first", BacklogState::Now, 1, &["target"]),
                item("second", BacklogState::Now, 2),
                depending("third", BacklogState::Next, 3, &["other", "target"]),
                depending("fourth", BacklogState::Next, 4, &["other"]),
            ]
        };
        let cases: [(&str, &[&str]); 3] = [
            ("target", &["first", "third"]),
            ("other", &["third", "fourth"]),
            ("ghost", &[]),
        ];
        for (id, expected) in cases {
            assert_eq!(dependents_of(id, &all()), strings(expected), "id `{id}`");
        }
    }

    #[test]
    fn lint_duplicate_rank_decision_table() {
        let cases: [(Vec<BacklogItem>, Vec<LintFinding>); 6] = [
            // A three-way collision flags all three, item id sorted.
            (
                vec![
                    item("c", BacklogState::Now, 7),
                    item("a", BacklogState::Now, 7),
                    item("b", BacklogState::Now, 7),
                ],
                vec![
                    LintFinding::DuplicateRank {
                        item_id: "a".into(),
                        state: BacklogState::Now,
                        rank: 7,
                    },
                    LintFinding::DuplicateRank {
                        item_id: "b".into(),
                        state: BacklogState::Now,
                        rank: 7,
                    },
                    LintFinding::DuplicateRank {
                        item_id: "c".into(),
                        state: BacklogState::Now,
                        rank: 7,
                    },
                ],
            ),
            // Collisions in two states are reported independently, ordered by item id.
            (
                vec![
                    item("n-b", BacklogState::Next, 5),
                    item("l-b", BacklogState::Later, 5),
                    item("n-a", BacklogState::Next, 5),
                    item("l-a", BacklogState::Later, 5),
                ],
                vec![
                    LintFinding::DuplicateRank {
                        item_id: "l-a".into(),
                        state: BacklogState::Later,
                        rank: 5,
                    },
                    LintFinding::DuplicateRank {
                        item_id: "l-b".into(),
                        state: BacklogState::Later,
                        rank: 5,
                    },
                    LintFinding::DuplicateRank {
                        item_id: "n-a".into(),
                        state: BacklogState::Next,
                        rank: 5,
                    },
                    LintFinding::DuplicateRank {
                        item_id: "n-b".into(),
                        state: BacklogState::Next,
                        rank: 5,
                    },
                ],
            ),
            // Same state, distinct ranks: no finding.
            (
                vec![
                    item("a", BacklogState::Now, 1),
                    item("b", BacklogState::Now, 2),
                ],
                vec![],
            ),
            // A pair colliding beside a distinct-rank peer: only the pair is flagged.
            (
                vec![
                    item("a", BacklogState::Now, 4),
                    item("b", BacklogState::Now, 4),
                    item("c", BacklogState::Now, 9),
                ],
                vec![
                    LintFinding::DuplicateRank {
                        item_id: "a".into(),
                        state: BacklogState::Now,
                        rank: 4,
                    },
                    LintFinding::DuplicateRank {
                        item_id: "b".into(),
                        state: BacklogState::Now,
                        rank: 4,
                    },
                ],
            ),
            // One item per state at the same rank: no finding.
            (
                vec![
                    item("later", BacklogState::Later, 1),
                    item("next", BacklogState::Next, 1),
                    item("now", BacklogState::Now, 1),
                    item("doing", BacklogState::Doing, 1),
                    BacklogItem {
                        reason: Some(BacklogReason::Merged),
                        ..item("done", BacklogState::Done, 1)
                    },
                ],
                vec![],
            ),
            // A same-rank peer in another state is a different bucket and is
            // never a finding.
            (
                vec![
                    item("a", BacklogState::Next, 10),
                    item("b", BacklogState::Next, 10),
                    item("c", BacklogState::Later, 10),
                ],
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
                ],
            ),
        ];
        for (items, expected) in cases {
            let live: HashSet<String> = items.iter().map(|fixture| fixture.id.clone()).collect();
            assert_eq!(
                lint(&items, &live, &defined_kinds()),
                expected,
                "items {items:?}"
            );
        }
    }

    #[test]
    fn lint_done_and_reason_state_decision_table() {
        let cases: [(BacklogState, Option<BacklogReason>, Option<LintFinding>); 9] = [
            (BacklogState::Later, None, None),
            (
                BacklogState::Later,
                Some(BacklogReason::Merged),
                Some(LintFinding::NotDoneWithReason {
                    item_id: "x".into(),
                }),
            ),
            (
                BacklogState::Next,
                Some(BacklogReason::Dropped),
                Some(LintFinding::NotDoneWithReason {
                    item_id: "x".into(),
                }),
            ),
            (
                BacklogState::Now,
                Some(BacklogReason::Merged),
                Some(LintFinding::NotDoneWithReason {
                    item_id: "x".into(),
                }),
            ),
            (
                BacklogState::Doing,
                Some(BacklogReason::Merged),
                Some(LintFinding::NotDoneWithReason {
                    item_id: "x".into(),
                }),
            ),
            (BacklogState::Doing, None, None),
            (
                BacklogState::Done,
                None,
                Some(LintFinding::DoneWithoutReason {
                    item_id: "x".into(),
                }),
            ),
            (BacklogState::Done, Some(BacklogReason::Merged), None),
            (BacklogState::Done, Some(BacklogReason::Dropped), None),
        ];
        let live: HashSet<String> = ["x".to_string()].into_iter().collect();
        for (state, reason, expected) in cases {
            let mut fixture = item("x", state, 1);
            fixture.reason = reason;
            let findings = lint(&[fixture], &live, &defined_kinds());
            assert_eq!(
                findings,
                expected.into_iter().collect::<Vec<_>>(),
                "state {state:?} reason {reason:?}"
            );
        }

        // Only the `done` item with no reason is flagged beside a reasoned peer.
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

        // Only the non-done item recording a reason is flagged beside a done
        // item recording the same reason.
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
    fn lint_kind_decision_table() {
        let cases: [(Option<&str>, &[&str], Option<LintFinding>); 7] = [
            (
                None,
                &["feature"],
                Some(LintFinding::UnknownKind {
                    item_id: "x".into(),
                    kind: None,
                }),
            ),
            (Some("feature"), &["feature"], None),
            (
                Some("unlisted"),
                &["feature"],
                Some(LintFinding::UnknownKind {
                    item_id: "x".into(),
                    kind: Some("unlisted".into()),
                }),
            ),
            (
                Some("feature"),
                &[],
                Some(LintFinding::UnknownKind {
                    item_id: "x".into(),
                    kind: Some("feature".into()),
                }),
            ),
            (Some("spike"), &["feature", "spike"], None),
            (
                None,
                &[],
                Some(LintFinding::UnknownKind {
                    item_id: "x".into(),
                    kind: None,
                }),
            ),
            (
                Some("feature"),
                &["defect", "chore"],
                Some(LintFinding::UnknownKind {
                    item_id: "x".into(),
                    kind: Some("feature".into()),
                }),
            ),
        ];
        for (kind, defined, expected) in cases {
            let mut fixture = item("x", BacklogState::Later, 1);
            fixture.kind = kind.map(str::to_string);
            let defined: HashSet<String> = defined.iter().map(|k| (*k).to_string()).collect();
            let findings = lint(&[fixture], &HashSet::new(), &defined);
            assert_eq!(
                findings,
                expected.into_iter().collect::<Vec<_>>(),
                "kind {kind:?} defined {defined:?}"
            );
        }

        // A defined-kind item is clean beside the absent and undefined ones.
        let defined = item("defined", BacklogState::Later, 1);
        let absent = BacklogItem {
            kind: None,
            ..item("absent", BacklogState::Later, 2)
        };
        let undefined = BacklogItem {
            kind: Some("unlisted".into()),
            ..item("undefined", BacklogState::Later, 3)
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
    fn lint_doing_rule_decision_table() {
        let cases: [(Vec<BacklogItem>, Vec<LintFinding>); 14] = [
            // A single explicit active doing item is clean.
            (
                vec![doing_with("a", 1, Some(DoingStatus::Active), None)],
                vec![],
            ),
            // One active plus one blocked with a recorded reason is clean.
            (
                vec![
                    doing_with("a", 1, Some(DoingStatus::Active), None),
                    doing_with(
                        "b",
                        2,
                        Some(DoingStatus::Blocked),
                        Some(BlockedReason::Explicit("waiting".into())),
                    ),
                ],
                vec![],
            ),
            // The dependency-blocked marker also records the reason.
            (
                vec![
                    doing_with("a", 1, Some(DoingStatus::Active), None),
                    doing_with(
                        "b",
                        2,
                        Some(DoingStatus::Blocked),
                        Some(BlockedReason::Dependency),
                    ),
                ],
                vec![],
            ),
            (
                vec![doing_with(
                    "a",
                    1,
                    Some(DoingStatus::Blocked),
                    Some(BlockedReason::Dependency),
                )],
                vec![],
            ),
            // A blocked item with no recorded reason is flagged.
            (
                vec![doing_with("a", 1, Some(DoingStatus::Blocked), None)],
                vec![LintFinding::BlockedWithoutReason {
                    item_id: "a".into(),
                }],
            ),
            // Only the unreasoned blocked item is flagged beside a reasoned peer.
            (
                vec![
                    doing_with("a", 1, Some(DoingStatus::Blocked), None),
                    doing_with(
                        "b",
                        2,
                        Some(DoingStatus::Blocked),
                        Some(BlockedReason::Dependency),
                    ),
                ],
                vec![LintFinding::BlockedWithoutReason {
                    item_id: "a".into(),
                }],
            ),
            (
                vec![
                    doing_with("a", 1, Some(DoingStatus::Blocked), None),
                    doing_with("b", 2, Some(DoingStatus::Blocked), None),
                ],
                vec![
                    LintFinding::BlockedWithoutReason {
                        item_id: "a".into(),
                    },
                    LintFinding::BlockedWithoutReason {
                        item_id: "b".into(),
                    },
                ],
            ),
            // An explicit active plus a legacy item both read as active: two
            // MultipleActiveDoing findings, but only one legacy item (no threshold).
            (
                vec![
                    doing_with("a", 1, Some(DoingStatus::Active), None),
                    doing_with("b", 2, None, None),
                ],
                vec![
                    LintFinding::MultipleActiveDoing {
                        item_id: "a".into(),
                    },
                    LintFinding::MultipleActiveDoing {
                        item_id: "b".into(),
                    },
                ],
            ),
            // One active plus an unreasoned blocked item: the blocked item is
            // flagged, and the single active item does not trigger multiple-active.
            (
                vec![
                    doing_with("a", 1, Some(DoingStatus::Active), None),
                    doing_with("b", 2, Some(DoingStatus::Blocked), None),
                ],
                vec![LintFinding::BlockedWithoutReason {
                    item_id: "b".into(),
                }],
            ),
            // Two explicit `doing.active` items each get a MultipleActiveDoing
            // finding, and neither is legacy because both record a sub-state.
            (
                vec![
                    doing_with("active-a", 1, Some(DoingStatus::Active), None),
                    doing_with("active-b", 2, Some(DoingStatus::Active), None),
                ],
                vec![
                    LintFinding::MultipleActiveDoing {
                        item_id: "active-a".into(),
                    },
                    LintFinding::MultipleActiveDoing {
                        item_id: "active-b".into(),
                    },
                ],
            ),
            // A recorded explicit reason makes the blocked item valid.
            (
                vec![doing_with(
                    "reasoned",
                    1,
                    Some(DoingStatus::Blocked),
                    Some(BlockedReason::Explicit("reprioritised".into())),
                )],
                vec![],
            ),
            // A dependency-blocked marker makes the blocked item valid with an
            // unfinished dependency…
            (
                vec![
                    BacklogItem {
                        substate: Some(DoingStatus::Blocked),
                        blocked_reason: Some(BlockedReason::Dependency),
                        depends_on: strings(&["next-dep"]),
                        ..item("waiting", BacklogState::Doing, 1)
                    },
                    item("next-dep", BacklogState::Next, 1),
                ],
                vec![],
            ),
            // …and with every dependency done.
            (
                vec![
                    BacklogItem {
                        substate: Some(DoingStatus::Blocked),
                        blocked_reason: Some(BlockedReason::Dependency),
                        depends_on: strings(&["finished"]),
                        ..item("resolved", BacklogState::Doing, 2)
                    },
                    BacklogItem {
                        reason: Some(BacklogReason::Merged),
                        ..item("finished", BacklogState::Done, 1)
                    },
                ],
                vec![],
            ),
            // Existing lint findings still appear beside the doing rules: two
            // `now` items sharing a rank report DuplicateRank ahead of the two
            // MultipleActiveDoing findings.
            (
                vec![
                    doing_with("active-a", 1, Some(DoingStatus::Active), None),
                    doing_with("active-b", 2, Some(DoingStatus::Active), None),
                    item("now-a", BacklogState::Now, 7),
                    item("now-b", BacklogState::Now, 7),
                ],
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
                ],
            ),
        ];
        for (items, expected) in cases {
            let live: HashSet<String> = items.iter().map(|fixture| fixture.id.clone()).collect();
            assert_eq!(
                lint(&items, &live, &defined_kinds()),
                expected,
                "items {items:?}"
            );
        }
    }

    #[test]
    fn lint_depends_on_cycle_ring_decision_table() {
        let ring3 = || {
            vec![
                depending("a", BacklogState::Now, 1, &["b"]),
                depending("b", BacklogState::Now, 2, &["c"]),
                depending("c", BacklogState::Now, 3, &["a"]),
            ]
        };
        let ring4 = || {
            vec![
                depending("a", BacklogState::Now, 1, &["b"]),
                depending("b", BacklogState::Now, 2, &["c"]),
                depending("c", BacklogState::Now, 3, &["d"]),
                depending("d", BacklogState::Now, 4, &["a"]),
            ]
        };
        let ring3_findings = vec![
            LintFinding::DependsOnCycle {
                item_id: "a".into(),
                path: strings(&["a", "b", "c", "a"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "b".into(),
                path: strings(&["b", "c", "a", "b"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "c".into(),
                path: strings(&["c", "a", "b", "c"]),
            },
        ];
        let ring4_findings = vec![
            LintFinding::DependsOnCycle {
                item_id: "a".into(),
                path: strings(&["a", "b", "c", "d", "a"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "b".into(),
                path: strings(&["b", "c", "d", "a", "b"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "c".into(),
                path: strings(&["c", "d", "a", "b", "c"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "d".into(),
                path: strings(&["d", "a", "b", "c", "d"]),
            },
        ];
        let two_rings_findings = vec![
            LintFinding::DependsOnCycle {
                item_id: "a".into(),
                path: strings(&["a", "b", "a"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "b".into(),
                path: strings(&["b", "a", "b"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "c".into(),
                path: strings(&["c", "d", "c"]),
            },
            LintFinding::DependsOnCycle {
                item_id: "d".into(),
                path: strings(&["d", "c", "d"]),
            },
        ];
        let cases: [(Vec<BacklogItem>, Vec<LintFinding>); 5] = [
            (ring3(), ring3_findings),
            (ring4(), ring4_findings),
            // A chain that does not close reports no cycle finding.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    depending("b", BacklogState::Now, 2, &["c"]),
                    item("c", BacklogState::Now, 3),
                ],
                vec![],
            ),
            // Two disjoint two-item rings each report their own rotated paths.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    depending("b", BacklogState::Now, 2, &["a"]),
                    depending("c", BacklogState::Now, 3, &["d"]),
                    depending("d", BacklogState::Now, 4, &["c"]),
                ],
                two_rings_findings,
            ),
            // A two-item ring reports the walked path on both items, its own id
            // first and last.
            (
                vec![
                    depending("a-cycle", BacklogState::Now, 2, &["b-cycle"]),
                    depending("b-cycle", BacklogState::Now, 3, &["a-cycle"]),
                ],
                vec![
                    LintFinding::DependsOnCycle {
                        item_id: "a-cycle".into(),
                        path: strings(&["a-cycle", "b-cycle", "a-cycle"]),
                    },
                    LintFinding::DependsOnCycle {
                        item_id: "b-cycle".into(),
                        path: strings(&["b-cycle", "a-cycle", "b-cycle"]),
                    },
                ],
            ),
        ];
        for (items, expected) in cases {
            assert_eq!(
                lint(&items, &HashSet::new(), &defined_kinds()),
                expected,
                "items {items:?}"
            );
        }
    }

    #[test]
    fn lint_self_edge_and_dangling_combination_table() {
        let cases: [(Vec<BacklogItem>, Vec<LintFinding>); 9] = [
            // A self-edge suppresses the cycle finding for the same item.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["a", "b"]),
                    item("b", BacklogState::Now, 2),
                ],
                vec![LintFinding::DependsOnSelfEdge {
                    item_id: "a".into(),
                }],
            ),
            // A self-edge and a dangling id on the same item both report, in
            // finding-kind order (self-edge before dangling).
            (
                vec![depending("a", BacklogState::Now, 1, &["a", "ghost"])],
                vec![
                    LintFinding::DependsOnSelfEdge {
                        item_id: "a".into(),
                    },
                    LintFinding::DependsOnDangling {
                        item_id: "a".into(),
                        missing: "ghost".into(),
                    },
                ],
            ),
            // A repeated existing dependency is not a finding.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["b", "b"]),
                    item("b", BacklogState::Now, 2),
                ],
                vec![],
            ),
            // A repeated missing id reports once per occurrence.
            (
                vec![depending("a", BacklogState::Now, 1, &["ghost", "ghost"])],
                vec![
                    LintFinding::DependsOnDangling {
                        item_id: "a".into(),
                        missing: "ghost".into(),
                    },
                    LintFinding::DependsOnDangling {
                        item_id: "a".into(),
                        missing: "ghost".into(),
                    },
                ],
            ),
            // Two items naming the same missing id sort by item id.
            (
                vec![
                    depending("b", BacklogState::Now, 1, &["ghost"]),
                    depending("a", BacklogState::Now, 2, &["ghost"]),
                ],
                vec![
                    LintFinding::DependsOnDangling {
                        item_id: "a".into(),
                        missing: "ghost".into(),
                    },
                    LintFinding::DependsOnDangling {
                        item_id: "b".into(),
                        missing: "ghost".into(),
                    },
                ],
            ),
            // A dangling id on a transitive dependency is reported on its owner.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    depending("b", BacklogState::Now, 2, &["ghost"]),
                ],
                vec![LintFinding::DependsOnDangling {
                    item_id: "b".into(),
                    missing: "ghost".into(),
                }],
            ),
            // A self-edge on b does not suppress a's separate cycle finding.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["b"]),
                    depending("b", BacklogState::Now, 2, &["a", "b"]),
                ],
                vec![
                    LintFinding::DependsOnSelfEdge {
                        item_id: "b".into(),
                    },
                    LintFinding::DependsOnCycle {
                        item_id: "a".into(),
                        path: strings(&["a", "b", "a"]),
                    },
                ],
            ),
            // Cycles and a dangling id report in finding-kind order, then item id.
            (
                vec![
                    depending("a", BacklogState::Now, 1, &["b", "ghost"]),
                    depending("b", BacklogState::Now, 2, &["a"]),
                ],
                vec![
                    LintFinding::DependsOnCycle {
                        item_id: "a".into(),
                        path: strings(&["a", "b", "a"]),
                    },
                    LintFinding::DependsOnCycle {
                        item_id: "b".into(),
                        path: strings(&["b", "a", "b"]),
                    },
                    LintFinding::DependsOnDangling {
                        item_id: "a".into(),
                        missing: "ghost".into(),
                    },
                ],
            ),
            // One item set carrying every dependency finding kind beside a clean
            // item that contributes nothing, ordered by kind then item id: the
            // self-edge, then the two-item ring on both items, then the dangling
            // ids — the two for `b-dangling` kept in its own `depends-on` order.
            (
                vec![
                    depending("a-self", BacklogState::Now, 1, &["a-self"]),
                    depending("a-cycle", BacklogState::Now, 2, &["b-cycle"]),
                    depending("b-cycle", BacklogState::Now, 3, &["a-cycle"]),
                    depending("a-dangling", BacklogState::Now, 4, &["ghost-one"]),
                    depending(
                        "b-dangling",
                        BacklogState::Now,
                        5,
                        &["ghost-two", "ghost-three"],
                    ),
                    item("clean", BacklogState::Now, 6),
                ],
                vec![
                    LintFinding::DependsOnSelfEdge {
                        item_id: "a-self".into(),
                    },
                    LintFinding::DependsOnCycle {
                        item_id: "a-cycle".into(),
                        path: strings(&["a-cycle", "b-cycle", "a-cycle"]),
                    },
                    LintFinding::DependsOnCycle {
                        item_id: "b-cycle".into(),
                        path: strings(&["b-cycle", "a-cycle", "b-cycle"]),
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
                ],
            ),
        ];
        for (items, expected) in cases {
            assert_eq!(
                lint(&items, &HashSet::new(), &defined_kinds()),
                expected,
                "items {items:?}"
            );
        }
    }

    #[test]
    fn lint_clean_single_item_per_state_decision_table() {
        let cases: [(BacklogItem, HashSet<String>, Vec<LintFinding>); 5] = [
            (item("one", BacklogState::Later, 1), HashSet::new(), vec![]),
            (item("one", BacklogState::Next, 1), HashSet::new(), vec![]),
            (item("one", BacklogState::Now, 1), HashSet::new(), vec![]),
            (
                doing_with("one", 1, None, None),
                ["one".to_string()].into_iter().collect(),
                vec![],
            ),
            (
                BacklogItem {
                    reason: Some(BacklogReason::Merged),
                    ..item("one", BacklogState::Done, 1)
                },
                HashSet::new(),
                vec![],
            ),
        ];
        for (fixture, live, expected) in cases {
            assert_eq!(
                lint(std::slice::from_ref(&fixture), &live, &defined_kinds()),
                expected,
                "item {fixture:?}"
            );
        }

        // A mixed consistent queue: equal ranks live in different states, the
        // doing item's id names a live project, and the done item records its
        // reason, so nothing is reported.
        let mut done = item("finished", BacklogState::Done, 20);
        done.reason = Some(BacklogReason::Merged);
        let items = vec![
            item("later-1", BacklogState::Later, 10),
            item("later-2", BacklogState::Later, 20),
            item("next-1", BacklogState::Next, 10),
            item("now-1", BacklogState::Now, 10),
            item("backlog-board", BacklogState::Doing, 10),
            done,
        ];
        let live: HashSet<String> = ["backlog-board".to_string()].into_iter().collect();
        assert!(lint(&items, &live, &defined_kinds()).is_empty());
    }
}

/// Two-or-more-unit wiring: the renderer feeding the parser, asserted as an
/// exact round-trip back to the same item model.
mod int {
    use super::command::{
        add_decision, complete_decision, move_decision, promote_decision, rm_decision,
        update_decision,
    };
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
        };
        let parsed = BacklogItem::parse(Path::new("round-trip.md"), &legacy.render()).unwrap();
        assert_eq!(parsed.substate, None);
        assert_eq!(parsed, legacy);
    }

    #[test]
    fn doing_substate_label_decision_table() {
        let all = vec![
            item("done", BacklogState::Done, 1),
            item("open", BacklogState::Now, 1),
        ];
        let cases: [DoingSubstateCase; 10] = [
            (None, None, &[], "active"),
            (Some(DoingStatus::Active), None, &[], "active"),
            (
                Some(DoingStatus::Active),
                Some(BlockedReason::Explicit("ignored".into())),
                &[],
                "active",
            ),
            (Some(DoingStatus::Blocked), None, &[], "blocked"),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Explicit("reprioritised".into())),
                &[],
                "blocked (reprioritised)",
            ),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Dependency),
                &["open", "done"],
                "blocked by open",
            ),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Dependency),
                &["open", "open"],
                "blocked by open, open",
            ),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Dependency),
                &["done"],
                "blocked (resolved, awaiting the slot)",
            ),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Dependency),
                &[],
                "blocked (resolved, awaiting the slot)",
            ),
            (
                Some(DoingStatus::Blocked),
                Some(BlockedReason::Dependency),
                &["ghost", "open"],
                "blocked by ghost, open",
            ),
        ];
        for (substate, blocked_reason, depends_on, expected) in cases {
            let work = BacklogItem {
                substate,
                blocked_reason,
                depends_on: strings(depends_on),
                ..item("work", BacklogState::Doing, 1)
            };
            assert_eq!(
                doing_substate_label(&work, &all),
                expected,
                "depends_on {depends_on:?}"
            );
        }
    }

    #[test]
    fn render_list_compact_decision_table() {
        let queue = vec![
            BacklogItem {
                body: "later body".into(),
                depends_on: strings(&["w"]),
                ..item("l", BacklogState::Later, 5)
            },
            BacklogItem {
                body: "next body".into(),
                kind: None,
                ..item("n", BacklogState::Next, 1)
            },
            BacklogItem {
                body: "line1\nline2\ttab\\slash".into(),
                ..item("w", BacklogState::Now, 3)
            },
            BacklogItem {
                body: "working".into(),
                ..item("d1", BacklogState::Doing, 1)
            },
            BacklogItem {
                body: "explicit block".into(),
                substate: Some(DoingStatus::Blocked),
                blocked_reason: Some(BlockedReason::Explicit("reprioritised".into())),
                ..item("d2", BacklogState::Doing, 2)
            },
            BacklogItem {
                body: "dep block".into(),
                substate: Some(DoingStatus::Blocked),
                blocked_reason: Some(BlockedReason::Dependency),
                depends_on: strings(&["w", "l"]),
                ..item("d3", BacklogState::Doing, 3)
            },
            BacklogItem {
                body: "resolved block".into(),
                substate: Some(DoingStatus::Blocked),
                blocked_reason: Some(BlockedReason::Dependency),
                depends_on: strings(&["done-m"]),
                ..item("d4", BacklogState::Doing, 4)
            },
            BacklogItem {
                body: "no record".into(),
                substate: Some(DoingStatus::Blocked),
                ..item("d5", BacklogState::Doing, 5)
            },
            BacklogItem {
                body: "legacy done".into(),
                kind: None,
                reason: None,
                ..item("done-x", BacklogState::Done, 1)
            },
            BacklogItem {
                body: "finished".into(),
                reason: Some(BacklogReason::Merged),
                depends_on: strings(&["w"]),
                ..item("done-m", BacklogState::Done, 2)
            },
            BacklogItem {
                body: "dropped".into(),
                reason: Some(BacklogReason::Dropped),
                ..item("done-d", BacklogState::Done, 3)
            },
        ];
        let expected = [
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
            "l\tfeature\tlater\t\t\tlater body\tw",
            "n\t\tnext\t\t\tnext body\t",
            "w\tfeature\tnow\t\t\tline1\\nline2\\ttab\\\\slash\t",
            "d1\tfeature\tdoing\tactive\t\tworking\t",
            "d2\tfeature\tdoing\tblocked (reprioritised)\t\texplicit block\t",
            "d3\tfeature\tdoing\tblocked by w, l\t\tdep block\tw, l",
            "d4\tfeature\tdoing\tblocked (resolved, awaiting the slot)\t\tresolved block\tdone-m",
            "d5\tfeature\tdoing\tblocked\t\tno record\t",
            "done-x\t\tdone\t\t\t\t",
            "done-m\tfeature\tdone\tblocked\tmerged\t\tw",
            "done-d\tfeature\tdone\t\tdropped\t\t",
        ]
        .join("\n")
            + "\n";
        assert_eq!(render_list(&queue, false), expected);
    }

    #[test]
    fn render_list_full_decision_table() {
        let queue = vec![
            BacklogItem {
                body: "pending".into(),
                ..item("w", BacklogState::Now, 1)
            },
            BacklogItem {
                body: "finished\nbody".into(),
                reason: Some(BacklogReason::Merged),
                depends_on: strings(&["w", "ghost"]),
                ..item("done-m", BacklogState::Done, 1)
            },
            BacklogItem {
                body: "all clear".into(),
                reason: Some(BacklogReason::Dropped),
                depends_on: strings(&["done-m"]),
                ..item("done-all", BacklogState::Done, 2)
            },
            BacklogItem {
                body: "legacy\ttab".into(),
                kind: None,
                reason: None,
                ..item("done-x", BacklogState::Done, 0)
            },
        ];
        let expected = [
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
            "w\tfeature\tnow\t\t\tpending\t",
            "done-x\t\tdone\t\t\tlegacy\\ttab\t",
            "done-m\tfeature\tdone\tblocked\tblocked by w, ghost\tfinished\\nbody\tw, ghost",
            "done-all\tfeature\tdone\t\t\tall clear\tdone-m",
        ]
        .join("\n")
            + "\n";
        assert_eq!(render_list(&queue, true), expected);
        assert_eq!(
            render_list(&[], false),
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on\n"
        );
        assert_eq!(
            render_list(&[], true),
            "id\tkind\tstate\tblocked\treason\tbody\tdepends-on\n"
        );
    }

    #[test]
    fn render_board_compact_decision_table() {
        let queue = vec![
            BacklogItem {
                body: "later body".into(),
                depends_on: strings(&["w"]),
                ..item("l", BacklogState::Later, 5)
            },
            BacklogItem {
                body: "next\nbody".into(),
                kind: None,
                ..item("n", BacklogState::Next, 1)
            },
            BacklogItem {
                body: "now body".into(),
                ..item("w", BacklogState::Now, 3)
            },
            BacklogItem {
                body: "doing\tbody".into(),
                ..item("d1", BacklogState::Doing, 1)
            },
            BacklogItem {
                body: "explicit".into(),
                substate: Some(DoingStatus::Blocked),
                blocked_reason: Some(BlockedReason::Explicit("reprioritised".into())),
                ..item("d2", BacklogState::Doing, 2)
            },
            BacklogItem {
                body: "dep".into(),
                substate: Some(DoingStatus::Blocked),
                blocked_reason: Some(BlockedReason::Dependency),
                depends_on: strings(&["w", "l"]),
                ..item("d3", BacklogState::Doing, 3)
            },
            BacklogItem {
                body: "resolved".into(),
                substate: Some(DoingStatus::Blocked),
                blocked_reason: Some(BlockedReason::Dependency),
                depends_on: strings(&["done-m"]),
                ..item("d4", BacklogState::Doing, 4)
            },
            BacklogItem {
                body: "no record".into(),
                substate: Some(DoingStatus::Blocked),
                ..item("d5", BacklogState::Doing, 5)
            },
            BacklogItem {
                body: "legacy done".into(),
                kind: None,
                reason: None,
                ..item("done-x", BacklogState::Done, 1)
            },
            BacklogItem {
                body: "finished\nbody".into(),
                reason: Some(BacklogReason::Merged),
                depends_on: strings(&["w"]),
                ..item("done-m", BacklogState::Done, 2)
            },
            BacklogItem {
                body: "dropped\tdetail".into(),
                reason: Some(BacklogReason::Dropped),
                depends_on: strings(&["done-m"]),
                ..item("done-d", BacklogState::Done, 3)
            },
        ];
        let expected = [
            "later",
            "  l\t[feature]\tlater body",
            "next",
            "  n\t[]\tnext\\nbody",
            "now",
            "  w\t[feature]\tnow body",
            "doing",
            "  d1\t[feature]\tdoing\\tbody\tactive",
            "  d2\t[feature]\texplicit\tblocked (reprioritised)",
            "  d3\t[feature]\tdep\tblocked by w, l",
            "  d4\t[feature]\tresolved\tblocked (resolved, awaiting the slot)",
            "  d5\t[feature]\tno record\tblocked",
            "done",
            "  done-x\t[]\t",
            "  done-m\t[feature]\tmerged\tblocked by w",
            "  done-d\t[feature]\tdropped",
        ]
        .join("\n")
            + "\n";
        assert_eq!(render_board(&queue, false), expected);
    }

    #[test]
    fn render_board_full_renders_escaped_bodies_and_keeps_done_blocked_suffix() {
        let queue = vec![
            BacklogItem {
                body: "doing\nbody".into(),
                ..item("d", BacklogState::Doing, 1)
            },
            BacklogItem {
                body: "finished\nbody".into(),
                reason: Some(BacklogReason::Merged),
                depends_on: strings(&["open"]),
                ..item("done-m", BacklogState::Done, 1)
            },
            BacklogItem {
                body: "done\tdetail".into(),
                kind: None,
                reason: None,
                ..item("done-x", BacklogState::Done, 2)
            },
        ];
        let expected = [
            "later",
            "next",
            "now",
            "doing",
            "  d\t[feature]\tdoing\\nbody\tactive",
            "done",
            "  done-m\t[feature]\tfinished\\nbody\tblocked by open",
            "  done-x\t[]\tdone\\tdetail",
        ]
        .join("\n")
            + "\n";
        assert_eq!(render_board(&queue, true), expected);
        assert_eq!(render_board(&[], false), "later\nnext\nnow\ndoing\ndone\n");
        assert_eq!(render_board(&[], true), "later\nnext\nnow\ndoing\ndone\n");
    }

    #[test]
    fn select_archive_accepts_done_ids_in_caller_order_deduped() {
        let queue = vec![
            item("a", BacklogState::Done, 1),
            item("b", BacklogState::Done, 2),
            item("c", BacklogState::Now, 1),
        ];
        let dir = Path::new("apg/backlog");
        let probes = std::cell::Cell::new(0);
        let selected = select_archive(&queue, dir, &strings(&["b", "a", "b"]), |_: &Path| {
            probes.set(probes.get() + 1);
            false
        })
        .unwrap();
        assert_eq!(selected, ["b", "a"]);
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn select_archive_refuses_invalid_missing_and_non_done_ids() {
        let queue = vec![
            item("done", BacklogState::Done, 1),
            item("open", BacklogState::Now, 1),
        ];
        let dir = Path::new("apg/backlog");

        let err =
            select_archive(&queue, dir, &strings(&["../escape"]), |_: &Path| false).unwrap_err();
        assert_eq!(err.to_string(), "invalid backlog item id `../escape`");

        let err = select_archive(&queue, dir, &strings(&["ghost"]), |_: &Path| false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "backlog item `ghost` not found at apg/backlog/ghost.md"
        );

        let expected_open = "refused: backlog item `open` is `now`, not `done` — only a `done` item can be archived";
        let err = select_archive(&queue, dir, &strings(&["open"]), |_: &Path| false).unwrap_err();
        assert_eq!(err.to_string(), expected_open);

        // The first failing argument wins, in caller order.
        let err = select_archive(&queue, dir, &strings(&["open", "ghost"]), |_: &Path| false)
            .unwrap_err();
        assert_eq!(err.to_string(), expected_open);
    }

    #[test]
    fn select_archive_refuses_an_existing_archive_file() {
        let queue = vec![
            item("a", BacklogState::Done, 1),
            item("b", BacklogState::Done, 2),
        ];
        let dir = Path::new("apg/backlog");
        let err = select_archive(&queue, dir, &strings(&["a", "b"]), |path: &Path| {
            path == Path::new("apg/backlog/archive/b.md")
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "refused: the archive file `apg/backlog/archive/b.md` already exists"
        );
    }

    #[test]
    fn select_prune_explicit_ids_select_in_caller_order_and_rewrite_dependents() {
        let queue = vec![
            BacklogItem {
                depends_on: strings(&["b", "a", "b"]),
                ..item("now-c", BacklogState::Now, 1)
            },
            BacklogItem {
                depends_on: strings(&["b"]),
                ..item("later-x", BacklogState::Later, 1)
            },
            item("a", BacklogState::Done, 1),
            BacklogItem {
                depends_on: strings(&["a"]),
                ..item("b", BacklogState::Done, 2)
            },
            BacklogItem {
                depends_on: strings(&["a"]),
                ..item("c", BacklogState::Done, 3)
            },
        ];
        let (selected, rewrites) = select_prune(
            &queue,
            Path::new("apg/backlog"),
            &strings(&["b", "a", "b"]),
            None,
            None,
        )
        .unwrap();
        assert_eq!(selected, ["b", "a"]);
        let rewritten: Vec<(&str, Vec<String>)> = rewrites
            .iter()
            .map(|(item, removed)| (item.id.as_str(), removed.clone()))
            .collect();
        assert_eq!(
            rewritten,
            vec![
                ("later-x", strings(&["b"])),
                ("now-c", strings(&["b", "a"])),
                ("c", strings(&["a"])),
            ]
        );
    }

    #[test]
    fn select_prune_keep_done_keeps_the_first_n_in_queue_order() {
        let queue = vec![
            item("done-2", BacklogState::Done, 2),
            BacklogItem {
                depends_on: strings(&["done-1", "done-3"]),
                ..item("dep", BacklogState::Now, 1)
            },
            item("done-1", BacklogState::Done, 1),
            item("done-3", BacklogState::Done, 3),
            item("open", BacklogState::Now, 2),
        ];
        let dir = Path::new("apg/backlog");

        let (selected, rewrites) = select_prune(&queue, dir, &[], Some(1), None).unwrap();
        assert_eq!(selected, ["done-2", "done-3"]);
        assert_eq!(rewrites.len(), 1);
        assert_eq!(rewrites[0].0.id, "dep");
        assert_eq!(rewrites[0].1, ["done-3"]);

        let (selected, rewrites) = select_prune(&queue, dir, &[], Some(0), None).unwrap();
        assert_eq!(selected, ["done-1", "done-2", "done-3"]);
        assert_eq!(rewrites.len(), 1);
        assert_eq!(rewrites[0].1, ["done-1", "done-3"]);

        let (selected, rewrites) = select_prune(&queue, dir, &[], Some(5), None).unwrap();
        assert!(selected.is_empty());
        assert!(rewrites.is_empty());
    }

    #[test]
    fn select_prune_reason_selects_matching_done_items() {
        let queue = vec![
            BacklogItem {
                reason: Some(BacklogReason::Merged),
                ..item("done-m1", BacklogState::Done, 1)
            },
            BacklogItem {
                reason: Some(BacklogReason::Dropped),
                ..item("done-d", BacklogState::Done, 2)
            },
            BacklogItem {
                reason: Some(BacklogReason::Merged),
                ..item("done-m2", BacklogState::Done, 3)
            },
            item("done-legacy", BacklogState::Done, 4),
            BacklogItem {
                reason: Some(BacklogReason::Merged),
                ..item("open-m", BacklogState::Now, 1)
            },
        ];
        let dir = Path::new("apg/backlog");

        let (selected, _) =
            select_prune(&queue, dir, &[], None, Some(BacklogReason::Merged)).unwrap();
        assert_eq!(selected, ["done-m1", "done-m2"]);

        let (selected, _) =
            select_prune(&queue, dir, &[], None, Some(BacklogReason::Dropped)).unwrap();
        assert_eq!(selected, ["done-d"]);

        let (selected, rewrites) = select_prune(&queue, dir, &[], None, None).unwrap();
        assert!(selected.is_empty());
        assert!(rewrites.is_empty());
    }

    #[test]
    fn select_prune_explicit_wins_over_keep_done_and_reason() {
        let queue = vec![
            item("done-1", BacklogState::Done, 1),
            BacklogItem {
                reason: Some(BacklogReason::Merged),
                ..item("done-2", BacklogState::Done, 2)
            },
        ];
        let dir = Path::new("apg/backlog");

        let (selected, _) = select_prune(
            &queue,
            dir,
            &strings(&["done-1"]),
            Some(0),
            Some(BacklogReason::Merged),
        )
        .unwrap();
        assert_eq!(selected, ["done-1"]);

        // An empty explicit list falls through to keep_done before reason.
        let (selected, _) =
            select_prune(&queue, dir, &[], Some(0), Some(BacklogReason::Merged)).unwrap();
        assert_eq!(selected, ["done-1", "done-2"]);
    }

    #[test]
    fn select_prune_refuses_invalid_missing_and_non_done_explicit_ids() {
        let queue = vec![
            item("done", BacklogState::Done, 1),
            item("open", BacklogState::Now, 1),
        ];
        let dir = Path::new("apg/backlog");

        let err = select_prune(&queue, dir, &strings(&["../escape"]), None, None).unwrap_err();
        assert_eq!(err.to_string(), "invalid backlog item id `../escape`");

        let err = select_prune(&queue, dir, &strings(&["ghost"]), None, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "backlog item `ghost` not found at apg/backlog/ghost.md"
        );

        let err = select_prune(&queue, dir, &strings(&["open"]), None, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "refused: backlog item `open` is `now`, not `done` — only a `done` item can be pruned"
        );

        // Explicit ids are validated before keep_done/reason are consulted.
        let err = select_prune(
            &queue,
            dir,
            &strings(&["ghost"]),
            Some(0),
            Some(BacklogReason::Merged),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "backlog item `ghost` not found at apg/backlog/ghost.md"
        );
    }

    #[test]
    fn round_trips_rank_edge_values_table() {
        for rank in [-1, -1024, 0, 1, i64::MAX, i64::MIN] {
            assert_round_trip(BacklogItem {
                id: "round-trip".into(),
                state: BacklogState::Next,
                rank,
                body: format!("rank {rank}"),
                reason: None,
                depends_on: Vec::new(),
                kind: None,
                ..Default::default()
            });
        }
    }

    #[test]
    fn round_trips_body_edge_shapes_table() {
        for body in [
            "",
            "\n",
            "\nbody\n",
            "line\n\nline",
            "---\nstate: later\nrank: 1\n---\nnot front matter",
            "  indented body  ",
        ] {
            assert_round_trip(BacklogItem {
                id: "round-trip".into(),
                state: BacklogState::Now,
                rank: 1,
                body: body.into(),
                reason: None,
                depends_on: Vec::new(),
                kind: None,
                ..Default::default()
            });
        }
    }

    #[test]
    fn round_trips_an_item_with_every_optional_field_set() {
        assert_round_trip(BacklogItem {
            id: "round-trip".into(),
            state: BacklogState::Done,
            rank: 42,
            body: "Every field\nsecond line".into(),
            reason: Some(BacklogReason::Merged),
            depends_on: vec!["dep-b".into(), "dep-a".into(), "dep-b".into()],
            kind: Some("chore".into()),
            substate: Some(DoingStatus::Blocked),
            blocked_reason: Some(BlockedReason::Explicit("waiting on review".into())),
        });

        // A kind alone round-trips.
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

        // A Merged reason alone round-trips.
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

        // A Dropped reason alone round-trips.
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
    fn legacy_bucket_line_never_reaches_the_rendered_item_table() {
        for state in ["later", "next", "now", "doing", "done"] {
            for bucket in ["now", "next", "someday"] {
                let content = format!(
                    "---\nstate: {state}\nrank: 6\nbucket: {bucket}\nkind: feature\n---\nlegacy body\n"
                );
                let parsed = BacklogItem::parse(Path::new("round-trip.md"), &content).unwrap();
                let rendered = parsed.render();
                assert!(
                    !rendered.contains("bucket:"),
                    "state {state} bucket {bucket}: {rendered}"
                );
                assert!(
                    rendered.contains(&format!("state: {state}\n")),
                    "state {state} bucket {bucket}: {rendered}"
                );
                let reparsed = BacklogItem::parse(Path::new("round-trip.md"), &rendered).unwrap();
                assert_eq!(reparsed, parsed, "state {state} bucket {bucket}");
            }
        }

        // A legacy bucket line never survives a parse → render → parse round-trip.
        let content = "---\nstate: doing\nrank: 42\nbucket: next\n---\nClaimed by a project\n";
        let item = BacklogItem::parse(Path::new("round-trip.md"), content).unwrap();
        assert!(!item.render().contains("bucket:"));
        assert_round_trip(item);
    }

    #[test]
    fn move_decision_places_before_after_and_appends_table() {
        let all = vec![
            item("mover", BacklogState::Later, 5),
            item("later-a", BacklogState::Later, 1),
            item("now-a", BacklogState::Now, 10),
            item("now-b", BacklogState::Now, 20),
        ];
        for (dest, before, after, expected_rank) in [
            (BacklogState::Now, Some("now-b"), None, 15),
            (BacklogState::Now, None, Some("now-a"), 15),
            (BacklogState::Now, None, None, 1044),
            // `before` wins when both neighbours are named.
            (BacklogState::Now, Some("now-b"), Some("now-a"), 15),
            // An empty destination bucket seeds the rank.
            (BacklogState::Next, None, None, 1024),
            (BacklogState::Later, None, Some("later-a"), 1025),
        ] {
            let moved = move_decision("mover", dest, before, after, &all).unwrap();
            assert_eq!(moved.state, dest, "dest {dest:?}");
            assert_eq!(
                moved.rank, expected_rank,
                "dest {dest:?} before {before:?} after {after:?}"
            );
            assert_eq!(moved.id, "mover");
            assert_eq!(moved.body, "body of mover");
            assert_eq!(moved.kind, Some("feature".into()));
        }
    }

    #[test]
    fn move_decision_refuses_done_terminal_source_table() {
        let all = vec![item("finished", BacklogState::Done, 3)];
        for dest in [
            BacklogState::Later,
            BacklogState::Next,
            BacklogState::Now,
            BacklogState::Doing,
            BacklogState::Done,
        ] {
            let err = move_decision("finished", dest, None, None, &all)
                .expect_err("moving a done item must refuse");
            let msg = err.to_string();
            assert!(
                msg.contains("`finished` is in `done`, and `done` is terminal"),
                "dest {dest:?}: {msg}"
            );
        }
    }

    #[test]
    fn move_decision_refuses_claim_only_and_reasonless_done_destination_table() {
        let all = vec![item("open", BacklogState::Now, 1)];
        let err = move_decision("open", BacklogState::Doing, None, None, &all)
            .expect_err("moving to doing must refuse");
        assert!(
            err.to_string()
                .contains("`doing` is a claim-only destination"),
            "{err}"
        );
        let err = move_decision("open", BacklogState::Done, None, None, &all)
            .expect_err("moving to reason-less done must refuse");
        assert!(
            err.to_string()
                .contains("`done` requires a recorded reason"),
            "{err}"
        );
    }

    #[test]
    fn move_decision_refuses_unknown_id_and_absent_destination_neighbour_table() {
        let all = vec![
            item("mover", BacklogState::Later, 5),
            item("now-a", BacklogState::Now, 10),
        ];
        let err = move_decision("ghost", BacklogState::Now, None, None, &all)
            .expect_err("an unknown id must refuse");
        assert!(
            err.to_string().contains("backlog item `ghost` not found"),
            "{err}"
        );
        let err = move_decision("mover", BacklogState::Now, Some("now-b"), None, &all)
            .expect_err("an absent before neighbour must refuse");
        assert!(
            err.to_string()
                .contains("no `now` item `now-b` to place the move before"),
            "{err}"
        );
        let err = move_decision("mover", BacklogState::Now, None, Some("now-zz"), &all)
            .expect_err("an absent after neighbour must refuse");
        assert!(
            err.to_string()
                .contains("no `now` item `now-zz` to place the move after"),
            "{err}"
        );
        // The moved item is excluded from its own destination bucket.
        let err = move_decision("mover", BacklogState::Later, Some("mover"), None, &all)
            .expect_err("an item cannot neighbour itself");
        assert!(
            err.to_string()
                .contains("no `later` item `mover` to place the move before"),
            "{err}"
        );
    }

    #[test]
    fn promote_decision_transition_and_refusal_table() {
        let mut doing_reasoned = item("doing-reasoned", BacklogState::Doing, 5);
        doing_reasoned.reason = Some(BacklogReason::Merged);
        let all = vec![
            item("later-a", BacklogState::Later, 1),
            item("next-a", BacklogState::Next, 2),
            item("now-a", BacklogState::Now, 3),
            item("doing-a", BacklogState::Doing, 4),
            doing_reasoned,
            item("done-a", BacklogState::Done, 6),
        ];
        let cases: [(&str, Result<BacklogState, &str>); 7] = [
            ("later-a", Ok(BacklogState::Next)),
            ("next-a", Ok(BacklogState::Now)),
            ("now-a", Err("`doing` is a claim-only destination")),
            ("doing-a", Err("`done` requires a recorded reason")),
            ("doing-reasoned", Ok(BacklogState::Done)),
            ("done-a", Err("`done` is terminal")),
            ("ghost", Err("backlog item `ghost` not found")),
        ];
        for (id, expected) in cases {
            match (promote_decision(id, &all), expected) {
                (Ok(promoted), Ok(state)) => {
                    assert_eq!(promoted.state, state, "id `{id}`");
                    let source = all.iter().find(|item| item.id == id).unwrap();
                    assert_eq!(promoted.rank, source.rank, "id `{id}`");
                    assert_eq!(promoted.id, id);
                }
                (Err(err), Err(fragment)) => {
                    assert!(err.to_string().contains(fragment), "id `{id}`: {err}")
                }
                (result, expected) => panic!("id `{id}`: expected {expected:?}, got {result:?}"),
            }
        }
    }

    #[test]
    fn complete_decision_refuses_missing_reason_and_non_merging_merged_table() {
        let mut spike = item("spike-item", BacklogState::Doing, 3);
        spike.kind = Some("spike".into());
        let err = complete_decision(&spike, None, true).expect_err("no reason must refuse");
        assert!(
            err.to_string().contains("usage: apg backlog complete"),
            "{err}"
        );
        let err = complete_decision(&spike, Some(BacklogReason::Merged), true)
            .expect_err("--merged on a merge: false kind must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("merge: false") && msg.contains("--dropped"),
            "{msg}"
        );
        // --dropped is the documented path for a non-merging kind.
        let dropped = complete_decision(&spike, Some(BacklogReason::Dropped), true).unwrap();
        assert_eq!(dropped.state, BacklogState::Done);
        assert_eq!(dropped.reason, Some(BacklogReason::Dropped));
        // --merged on a merging kind is accepted.
        let feature = item("feature-item", BacklogState::Now, 4);
        let merged = complete_decision(&feature, Some(BacklogReason::Merged), false).unwrap();
        assert_eq!(merged.state, BacklogState::Done);
        assert_eq!(merged.reason, Some(BacklogReason::Merged));
        // An item with no kind line is never a non-merging kind.
        let mut kindless = item("kindless", BacklogState::Now, 5);
        kindless.kind = None;
        let merged = complete_decision(&kindless, Some(BacklogReason::Merged), true).unwrap();
        assert_eq!(merged.state, BacklogState::Done);
        assert_eq!(merged.reason, Some(BacklogReason::Merged));
    }

    #[test]
    fn update_decision_refuses_done_terminal_and_claim_only_state_table() {
        let defined = defined_kinds();
        let types_dir = Path::new("/repo/apg/types");
        let mut closed = item("closed", BacklogState::Done, 2);
        closed.reason = Some(BacklogReason::Merged);
        let all = vec![item("open", BacklogState::Now, 1), closed];

        for word in ["later", "next", "now", "doing"] {
            let err = update_decision(
                "closed",
                None,
                None,
                Some(word),
                None,
                None,
                &defined,
                types_dir,
                &all,
            )
            .expect_err("leaving done must refuse");
            let msg = err.to_string();
            assert!(
                msg.contains("`closed` is in `done`, and `done` is terminal"),
                "word `{word}`: {msg}"
            );
        }
        // A done item may stay done while another field changes.
        let kept = update_decision(
            "closed",
            None,
            Some("new body"),
            Some("done"),
            None,
            None,
            &defined,
            types_dir,
            &all,
        )
        .unwrap();
        assert_eq!(kept.state, BacklogState::Done);
        assert_eq!(kept.body, "new body");

        let err = update_decision(
            "open",
            None,
            None,
            Some("doing"),
            None,
            None,
            &defined,
            types_dir,
            &all,
        )
        .expect_err("moving to doing must refuse");
        assert!(
            err.to_string()
                .contains("`doing` is a claim-only destination"),
            "{err}"
        );
        let err = update_decision(
            "open",
            None,
            None,
            Some("done"),
            None,
            None,
            &defined,
            types_dir,
            &all,
        )
        .expect_err("moving to reason-less done must refuse");
        assert!(
            err.to_string()
                .contains("`done` requires a recorded reason"),
            "{err}"
        );
        // An ordinary state update is accepted.
        let moved = update_decision(
            "open",
            None,
            None,
            Some("later"),
            None,
            None,
            &defined,
            types_dir,
            &all,
        )
        .unwrap();
        assert_eq!(moved.state, BacklogState::Later);
        // An unknown state word is refused.
        let err = update_decision(
            "open",
            None,
            None,
            Some("someday"),
            None,
            None,
            &defined,
            types_dir,
            &all,
        )
        .expect_err("an unknown state word must refuse");
        assert!(
            err.to_string().contains("unknown backlog state `someday`"),
            "{err}"
        );
    }

    #[test]
    fn update_decision_refuses_a_dependency_cycle_table() {
        let defined = defined_kinds();
        let types_dir = Path::new("/repo/apg/types");
        let mut b = item("b", BacklogState::Now, 2);
        b.depends_on = vec!["a".into()];
        let all = vec![item("a", BacklogState::Now, 1), b];

        let self_dep = strings(&["a"]);
        let err = update_decision(
            "a",
            None,
            None,
            None,
            None,
            Some(&self_dep),
            &defined,
            types_dir,
            &all,
        )
        .expect_err("a self-edge must refuse");
        assert!(
            err.to_string().contains("`a` cannot depend on itself"),
            "{err}"
        );
        let on_b = strings(&["b"]);
        let err = update_decision(
            "a",
            None,
            None,
            None,
            None,
            Some(&on_b),
            &defined,
            types_dir,
            &all,
        )
        .expect_err("closing the cycle must refuse");
        assert!(
            err.to_string()
                .contains("would form a dependency cycle: a -> b -> a"),
            "{err}"
        );
        // A valid dependency list is accepted, and an empty list clears it.
        let on_ghost = strings(&["ghost"]);
        let updated = update_decision(
            "a",
            None,
            None,
            None,
            None,
            Some(&on_ghost),
            &defined,
            types_dir,
            &all,
        )
        .unwrap();
        assert_eq!(updated.depends_on, ["ghost"]);
        let cleared = update_decision(
            "a",
            None,
            None,
            None,
            None,
            Some(&[]),
            &defined,
            types_dir,
            &all,
        )
        .unwrap();
        assert!(cleared.depends_on.is_empty());
    }

    #[test]
    fn add_decision_refuses_a_self_edge_or_cycle_dependency_table() {
        let defined = defined_kinds();
        let types_dir = Path::new("/repo/apg/types");
        let a = item("a", BacklogState::Now, 1);
        let mut b = item("b", BacklogState::Now, 2);
        b.depends_on = vec!["c".into()];
        let cyclic = vec![a.clone(), b];

        let self_dep = strings(&["c"]);
        let err = add_decision(
            "c",
            "feature",
            "body",
            BacklogState::Now,
            None,
            &self_dep,
            &defined,
            types_dir,
            &cyclic,
        )
        .expect_err("a self-edge must refuse");
        assert!(
            err.to_string().contains("`c` cannot depend on itself"),
            "{err}"
        );
        let on_b = strings(&["b"]);
        let err = add_decision(
            "c",
            "feature",
            "body",
            BacklogState::Now,
            None,
            &on_b,
            &defined,
            types_dir,
            &cyclic,
        )
        .expect_err("closing the cycle must refuse");
        assert!(
            err.to_string()
                .contains("would form a dependency cycle: c -> b -> c"),
            "{err}"
        );

        // Acyclic, dangling and explicit-rank additions are accepted.
        let plain = vec![a, item("b", BacklogState::Now, 2)];
        let on_a = strings(&["a"]);
        let added = add_decision(
            "c",
            "feature",
            "body",
            BacklogState::Now,
            None,
            &on_a,
            &defined,
            types_dir,
            &plain,
        )
        .unwrap();
        assert_eq!(added.depends_on, ["a"]);
        assert!(added.rank > 2, "appended past the bucket: {}", added.rank);
        let on_ghost = strings(&["ghost"]);
        let dangling = add_decision(
            "c",
            "feature",
            "body",
            BacklogState::Now,
            None,
            &on_ghost,
            &defined,
            types_dir,
            &plain,
        )
        .unwrap();
        assert_eq!(dangling.depends_on, ["ghost"]);
        let explicit = add_decision(
            "c",
            "feature",
            "body",
            BacklogState::Next,
            Some(77),
            &[],
            &defined,
            types_dir,
            &plain,
        )
        .unwrap();
        assert_eq!(explicit.rank, 77);
        assert_eq!(explicit.state, BacklogState::Next);
    }

    #[test]
    fn rm_decision_refuses_while_a_dependent_names_the_item_table() {
        let mut dep_a = item("dep-a", BacklogState::Now, 1);
        dep_a.depends_on = vec!["target".into()];
        let mut dep_b = item("dep-b", BacklogState::Next, 2);
        dep_b.depends_on = vec!["target".into(), "other".into()];
        let all = vec![dep_a, dep_b];

        let err = rm_decision("target", &all).expect_err("a depended-on item must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("`target` is a dependency of `dep-a`, `dep-b`"),
            "{msg}"
        );
        // A leaf item nobody names, an unknown id and an empty queue are removable.
        rm_decision("dep-b", &all).expect("a leaf item is removable");
        rm_decision("ghost", &all).expect("an unknown id is removable");
        rm_decision("target", &[]).expect("an empty queue is removable");
    }
}
