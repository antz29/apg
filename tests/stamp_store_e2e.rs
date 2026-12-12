//! e2e tier -- real I/O: every test here opens the real redb file backend and
//! the real `specs.lock` flock on a scratch temp directory. Each is `#[ignore]`d,
//! so a plain `cargo test` never runs one; the only entry point is the named
//! guard `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
//!
//! The fixtures below are non-`#[test]` helpers and live at file scope, outside
//! the `e2e` tier, as the layout requires.

use apg::artifacts::stamp::event::StampEvent;
use apg::artifacts::stamp::serialise::serialise_log;
use apg::artifacts::stamp::store::{StampStore, store_path};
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
}
