//! e2e tier -- real I/O: every test here opens the real redb file backend and
//! the real `specs.lock` flock on a scratch temp directory. Each is `#[ignore]`d,
//! so a plain `cargo test` never runs one; the only entry point is the named
//! guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
//!
//! The fixtures below are non-`#[test]` helpers and live at file scope, outside
//! the `e2e` tier, as the layout requires.

use apg::artifacts::stamp::event::StampEvent;
use apg::artifacts::stamp::gate::{Stage, predecessor_requirements, require_predecessor};
use apg::artifacts::stamp::issue::issue_stamp;
use apg::artifacts::stamp::relevant_set::StampName;
use apg::artifacts::stamp::serialise::serialise_log;
use apg::artifacts::stamp::store::{StampStore, store_path};
use apg::layers::{LAYERS_DIR, Layer};
use apg::specs;
use apg::testutil::Repo;
use std::path::PathBuf;

/// A scratch directory under the system temp dir, removed when dropped so a
/// panicking assertion still leaves nothing behind. The `apg/` layout directory
/// beneath it is the real filesystem root every test appends into — never the
/// apg repo (`global.constraint.no-real-project-test`).
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> ScratchDir {
        let path =
            std::env::temp_dir().join(format!("apg-stamp-store-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        ScratchDir { path }
    }

    /// The worktree's `apg/` layout directory: `<scratch>/apg`.
    fn apg_root(&self) -> PathBuf {
        self.path.join("apg")
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A `stamp-issued` event under the given stamp `name`.
fn stamp(name: &str, sha: &str) -> StampEvent {
    StampEvent::StampIssued {
        sha: sha.into(),
        name: name.into(),
        signer: "alice".into(),
    }
}

mod e2e {
    use super::*;

    /// Appending to a real redb file backend persists each event under
    /// `apg/.trans/stamp.redb`, and both the live handle and a fresh read-only
    /// handle on the same file read them back in order.
    #[test]
    #[ignore = "e2e tier: real fs/redb/lock; run via cargo test-e2e"]
    fn append_persists_events_to_the_real_redb_file_and_reads_them_back() {
        let scratch = ScratchDir::new("append");
        let apg_root = scratch.apg_root();
        let store = StampStore::create(&apg_root).unwrap();

        let file = store_path(&apg_root);
        assert!(
            file.exists(),
            "the real redb file backend must be on disk at {}",
            file.display()
        );

        let first = stamp("sign-off", "abc123");
        let second = StampEvent::FeedbackOpened {
            sha: "abc123".into(),
            feedback: "stamp-store/feedback-1".into(),
        };
        assert_eq!(store.append(&first).unwrap(), 1);
        assert_eq!(store.append(&second).unwrap(), 2);

        let events: Vec<(u64, StampEvent)> = store.events().unwrap();
        assert_eq!(events, vec![(1, first), (2, second)]);

        // A fresh read-only handle on the same file observes what was appended.
        drop(store);
        let reopened = StampStore::open(&apg_root)
            .unwrap()
            .expect("the store exists after its first append");
        let events: Vec<(u64, StampEvent)> = reopened.events().unwrap();
        assert_eq!(events.len(), 2);
    }

    /// Sequential appends yield strictly increasing sequence numbers, starting
    /// at 1 and never repeating — the store-assigned `seq` is monotonic.
    #[test]
    #[ignore = "e2e tier: real fs/redb/lock; run via cargo test-e2e"]
    fn sequential_appends_assign_strictly_increasing_seqs() {
        let scratch = ScratchDir::new("seq");
        let apg_root = scratch.apg_root();
        let store = StampStore::create(&apg_root).unwrap();

        let assigned: Vec<u64> = (1..=4)
            .map(|n| {
                store
                    .append(&stamp(&format!("stamp-{n}"), &format!("sha{n}")))
                    .unwrap()
            })
            .collect();
        assert_eq!(assigned, vec![1, 2, 3, 4]);

        let events: Vec<(u64, StampEvent)> = store.events().unwrap();
        let seqs: Vec<u64> = events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
        assert!(
            seqs.windows(2).all(|pair| pair[0] < pair[1]),
            "seqs must be strictly increasing, got {seqs:?}"
        );
    }

    /// An append takes the real `acquire_spec_lock`: the durable-write flock file
    /// `apg/.trans/specs.lock` exists after the append and did not before it,
    /// and a second handle on the same path observes the appended event.
    #[test]
    #[ignore = "e2e tier: real fs/redb/lock; run via cargo test-e2e"]
    fn append_takes_the_real_spec_lock() {
        let scratch = ScratchDir::new("lock");
        let apg_root = scratch.apg_root();
        let store = StampStore::create(&apg_root).unwrap();

        let lock = apg_root.join(".trans").join("specs.lock");
        assert!(
            !lock.exists(),
            "opening the store must not create the durable-write lock: {}",
            lock.display()
        );

        store.append(&stamp("sign-off", "abc123")).unwrap();
        assert!(
            lock.exists(),
            "append must take the real acquire_spec_lock, which creates {}",
            lock.display()
        );

        drop(store);
        let second = StampStore::open(&apg_root)
            .unwrap()
            .expect("the store exists after append");
        let events: Vec<(u64, StampEvent)> = second.events().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 1);
    }

    /// The log's durable record is JSONL: one JSON object per event, one per
    /// line, in the input's `seq` order, each line carrying its `seq` beside the
    /// event's own `kind` and fields — and an empty log renders the empty
    /// string. A real redb store's `events()` feeds the renderer unchanged.
    #[test]
    #[ignore = "e2e tier: real fs/redb/lock; run via cargo test-e2e"]
    fn serialise_log_renders_one_json_object_per_event_in_seq_order() {
        let events: Vec<(u64, StampEvent)> = vec![
            (1, stamp("sign-off", "abc123")),
            (
                2,
                StampEvent::FeedbackOpened {
                    sha: "abc123".into(),
                    feedback: "stamp-store/feedback-1".into(),
                },
            ),
            (
                3,
                StampEvent::FeedbackResolved {
                    sha: "abc123".into(),
                    feedback: "stamp-store/feedback-1".into(),
                },
            ),
        ];

        // Every non-empty rendering is newline-terminated, so it ends in
        // exactly one trailing newline.
        let rendered = serialise_log(&events);
        assert!(
            rendered.ends_with('\n'),
            "a non-empty log must be newline-terminated, got {rendered:?}"
        );

        // One line per event, each line one parseable JSON object.
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines.len(),
            events.len(),
            "one line per event, got {rendered:?}"
        );
        let parsed: Vec<serde_json::Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("each log line is one JSON object"))
            .collect();
        assert!(parsed.iter().all(serde_json::Value::is_object));

        // The rendered order is the input's seq order, and each line carries its
        // own seq beside the variant's `kind` and fields.
        let seqs: Vec<u64> = parsed
            .iter()
            .map(|line| line["seq"].as_u64().expect("every line carries its seq"))
            .collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        for (line, event) in parsed.iter().zip(&events) {
            assert_eq!(line["seq"].as_u64(), Some(event.0));
            assert_eq!(line["sha"], "abc123");
        }
        assert_eq!(parsed[0]["kind"], "stamp-issued");
        assert_eq!(parsed[0]["name"], "sign-off");
        assert_eq!(parsed[0]["signer"], "alice");
        assert_eq!(parsed[1]["kind"], "feedback-opened");
        assert_eq!(parsed[1]["feedback"], "stamp-store/feedback-1");
        assert_eq!(parsed[2]["kind"], "feedback-resolved");
        assert_eq!(parsed[2]["feedback"], "stamp-store/feedback-1");

        // An empty log renders nothing at all — not even a newline.
        assert_eq!(serialise_log(&[]), "");

        // The end-to-end form: a real file store's events render identically.
        let scratch = ScratchDir::new("serialise");
        let apg_root = scratch.apg_root();
        let store = StampStore::create(&apg_root).unwrap();
        for (_, event) in &events {
            store.append(event).unwrap();
        }
        let stored: Vec<(u64, StampEvent)> = store.events().unwrap();
        assert_eq!(stored, events, "the store reads back in seq order");
        assert_eq!(
            serialise_log(&stored),
            rendered,
            "a real store's events render as the same JSONL"
        );
    }

    /// `require_predecessor` refuses a stage whose predecessor review the real
    /// stamp log never recorded: the error names that review as missing, and the
    /// call appends no event — the log carries the same event count afterwards.
    /// A solution-layer write's one predecessor is `review:domain`, a tier name,
    /// so the check opens no `db.lbug`; the scratch temp-dir repo is there for
    /// the worktree capture the read still takes.
    #[test]
    #[ignore = "e2e tier: real fs/redb/git; run via cargo test-e2e"]
    fn require_predecessor_refuses_a_predecessor_the_log_never_recorded() {
        let repo = Repo::new("gate-missing-predecessor");
        let apg_root = repo.apg_root();

        // A real log holding real reviews — everything but `review:domain`.
        let store = StampStore::create(&apg_root).unwrap();
        store
            .append(&stamp("review:requirements", "sha-requirements"))
            .unwrap();
        store
            .append(&stamp("review:solution", "sha-solution"))
            .unwrap();
        let before: Vec<(u64, StampEvent)> = store.events().unwrap();
        assert!(
            before.iter().all(|(_, event)| !matches!(
                event,
                StampEvent::StampIssued { name, .. } if *name == "review:domain"
            )),
            "the fixture must have recorded every review but the required predecessor: {before:?}"
        );
        drop(store);

        let required = predecessor_requirements(Stage::LayerWrite(Layer::Solution), false);
        assert_eq!(required, vec![StampName::Domain]);

        let refusal = require_predecessor(&apg_root, "demo", &required)
            .expect_err("the log recorded no `review:domain`, so the stage is refused");
        assert!(
            refusal.to_string().contains("missing: review:domain"),
            "the refusal must name the missing predecessor, got: {refusal}"
        );

        let after: Vec<(u64, StampEvent)> = StampStore::open(&apg_root)
            .unwrap()
            .expect("the log exists after the fixture appends")
            .events()
            .unwrap();
        assert_eq!(
            after.len(),
            before.len(),
            "the refusal appends no event: {before:?} -> {after:?}"
        );
    }

    /// `require_predecessor` refuses a predecessor whose recorded sha no longer
    /// matches the recomputed worktree content: the domain review is issued over
    /// the current content, a domain node file then lands, and the gate names
    /// `review:domain` as **stale** — never as missing — while a name the log
    /// never recorded (`review:requirements`) is named only as missing, never as
    /// stale. Both names are the shared map's: a write whose halves sit in the
    /// domain and solution layers demands each half's predecessor, unioned. Tier
    /// names need no `db.lbug`; the scratch temp-dir repo is there for the
    /// worktree capture both the issuer and the recomputation take.
    #[test]
    #[ignore = "e2e tier: real fs/redb/git; run via cargo test-e2e"]
    fn require_predecessor_names_a_superseded_predecessor_stale_not_missing() {
        let repo = Repo::new("gate-stale-predecessor");
        let apg_root = repo.apg_root();

        // A real review of the domain tier as it stands: the issuer derives the
        // sha from the content it reviews, so the recorded sha is current here.
        issue_stamp(
            StampName::Domain,
            "review:domain",
            &apg_root,
            "demo",
            "alice",
        )
        .expect("issuing the domain review over the unchanged fixture");

        // The reviewed content moves after the review: one new domain node file
        // lands untracked, so the domain relevant set grows by that path and the
        // recorded sha no longer recomputes.
        repo.write(
            &format!(
                "{}/{LAYERS_DIR}/{}/service/place-order.json",
                specs::LAYOUT,
                Layer::Domain.layer_dir()
            ),
            "{\"layer\": \"domain\"}\n",
        );

        // The union an `apg edge` write whose halves sit in the domain and
        // solution layers demands: the domain half needs `review:requirements`,
        // the solution half `review:domain`.
        let mut required = predecessor_requirements(Stage::LayerWrite(Layer::Domain), false);
        required.extend(predecessor_requirements(
            Stage::LayerWrite(Layer::Solution),
            false,
        ));
        assert_eq!(
            required,
            vec![StampName::Requirements, StampName::Domain],
            "the two halves' predecessor sets, unioned in the map's order"
        );

        let refusal = require_predecessor(&apg_root, "demo", &required)
            .expect_err("the domain content moved after its review, so it is stale");
        let message = refusal.to_string();
        assert!(
            message.contains("missing: review:requirements; "),
            "the never-recorded name is listed as missing and nothing else is: {message}"
        );
        assert!(
            message.contains(
                "stale (the content changed since the stamp was issued): review:domain — issue each predecessor"
            ),
            "the superseded name is listed as stale and nothing else is: {message}"
        );
    }

    /// `require_predecessor` passes a predecessor whose recorded sha still equals
    /// a fresh recomputation of the reviewed content — the solution-layer stage
    /// sits above a current `review:domain` — and the passing check appends
    /// nothing: the real log keeps the same event count and the same stored
    /// bytes. `review:domain` is a tier name, so the check opens no `db.lbug`;
    /// the scratch temp-dir repo is there for the worktree capture both the
    /// issuer and the recomputation take.
    #[test]
    #[ignore = "e2e tier: real fs/redb/git; run via cargo test-e2e"]
    fn require_predecessor_passes_a_current_predecessor_and_appends_nothing() {
        let repo = Repo::new("gate-current-predecessor");
        let apg_root = repo.apg_root();

        // A real review over the unchanged worktree: the issuer derives the sha
        // from the content it reviews, so the recorded sha is current here.
        issue_stamp(
            StampName::Domain,
            "review:domain",
            &apg_root,
            "demo",
            "alice",
        )
        .expect("issuing the domain review over the unchanged fixture");

        // Snapshot the real log's stored bytes and its events before the check;
        // `issue_stamp` dropped its write handle, so the file is settled.
        let before_bytes = std::fs::read(store_path(&apg_root)).expect("reading the real log file");
        let before: Vec<(u64, StampEvent)> = StampStore::open(&apg_root)
            .unwrap()
            .expect("the log exists after the issuance")
            .events()
            .unwrap();
        assert_eq!(
            before.len(),
            1,
            "the fixture recorded exactly one review: {before:?}"
        );

        let required = predecessor_requirements(Stage::LayerWrite(Layer::Solution), false);
        assert_eq!(required, vec![StampName::Domain]);

        require_predecessor(&apg_root, "demo", &required)
            .expect("a current `review:domain` satisfies the solution-layer stage");

        let after: Vec<(u64, StampEvent)> = StampStore::open(&apg_root)
            .unwrap()
            .expect("the log still exists after the passing check")
            .events()
            .unwrap();
        assert_eq!(after, before, "the passing check appends no event");
        assert_eq!(
            std::fs::read(store_path(&apg_root)).unwrap(),
            before_bytes,
            "the passing check leaves the log's stored bytes unchanged"
        );
    }
}
