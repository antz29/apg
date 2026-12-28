use super::*;

mod unit {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn iso8601_formats_known_epochs() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
        // The live formatter produces the same shape.
        let now = now_iso8601();
        assert_eq!(now.len(), "YYYY-MM-DDTHH:MM:SSZ".len());
        assert!(now.ends_with('Z'));
        assert!(now.as_bytes()[10] == b'T');
    }

    /// The refusal shapes (R3): every flavour names the current branch or
    /// checkout and carries exactly one `Fix:` line naming `apg project start`
    /// and the move into the project worktree. Pure: constructed identities.
    #[test]
    fn membership_refusal_names_branch_and_one_fix_line() {
        let identity =
            |branch: &str, default: &str, checkout: &str, is_worktree: bool| RepoIdentity {
                main_root: std::path::PathBuf::from("/repo"),
                checkout_root: std::path::PathBuf::from(checkout),
                is_worktree,
                branch: Some(branch.to_string()),
                default_branch: Some(default.to_string()),
                head_sha: Some("abc".into()),
            };
        let assert_fix = |msg: &str| {
            assert_eq!(msg.matches("Fix:").count(), 1, "one Fix line: {msg}");
            assert!(msg.starts_with("mutation refused — "), "{msg}");
            assert!(msg.contains("apg project start"), "{msg}");
            assert!(msg.contains("work inside its worktree"), "{msg}");
        };

        // Half 1, on the default branch: names `main` and the rule.
        let msg = format!(
            "{:#}",
            membership_refusal(&identity("main", "main", "/repo", false), "foo")
        );
        assert!(msg.contains("half 1 (branch)"), "{msg}");
        assert!(msg.contains("branch `main`"), "{msg}");
        assert!(
            msg.contains("default branch is never a mutation place"),
            "{msg}"
        );
        assert_fix(&msg);

        // Half 1, on another project branch: names both branches.
        let msg = format!(
            "{:#}",
            membership_refusal(
                &identity("bar", "main", "/repo/apg/.worktrees/bar", true),
                "foo"
            )
        );
        assert!(msg.contains("half 1 (branch)"), "{msg}");
        assert!(msg.contains("branch `bar`"), "{msg}");
        assert!(msg.contains("branch `foo`"), "{msg}");
        assert_fix(&msg);

        // Project-is-the-default: names the default branch and the rule.
        let msg = format!(
            "{:#}",
            membership_refusal(&identity("main", "main", "/repo", false), "main")
        );
        assert!(msg.contains("branch `main`"), "{msg}");
        assert!(
            msg.contains("default branch is never a mutation place"),
            "{msg}"
        );
        assert_fix(&msg);

        // Half 2: on the right branch, wrong checkout — names the branch and
        // both checkouts.
        let msg = format!(
            "{:#}",
            membership_refusal(
                &identity("foo", "main", "/repo/apg/.worktrees/bar", true),
                "foo"
            )
        );
        assert!(msg.contains("half 2 (worktree)"), "{msg}");
        assert!(msg.contains("branch `foo`"), "{msg}");
        assert!(msg.contains("/repo/apg/.worktrees/bar"), "{msg}");
        assert!(msg.contains("/repo/apg/.worktrees/foo"), "{msg}");
        assert_fix(&msg);
    }

    /// The pure ignore verdict (R1): paths are already workdir-relative, the
    /// tracked set and the ignore oracle are fakes, so every verdict is decided
    /// without git, filesystem or process I/O.
    #[test]
    fn decide_ignored_honours_tracked_and_empty_precedence() {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};

        // Fakes: a tracked set, and an ignore oracle that answers "ignored" for
        // exactly the two glob-matching inputs below.
        let tracked: HashSet<PathBuf> = HashSet::from([PathBuf::from("target/debug/app")]);
        let oracle = |rel: &Path| {
            rel == Path::new("target/debug/app") || rel == Path::new("node_modules/dep/index.js")
        };

        // 1. tracked_path_declined_despite_matching_ignore_glob: the oracle
        //    would say ignored, the tracked set wins.
        assert!(
            !decide_ignored(Path::new("target/debug/app"), &tracked, oracle),
            "tracked path must never be ignored, even when it matches an ignore glob"
        );

        // 2. untracked_ignored_path_ignored: the oracle decides.
        assert!(
            decide_ignored(Path::new("node_modules/dep/index.js"), &tracked, oracle),
            "an untracked path the rules ignore is ignored"
        );

        // 3. untracked_unignored_path_kept.
        assert!(
            !decide_ignored(Path::new("src/main.rs"), &tracked, oracle),
            "an untracked path the rules keep is kept"
        );

        // 4. empty_relative_path_kept: declined before the oracle is consulted.
        assert!(
            !decide_ignored(Path::new(""), &tracked, oracle),
            "an empty relative path is never ignored"
        );
    }

    /// The content-identity fold is a pure function of HEAD + entries: the same
    /// input twice yields the same `(clean, key)`, and the fold's own
    /// `(path, bits)` sort makes entry order irrelevant. Constructed values
    /// only — no repository, index or filesystem.
    #[test]
    fn fold_status_entries_is_deterministic_and_order_independent() {
        let entries = [
            StatusEntry {
                path: "src/b.rs".into(),
                bits: 0x0000_0100,
                index_oid: Some("bbbb".into()),
                content: Some(b"b".to_vec()),
            },
            StatusEntry {
                path: "src/a.rs".into(),
                bits: 0x0000_0001,
                index_oid: None,
                content: Some(b"a".to_vec()),
            },
            StatusEntry {
                path: "src/c.rs".into(),
                bits: 0x0000_0080,
                index_oid: None,
                content: None,
            },
        ];
        let first = fold_status_entries("deadbeef", &entries);
        assert_eq!(first, fold_status_entries("deadbeef", &entries));
        let mut shuffled = entries.clone();
        shuffled.reverse();
        assert_eq!(
            first,
            fold_status_entries("deadbeef", &shuffled),
            "the fold sorts by (path, bits)"
        );
        assert_eq!(first.1.len(), 16, "a 16-hex-digit key");
    }

    /// `clean` is exactly "the collection is empty": an empty slice is clean,
    /// and any entry at all is not, whatever its status bits or content.
    #[test]
    fn fold_status_entries_is_clean_only_when_empty() {
        assert!(fold_status_entries("deadbeef", &[]).0);
        let entry = StatusEntry {
            path: "src/lib.rs".into(),
            bits: 0,
            index_oid: None,
            content: None,
        };
        assert!(
            !fold_status_entries("deadbeef", &[entry]).0,
            "one entry is a change"
        );
    }

    /// Every folded field moves the key: the working-tree bytes, the status
    /// bits, and membership itself.
    #[test]
    fn fold_status_entries_key_flips_on_content_bits_and_membership() {
        let base = StatusEntry {
            path: "src/lib.rs".into(),
            bits: 0x0000_0100,
            index_oid: Some("0123abcd".into()),
            content: Some(b"one".to_vec()),
        };
        let key = |e: &StatusEntry| fold_status_entries("head", std::slice::from_ref(e)).1;

        let mut content_edit = base.clone();
        content_edit.content = Some(b"two".to_vec());
        assert_ne!(key(&base), key(&content_edit), "bytes change the key");

        let mut bits_edit = base.clone();
        bits_edit.bits = 0x0000_0200;
        assert_ne!(key(&base), key(&bits_edit), "status bits change the key");

        let (clean, with_extra) = fold_status_entries(
            "head",
            &[
                base.clone(),
                StatusEntry {
                    path: "src/new.rs".into(),
                    bits: 0x0000_0002,
                    index_oid: None,
                    content: None,
                },
            ],
        );
        assert!(!clean);
        assert_ne!(key(&base), with_extra, "an added entry changes the key");
        assert_ne!(
            fold_status_entries("head", &[]).1,
            key(&base),
            "a removed entry changes the key"
        );
    }

    /// Pins the digest byte-for-byte. Derivation: an independent reference
    /// FNV-1a 64 loop (seed `0xcbf2_9ce4_8422_2325`) over the HEAD sha, then
    /// the entries sorted by `(path, bits)` — `a.txt`, `b.txt`, `c.txt`,
    /// `d.txt` — each folding path bytes → status bits little-endian
    /// (`01000000`, `00010000`, `20000000`, `00800000`) → index-oid string →
    /// working-tree bytes, rendered `{h:016x}`. The entries cover `index_oid`
    /// `Some`/`None` and `content` `Some`/`None` with nonzero asymmetric bits.
    #[test]
    fn fold_status_entries_matches_the_pinned_digest() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let entries = [
            StatusEntry {
                path: "a.txt".into(),
                bits: 0x0000_0001,
                index_oid: Some("1111111111111111111111111111111111111111".into()),
                content: Some(b"alpha".to_vec()),
            },
            StatusEntry {
                path: "b.txt".into(),
                bits: 0x0000_0100,
                index_oid: Some("2222222222222222222222222222222222222222".into()),
                content: None,
            },
            StatusEntry {
                path: "c.txt".into(),
                bits: 0x0000_0020,
                index_oid: None,
                content: Some(b"gamma".to_vec()),
            },
            StatusEntry {
                path: "d.txt".into(),
                bits: 0x0000_8000,
                index_oid: None,
                content: None,
            },
        ];
        assert_eq!(
            fold_status_entries(head, &entries),
            (false, "88227b9c35351ba6".to_string()),
            "pinned fold over the fixed input"
        );
        let mut reversed = entries.clone();
        reversed.reverse();
        assert_eq!(
            fold_status_entries(head, &reversed).1,
            "88227b9c35351ba6",
            "the pinned digest is order-independent"
        );
        // The head-only key (the `statuses()`-error digest): seed + HEAD alone.
        assert_eq!(
            fold_status_entries(head, &[]),
            (true, "1b6e0c21d8c6042d".to_string()),
            "an empty collection folds to the head-only key"
        );
    }

    /// `classify_freshness` folds constructed facts only. Pins that no
    /// database or no HEAD sha is `NotApplicable` carrying the precondition's
    /// labels through unchanged, an empty difference set is `Fresh`, and a
    /// non-empty one is `Stale` carrying exactly those labels in order.
    #[test]
    fn classify_freshness_maps_not_applicable_fresh_and_stale() {
        let current = || GitState {
            sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
            clean: true,
            content_key: Some("0123456789abcdef".into()),
        };
        let recorded = || RecordedScan {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            clean: true,
            content_key: Some("0123456789abcdef".into()),
        };

        // No database: N/A even with a captured HEAD sha; the precondition's
        // label passes through unchanged.
        assert_eq!(
            classify_freshness(current(), Some(recorded()), false, vec!["database"]),
            FreshnessSnapshot::NotApplicable {
                current: current(),
                recorded: Some(recorded()),
                differing: vec!["database"],
            }
        );
        // Database present but no HEAD sha (no repo / unborn HEAD): N/A.
        let unborn = GitState {
            sha: None,
            clean: false,
            content_key: None,
        };
        assert_eq!(
            classify_freshness(unborn.clone(), None, true, vec!["git sha"]),
            FreshnessSnapshot::NotApplicable {
                current: unborn,
                recorded: None,
                differing: vec!["git sha"],
            }
        );
        // Database + HEAD + nothing differing is Fresh.
        assert_eq!(
            classify_freshness(current(), Some(recorded()), true, vec![]),
            FreshnessSnapshot::Fresh {
                current: current(),
                recorded: Some(recorded()),
            }
        );
        // Database + HEAD + differences is Stale, labels exactly in order.
        assert_eq!(
            classify_freshness(current(), Some(recorded()), true, vec!["sha", "clean"]),
            FreshnessSnapshot::Stale {
                current: current(),
                recorded: Some(recorded()),
                differing: vec!["sha", "clean"],
            }
        );
    }

    /// The freshness invariant is pinned on the
    /// constructed verdicts — an empty difference set can never be `Stale`
    /// (it is `Fresh`), and every `Stale` verdict carries a non-empty
    /// `differing` list, so a stale result always names a differing input.
    #[test]
    fn classify_freshness_stale_always_names_a_differing_input() {
        let current = GitState {
            sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
            clean: true,
            content_key: Some("0123456789abcdef".into()),
        };
        assert!(matches!(
            classify_freshness(current.clone(), None, true, vec![]),
            FreshnessSnapshot::Fresh { .. }
        ));
        for labels in [
            vec!["sha"],
            vec!["sha", "cleanliness"],
            vec!["sha", "cleanliness", "content key", "schema"],
        ] {
            match classify_freshness(current.clone(), None, true, labels.clone()) {
                FreshnessSnapshot::Stale { differing, .. } => {
                    assert!(
                        !differing.is_empty(),
                        "a stale verdict always names at least one differing input"
                    );
                    assert_eq!(differing, labels, "stale labels carry through in order");
                }
                other => panic!("expected Stale for {labels:?}, got {other:?}"),
            }
        }
    }

    /// A transient lock/busy failure is classified retryable; a terminal one is
    /// not. Both directions are asserted explicitly, and the wrapped case
    /// confirms the whole `{err:#}` chain is scanned.
    #[test]
    fn is_transient_read_error_classifies_lock_busy_and_terminal() {
        let transient = [
            anyhow::Error::msg("Could not set lock on file /repo/apg/.trans/db.lbug"),
            anyhow::Error::msg("resource temporarily unavailable"),
            anyhow::Error::msg("could not set lock on file db.lbug")
                .context("opening the database"),
        ];
        for err in transient {
            assert!(
                is_transient_read_error(&err),
                "expected transient for `{err:#}`"
            );
        }

        let terminal = [
            anyhow::Error::msg("no such table: Foo"),
            anyhow::Error::msg("clock skew detected"),
            anyhow::Error::msg("blocked by policy"),
            anyhow::Error::msg("some unrelated read error"),
        ];
        for err in terminal {
            assert!(
                !is_transient_read_error(&err),
                "expected terminal for `{err:#}`"
            );
        }

        // A lock-order refusal names `specs.lock` but is never transient: it is
        // a distinguished refusal to release specs.lock for, not contention.
        let refusal = || {
            anyhow::Error::new(crate::session::LockOrderRefusal::new(Path::new(
                "/repo/apg",
            )))
        };
        for err in [refusal(), refusal().context("opening the database")] {
            assert!(
                !is_transient_read_error(&err),
                "a lock-order refusal is never transient: `{err:#}`"
            );
        }
    }

    /// A reader failing transiently N times (well under the bound) then
    /// returning `Ok` retries exactly N times and succeeds; every injected
    /// sleep is one `FRESHNESS_READ_STEP`.
    #[test]
    fn freshness_read_retry_retries_transient_until_success() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let mut reads = 0;
        let mut sleeps: Vec<Duration> = Vec::new();
        let result = freshness_read_retry(
            database,
            || {
                reads += 1;
                if reads <= 3 {
                    Err(anyhow::Error::msg("Could not set lock on file db.lbug"))
                } else {
                    Ok("row")
                }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(result.unwrap(), "row");
        assert_eq!(reads, 4, "three transient failures then one success");
        assert_eq!(sleeps, vec![FRESHNESS_READ_STEP; 3], "one step per retry");
    }

    /// A terminal failure returns at once: no sleep, one read, and a
    /// `FreshnessReadFailure` whose `waited` is zero. Its `Display` names the
    /// database and the underlying cause, and claims no wait, budget or
    /// contention for a read that never retried.
    #[test]
    fn freshness_read_retry_does_not_retry_a_terminal_error() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let mut reads = 0;
        let mut slept = false;
        let err = freshness_read_retry::<()>(
            database,
            || {
                reads += 1;
                Err(anyhow::Error::msg(
                    "Permission denied (os error 13) reading db.lbug",
                ))
            },
            |_| slept = true,
        )
        .unwrap_err();
        assert_eq!(reads, 1, "a terminal error is read once");
        assert!(!slept, "a terminal error never sleeps");
        let failure = err
            .downcast::<FreshnessReadFailure>()
            .expect("the error is a FreshnessReadFailure");
        assert_eq!(failure.waited, Duration::ZERO);
        assert_eq!(failure.budget, FRESHNESS_READ_BUDGET);
        let rendered = failure.to_string();
        assert!(
            rendered.contains("/repo/apg/.trans/db.lbug"),
            "Display names the database path: {rendered}"
        );
        assert!(
            rendered.contains("Permission denied (os error 13) reading db.lbug"),
            "Display names the underlying cause: {rendered}"
        );
        for claim in [
            "waited",
            "budget",
            "contention",
            "another process",
            "retry once the other process",
        ] {
            assert!(
                !rendered.contains(claim),
                "a terminal read makes no `{claim}` claim: {rendered}"
            );
        }
    }

    /// An always-transient reader stops at the budget with `waited == budget`,
    /// the path it was given, the last read error, and the exact read/sleep
    /// counts the constants imply; `Display` names the path and the budget.
    #[test]
    fn freshness_read_retry_exhausts_at_the_budget() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let steps = (FRESHNESS_READ_BUDGET.as_millis() / FRESHNESS_READ_STEP.as_millis()) as usize;
        let mut reads = 0;
        let mut sleeps = 0usize;
        let err = freshness_read_retry::<()>(
            database,
            || {
                reads += 1;
                Err(anyhow::Error::msg("database is locked"))
            },
            |_| sleeps += 1,
        )
        .unwrap_err();
        let failure = err
            .downcast::<FreshnessReadFailure>()
            .expect("the error is a FreshnessReadFailure");
        assert_eq!(failure.budget, FRESHNESS_READ_BUDGET);
        assert_eq!(failure.waited, FRESHNESS_READ_BUDGET);
        assert_eq!(failure.database, database.to_path_buf());
        assert!(
            format!("{:#}", failure.source).contains("database is locked"),
            "the source carries the last read error"
        );
        assert_eq!(
            reads,
            steps + 1,
            "one final read discovers the exhausted budget"
        );
        assert_eq!(sleeps, steps, "one sleep per retry step the budget allows");
        let rendered = failure.to_string();
        assert!(
            rendered.contains("/repo/apg/.trans/db.lbug"),
            "Display names the database path: {rendered}"
        );
        assert!(
            rendered.contains("waited 500ms of a 500ms budget"),
            "Display names the waited/budget pair: {rendered}"
        );
        assert!(
            rendered.contains("contention"),
            "a retried read keeps the contention phrasing: {rendered}"
        );
        assert!(
            rendered.contains("database is locked"),
            "Display names the underlying cause: {rendered}"
        );
    }

    /// A transient failure followed by a terminal one stops on the terminal
    /// after exactly one step of wait.
    #[test]
    fn freshness_read_retry_stops_on_terminal_after_transient() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let mut reads = 0;
        let mut sleeps: Vec<Duration> = Vec::new();
        let err = freshness_read_retry::<()>(
            database,
            || {
                reads += 1;
                if reads == 1 {
                    Err(anyhow::Error::msg("Could not set lock on file db.lbug"))
                } else {
                    Err(anyhow::Error::msg("no such table: Foo"))
                }
            },
            |d| sleeps.push(d),
        )
        .unwrap_err();
        assert_eq!(reads, 2);
        assert_eq!(sleeps, vec![FRESHNESS_READ_STEP]);
        let failure = err
            .downcast::<FreshnessReadFailure>()
            .expect("the error is a FreshnessReadFailure");
        assert_eq!(failure.waited, FRESHNESS_READ_STEP);
    }

    /// A read error whose chain carries the session's `LockOrderRefusal` returns
    /// that distinguished refusal after one read, with no sleep and never
    /// wrapped in `FreshnessReadFailure` — whether bare or wrapped in context.
    #[test]
    fn freshness_read_retry_returns_lock_order_refusal_directly() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let refusal = crate::session::LockOrderRefusal::new(Path::new("/repo/apg"));
        for wrapped in [false, true] {
            let mut reads = 0;
            let mut slept = false;
            let err = freshness_read_retry::<()>(
                database,
                || {
                    reads += 1;
                    let err = anyhow::Error::new(refusal.clone());
                    Err(if wrapped {
                        err.context("reading db.lbug")
                    } else {
                        err
                    })
                },
                |_| slept = true,
            )
            .unwrap_err();
            assert_eq!(reads, 1, "a lock-order refusal is read once");
            assert!(!slept, "a lock-order refusal never sleeps");
            assert!(
                err.downcast_ref::<FreshnessReadFailure>().is_none(),
                "the refusal is not wrapped in FreshnessReadFailure: {err:#}"
            );
            assert_eq!(
                err.downcast::<crate::session::LockOrderRefusal>()
                    .expect("the error is the distinguished LockOrderRefusal"),
                refusal
            );
        }
    }

    /// The schema/authored probe outcomes fold into verdicts, except that a
    /// probe which cannot read the database is one named read failure — never a
    /// differing-input label — and a lock-order refusal propagates as the
    /// distinguished `LockOrderRefusal` (even alongside an incompatible
    /// schema). Pure: the probe outcomes are constructed values.
    #[test]
    fn seed_freshness_inputs_separates_unreadable_from_mismatch() {
        use crate::artifacts::probe::SeedFallback;

        let database = Path::new("/repo/apg/.trans/db.lbug");
        let unreadable = || SeedFallback::Unreadable("db.lbug is locked".into());
        let incompatible = || SeedFallback::IncompatibleSchema("missing table Foo".into());
        let refusal = || crate::session::LockOrderRefusal::new(database);
        let lock_order = || SeedFallback::LockOrder(refusal());

        // Either probe unable to read is the named failure, not a verdict.
        for (schema, authored) in [(Err(unreadable()), Ok(true)), (Ok(()), Err(unreadable()))] {
            let failure = seed_freshness_inputs(database, schema, authored)
                .expect_err("an unreadable database is contention, never a verdict")
                .downcast::<FreshnessReadFailure>()
                .expect("the error is a FreshnessReadFailure");
            assert_eq!(failure.database, database.to_path_buf());
            assert_eq!(failure.waited, Duration::ZERO);
            assert_eq!(failure.budget, Duration::ZERO);
            assert!(
                format!("{:#}", failure.source).contains("db.lbug is locked"),
                "the failure names the read cause: {:#}",
                failure.source
            );
        }

        // A readable, shape-different database is exactly the schema verdict.
        assert_eq!(
            seed_freshness_inputs(database, Err(incompatible()), Ok(true)).unwrap(),
            vec!["schema"]
        );
        // A readable authored-digest divergence is exactly that verdict.
        assert_eq!(
            seed_freshness_inputs(database, Ok(()), Ok(false)).unwrap(),
            vec!["authored digest"]
        );
        // Both agree: no differing input.
        assert!(
            seed_freshness_inputs(database, Ok(()), Ok(true))
                .unwrap()
                .is_empty()
        );
        // A schema-broken but openable database keeps `"schema"`: its authored
        // read failure is the digest verdict, never contention.
        assert_eq!(
            seed_freshness_inputs(database, Err(incompatible()), Err(unreadable())).unwrap(),
            vec!["schema", "authored digest"]
        );

        // Either probe refused on lock order returns the distinguished refusal
        // directly — never a verdict and never a FreshnessReadFailure, even
        // alongside an incompatible schema.
        for (schema, authored) in [
            (Err(lock_order()), Ok(true)),
            (Ok(()), Err(lock_order())),
            (Err(incompatible()), Err(lock_order())),
            (Err(lock_order()), Err(incompatible())),
        ] {
            let err = seed_freshness_inputs(database, schema, authored)
                .expect_err("a lock-order refusal is not a verdict");
            assert!(
                err.downcast_ref::<FreshnessReadFailure>().is_none(),
                "the refusal is not wrapped in FreshnessReadFailure: {err:#}"
            );
            assert_eq!(
                err.downcast::<crate::session::LockOrderRefusal>()
                    .expect("the error is the distinguished LockOrderRefusal"),
                refusal()
            );
        }
    }

    /// The gather's tree-side authored-digest probe: an error whose chain
    /// carries the session's `LockOrderRefusal` propagates as the distinguished
    /// refusal (bare and wrapped in context) — never folded to `false`, never
    /// an `"authored digest"` difference, never wrapped in
    /// `FreshnessReadFailure` — while any other tree-probe error still folds to
    /// `false` and yields the `"authored digest"` and `"authored ingest"`
    /// differences. Pure: every probe is a fake, including the
    /// database-presence probe.
    #[test]
    fn freshness_facts_propagates_tree_authored_digest_lock_order_refusal() {
        use crate::session::LockOrderRefusal;

        let apg_root = Path::new("/repo/apg");
        let refusal = LockOrderRefusal::new(apg_root);
        let state = GitState {
            sha: Some("0123456789abcdef".to_string()),
            clean: true,
            content_key: Some("content-key".to_string()),
        };
        let recorded = RecordedScan {
            sha: "0123456789abcdef".to_string(),
            clean: true,
            content_key: Some("content-key".to_string()),
        };
        for wrapped in [false, true] {
            let err = freshness_facts_with_probes(
                apg_root,
                &state,
                || Ok(true),
                || Ok(Some(recorded.clone())),
                || Ok(false),
                || Ok(()),
                || Ok("db-authored-digest".to_string()),
                || {
                    let err = anyhow::Error::new(refusal.clone());
                    Err(if wrapped {
                        err.context("reading the tree authored digest")
                    } else {
                        err
                    })
                },
            )
            .expect_err("a tree-probe lock-order refusal propagates");
            assert!(
                err.downcast_ref::<FreshnessReadFailure>().is_none(),
                "the refusal is not wrapped in FreshnessReadFailure: {err:#}"
            );
            assert_eq!(
                err.downcast::<LockOrderRefusal>()
                    .expect("the error is the distinguished LockOrderRefusal"),
                refusal
            );
        }

        // A non-refusal tree-probe error folds to `false` and yields the
        // `"authored digest"` difference beside the pushed `"authored ingest"`
        // label when the DB-side digest read succeeded.
        let (present, rec, differing) = freshness_facts_with_probes(
            apg_root,
            &state,
            || Ok(true),
            || Ok(Some(recorded.clone())),
            || Ok(false),
            || Ok(()),
            || Ok("db-authored-digest".to_string()),
            || Err(anyhow::Error::msg("tree read failed")),
        )
        .expect("a non-refusal tree-probe error folds to a verdict");
        assert!(present);
        assert_eq!(rec, Some(recorded));
        assert_eq!(
            differing,
            vec!["authored digest", "authored ingest"],
            "a non-refusal tree-probe error folds to the authored-digest difference and the authored-ingest label"
        );
    }

    /// The Contended render separates a **terminal** first read from a
    /// **retried** one. The terminal shape names the database and the
    /// underlying cause and claims no contention — no label, no waited/budget
    /// pair it never spent; the retried shape keeps the `CONTENDED` wording and
    /// the pair it did spend. Pure: the snapshot's fields are constructed
    /// directly, no probe and no database.
    #[test]
    fn contended_staleness_line_names_the_cause_and_splits_terminal_from_retried() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let cause = "Could not set lock on file db.lbug";

        let terminal = contended_staleness_line(database, Duration::ZERO, Duration::ZERO, cause);
        assert_eq!(
            terminal,
            format!("database `{}` is unreadable: {cause}", database.display()),
            "a terminal first read names the database and the cause"
        );
        for forbidden in ["CONTENDED", "waited", "budget"] {
            assert!(
                !terminal.contains(forbidden),
                "a terminal first read must not claim `{forbidden}`: {terminal}"
            );
        }

        let waited = Duration::from_millis(250);
        let budget = Duration::from_secs(1);
        let retried = contended_staleness_line(database, waited, budget, cause);
        assert_eq!(
            retried,
            format!(
                "CONTENDED (database `{}` unreadable; waited {waited:?} of a {budget:?} budget)",
                database.display()
            ),
            "a retried read keeps the contention wording and the pair it spent"
        );
    }

    /// `staleness_line_from_snapshot` keys the three Contended shapes on the
    /// explicit `presence_probe_failure` discriminator, not on zero
    /// waited/budget: the presence-probe failure keeps its `CONTENDED
    /// (database … unreadable: <cause>)` shape, a terminal zero-wait data
    /// read — including a zero-budget probe failure or a `LockOrderRefusal`
    /// through the infallible wrapper — renders `database … is unreadable:
    /// <cause>` with no verdict label, and a retried read keeps its spent
    /// waited/budget pair. The zero-budget refusal case pins the `is unreadable:
    /// lock-order refusal` substring `scan --force`'s pre-force line relies on.
    /// Pure: constructed snapshots, no probe and no database.
    #[test]
    fn staleness_line_from_snapshot_keys_the_presence_shape_on_the_discriminator() {
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let sha = "2222222222222222222222222222222222222222";
        let current = GitState {
            sha: Some(sha.into()),
            clean: true,
            content_key: Some("0123456789abcdef".into()),
        };
        let prefix = format!("Git state: recorded -@- vs current {sha}@true → ");

        // Presence-probe failure: the no-retry probe keeps its CONTENDED shape.
        let presence = staleness_line_from_snapshot(FreshnessSnapshot::Contended {
            current: current.clone(),
            database: database.to_path_buf(),
            waited: Duration::ZERO,
            budget: Duration::ZERO,
            presence_probe_failure: true,
            cause: "Permission denied".into(),
        });
        assert_eq!(
            presence,
            format!(
                "{prefix}CONTENDED (database `{}` unreadable: Permission denied)",
                database.display()
            )
        );

        // Terminal data read (zero waited, nonzero budget): no verdict label.
        let terminal = staleness_line_from_snapshot(FreshnessSnapshot::Contended {
            current: current.clone(),
            database: database.to_path_buf(),
            waited: Duration::ZERO,
            budget: Duration::from_millis(500),
            presence_probe_failure: false,
            cause: "not a database".into(),
        });
        assert_eq!(
            terminal,
            format!(
                "{prefix}database `{}` is unreadable: not a database",
                database.display()
            )
        );

        // A LockOrderRefusal through the infallible wrapper: zero waited and
        // zero budget, yet not a presence failure — the `is unreadable:
        // lock-order refusal` shape the forced-scan e2e assertion expects.
        let cause = format!(
            "{:#}",
            anyhow::Error::new(crate::session::LockOrderRefusal::new(Path::new(
                "/repo/apg"
            )))
        );
        let refused = staleness_line_from_snapshot(FreshnessSnapshot::Contended {
            current: current.clone(),
            database: database.to_path_buf(),
            waited: Duration::ZERO,
            budget: Duration::ZERO,
            presence_probe_failure: false,
            cause: cause.clone(),
        });
        assert_eq!(
            refused,
            format!(
                "{prefix}database `{}` is unreadable: {cause}",
                database.display()
            )
        );
        assert!(
            refused.contains("is unreadable: lock-order refusal"),
            "the forced-scan assertion's substring must be produced: {refused}"
        );

        // Retried contention keeps the spent pair and the CONTENDED label.
        let waited = Duration::from_millis(250);
        let budget = Duration::from_secs(1);
        let retried = staleness_line_from_snapshot(FreshnessSnapshot::Contended {
            current,
            database: database.to_path_buf(),
            waited,
            budget,
            presence_probe_failure: false,
            cause: "Could not set lock on file db.lbug".into(),
        });
        assert_eq!(
            retried,
            format!(
                "{prefix}CONTENDED (database `{}` unreadable; waited {waited:?} of a {budget:?} budget)",
                database.display()
            )
        );
    }

    /// `contended_snapshot` carries the presence-probe discriminator from the
    /// typed `FreshnessReadFailure` into the snapshot: a presence-marked
    /// failure keeps it, while a zero-budget data probe failure and a
    /// non-typed `LockOrderRefusal` through the infallible wrapper are both
    /// non-presence. The rendered lines restore the old shapes: `CONTENDED
    /// (database … unreadable: <cause>)` for the presence probe, and
    /// `database … is unreadable: <cause>` (no verdict label) for the other
    /// two. Pure: constructed failures, no probe and no database.
    #[test]
    fn contended_snapshot_carries_the_presence_probe_discriminator() {
        let apg_root = Path::new("/repo/apg");
        let database = apg_root.join(".trans/db.lbug");
        let current = GitState {
            sha: Some("0123456789abcdef".into()),
            clean: true,
            content_key: Some("content-key".into()),
        };
        let rendered = |snapshot: FreshnessSnapshot| {
            let presence = match &snapshot {
                FreshnessSnapshot::Contended {
                    presence_probe_failure,
                    ..
                } => *presence_probe_failure,
                other => panic!("expected Contended, got {other:?}"),
            };
            (presence, staleness_line_from_snapshot(snapshot))
        };

        let (presence, line) = rendered(crate::git::state::contended_snapshot(
            current.clone(),
            database.clone(),
            anyhow::Error::new(FreshnessReadFailure {
                database: database.clone(),
                waited: Duration::ZERO,
                budget: Duration::ZERO,
                presence_probe_failure: true,
                source: anyhow::Error::msg("Permission denied"),
            }),
        ));
        assert!(presence, "a presence-probe failure keeps its discriminator");
        assert!(
            line.contains("CONTENDED (database ") && line.contains("unreadable: Permission denied"),
            "{line}"
        );

        // A zero-budget data probe failure (seed_freshness_inputs' shape) is
        // not the presence probe.
        let (presence, line) = rendered(crate::git::state::contended_snapshot(
            current.clone(),
            database.clone(),
            anyhow::Error::new(FreshnessReadFailure {
                database: database.clone(),
                waited: Duration::ZERO,
                budget: Duration::ZERO,
                presence_probe_failure: false,
                source: anyhow::Error::msg("db.lbug is locked"),
            }),
        ));
        assert!(
            !presence,
            "a zero-budget data probe failure is not presence"
        );
        assert_eq!(
            line,
            format!(
                "Git state: recorded -@- vs current 0123456789abcdef@true → database `{}` is unreadable: db.lbug is locked",
                database.display()
            )
        );

        let (presence, line) = rendered(crate::git::state::contended_snapshot(
            current,
            database.clone(),
            anyhow::Error::new(crate::session::LockOrderRefusal::new(apg_root)),
        ));
        assert!(!presence, "a lock-order refusal is not a presence failure");
        assert!(
            line.contains("is unreadable: lock-order refusal"),
            "the forced-scan assertion's substring must be produced: {line}"
        );
        assert!(
            !line.contains("CONTENDED"),
            "a lock-order refusal keeps the unlabeled terminal shape: {line}"
        );
    }

    /// `StatusCollection::is_clean` is exactly "no status entry": an empty
    /// collection is clean, one entry of any shape is not, and the index
    /// entries (which never fold into the content key) never dirty it. Pure:
    /// constructed values handed to the seam, no repository.
    #[test]
    fn status_collection_is_clean_only_when_it_holds_no_entry() {
        let empty = StatusCollection::default();
        assert!(empty.is_clean());
        assert_eq!(
            empty.fold("head"),
            fold_status_entries("head", &[]),
            "an empty collection folds to the standalone head-only key"
        );

        let one = StatusCollection {
            entries: vec![StatusEntry {
                path: "src/lib.rs".into(),
                bits: 0,
                index_oid: None,
                content: None,
            }],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert!(!one.is_clean(), "one entry is a change");
        assert!(!one.fold("head").0);

        let index_only = StatusCollection {
            entries: Vec::new(),
            index: vec![IndexEntry {
                path: "src/lib.rs".into(),
                mode: 0o100644,
                oid: "0123abcd".into(),
                flags: 0,
            }],
            renames: Vec::new(),
        };
        assert!(
            index_only.is_clean(),
            "index entries alone are a clean status collection"
        );
    }

    /// The collection's fold is the standalone primitive over its entries: for
    /// a fixed non-backlog entry set it returns the same `(clean, key)` tuple,
    /// bit-identical key included.
    #[test]
    fn status_collection_fold_matches_fold_status_entries() {
        let entries = vec![
            StatusEntry {
                path: "src/b.rs".into(),
                bits: 0x0000_0100,
                index_oid: Some("bbbb".into()),
                content: Some(b"b".to_vec()),
            },
            StatusEntry {
                path: "src/a.rs".into(),
                bits: 0x0000_0001,
                index_oid: None,
                content: Some(b"a".to_vec()),
            },
            StatusEntry {
                path: "src/c.rs".into(),
                bits: 0x0000_0080,
                index_oid: None,
                content: None,
            },
        ];
        let collection = StatusCollection {
            entries: entries.clone(),
            index: Vec::new(),
            renames: Vec::new(),
        };

        let (clean, key) = collection.fold("deadbeef");
        let (expected_clean, expected_key) = fold_status_entries("deadbeef", &entries);
        assert_eq!(clean, expected_clean);
        assert_eq!(key, expected_key, "bit-identical content key");
        assert!(!clean);
    }

    /// The backlog filter keeps `apg/backlog/**` out of the content key only:
    /// a backlog entry never moves the key, but it is still a real status entry
    /// so it keeps the raw collection unclean. Every other path keeps folding.
    #[test]
    fn status_collection_backlog_entries_are_excluded_from_the_key_not_clean() {
        let backlog = StatusEntry {
            path: "apg/backlog/item.md".into(),
            bits: 0x0000_0002,
            index_oid: None,
            content: Some(b"item".to_vec()),
        };
        let real = StatusEntry {
            path: "src/lib.rs".into(),
            bits: 0x0000_0100,
            index_oid: Some("0123abcd".into()),
            content: Some(b"one".to_vec()),
        };
        let head_only = fold_status_entries("tree", &[]).1;

        let collection = StatusCollection {
            entries: vec![backlog.clone()],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert!(
            !collection.is_clean(),
            "a backlog entry is still a real status entry"
        );
        assert_eq!(
            collection.fold("tree"),
            (false, head_only.clone()),
            "a backlog-only collection keeps clean false yet the head-only key"
        );

        let mixed = StatusCollection {
            entries: vec![backlog, real.clone()],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert_eq!(
            mixed.fold("tree").1,
            fold_status_entries("tree", std::slice::from_ref(&real)).1,
            "the backlog entry is dropped before the status fold"
        );

        // Only the exact `apg/backlog` root prefix is excluded, not a longer
        // sibling name.
        let sibling = StatusCollection {
            entries: vec![StatusEntry {
                path: "apg/backlogs/item.md".into(),
                ..real
            }],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert_ne!(
            sibling.fold("tree").1,
            head_only,
            "a non-backlog sibling prefix still folds"
        );
    }

    /// Rename old paths are inert parity data: adding `RenameOld` rows changes
    /// neither the clean verdict nor the content key.
    #[test]
    fn status_collection_renames_are_inert() {
        let entry = StatusEntry {
            path: "src/new.rs".into(),
            bits: 0x0000_0002,
            index_oid: None,
            content: Some(b"body".to_vec()),
        };
        let plain = StatusCollection {
            entries: vec![entry.clone()],
            index: Vec::new(),
            renames: Vec::new(),
        };
        let renamed = StatusCollection {
            entries: vec![entry],
            index: Vec::new(),
            renames: vec![RenameOld {
                path: "src/new.rs".into(),
                old: "src/old.rs".into(),
            }],
        };
        assert_eq!(plain.fold("tree"), renamed.fold("tree"));
        assert_eq!(plain.is_clean(), renamed.is_clean());

        let renames_only = StatusCollection {
            entries: Vec::new(),
            index: Vec::new(),
            renames: vec![RenameOld {
                path: "src/new.rs".into(),
                old: "src/old.rs".into(),
            }],
        };
        assert!(renames_only.is_clean());
        assert_eq!(renames_only.fold("tree"), fold_status_entries("tree", &[]));
    }

    /// Entry order is irrelevant: the fold sorts by `(path, bits)`, so the
    /// same entries supplied reversed produce the same `(clean, key)`.
    #[test]
    fn status_collection_fold_is_order_independent() {
        let entries = vec![
            StatusEntry {
                path: "src/a.rs".into(),
                bits: 0x0000_0001,
                index_oid: None,
                content: Some(b"a".to_vec()),
            },
            StatusEntry {
                path: "src/b.rs".into(),
                bits: 0x0000_0100,
                index_oid: Some("bbbb".into()),
                content: None,
            },
            StatusEntry {
                path: "src/c.rs".into(),
                bits: 0x0000_0080,
                index_oid: None,
                content: None,
            },
        ];
        let forward = StatusCollection {
            entries: entries.clone(),
            index: Vec::new(),
            renames: Vec::new(),
        };
        let mut reversed_entries = entries;
        reversed_entries.reverse();
        let reversed = StatusCollection {
            entries: reversed_entries,
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert_eq!(forward.fold("deadbeef"), reversed.fold("deadbeef"));
    }

    /// The collection fold agrees with the pinned digest: the same fixed entry
    /// set and HEAD produce the pinned key, and an empty collection folds to
    /// the pinned head-only key.
    #[test]
    fn status_collection_fold_matches_the_pinned_digest() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let entries = vec![
            StatusEntry {
                path: "a.txt".into(),
                bits: 0x0000_0001,
                index_oid: Some("1111111111111111111111111111111111111111".into()),
                content: Some(b"alpha".to_vec()),
            },
            StatusEntry {
                path: "b.txt".into(),
                bits: 0x0000_0100,
                index_oid: Some("2222222222222222222222222222222222222222".into()),
                content: None,
            },
            StatusEntry {
                path: "c.txt".into(),
                bits: 0x0000_0020,
                index_oid: None,
                content: Some(b"gamma".to_vec()),
            },
            StatusEntry {
                path: "d.txt".into(),
                bits: 0x0000_8000,
                index_oid: None,
                content: None,
            },
        ];
        let collection = StatusCollection {
            entries,
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert_eq!(
            collection.fold(head),
            (false, "88227b9c35351ba6".to_string()),
            "the collection fold reproduces the pinned non-empty digest"
        );
        assert_eq!(
            StatusCollection::default().fold(head),
            (true, "1b6e0c21d8c6042d".to_string()),
            "an empty collection reproduces the pinned head-only digest"
        );
    }

    /// The change-set log store shares the backlog filter: an `apg/logs/**`
    /// entry never moves the content key, but it is still a real status entry
    /// so it keeps the raw collection unclean. Every other path keeps folding,
    /// and an `apg/logs-old` sibling is not under the excluded prefix.
    #[test]
    fn status_collection_log_entries_are_excluded_from_the_key_not_clean() {
        let log = StatusEntry {
            path: "apg/logs/run.jsonl".into(),
            bits: 0x0000_0002,
            index_oid: None,
            content: Some(b"line".to_vec()),
        };
        let real = StatusEntry {
            path: "src/lib.rs".into(),
            bits: 0x0000_0100,
            index_oid: Some("0123abcd".into()),
            content: Some(b"one".to_vec()),
        };
        let head_only = fold_status_entries("tree", &[]).1;

        let log_only = StatusCollection {
            entries: vec![log.clone()],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert!(
            !log_only.is_clean(),
            "a log entry is still a real status entry"
        );
        assert_eq!(
            log_only.fold("tree"),
            (false, head_only.clone()),
            "a log-only collection keeps clean false yet the head-only key"
        );

        let mixed = StatusCollection {
            entries: vec![log, real.clone()],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert_eq!(
            mixed.fold("tree").1,
            fold_status_entries("tree", std::slice::from_ref(&real)).1,
            "the log entry is dropped before the status fold"
        );

        // Only the exact `apg/logs` root prefix is excluded, not a longer
        // sibling name.
        let sibling = StatusCollection {
            entries: vec![StatusEntry {
                path: "apg/logs-old/run.jsonl".into(),
                ..real
            }],
            index: Vec::new(),
            renames: Vec::new(),
        };
        assert_ne!(
            sibling.fold("tree").1,
            head_only,
            "an `apg/logs-old` sibling still folds"
        );
    }

    /// `refusal_message_from_snapshot` renders both refusal kinds from one
    /// constructed snapshot and refuses nothing for Fresh / N/A. Stale is the
    /// exact stable stale shape with recorded/current state, the differing
    /// labels joined by `, ` and the scan remedy; Contended is the
    /// unreadable-database message in its retried and terminal forms. Pure:
    /// constructed states and snapshots, no probe and no database.
    #[test]
    fn refusal_message_from_snapshot_renders_stale_contended_and_none() {
        let current = GitState {
            sha: Some("2222222222222222222222222222222222222222".into()),
            clean: false,
            content_key: Some("fedcba9876543210".into()),
        };
        let recorded = RecordedScan {
            sha: "1111111111111111111111111111111111111111".into(),
            clean: true,
            content_key: Some("0123456789abcdef".into()),
        };

        // Stale, recorded row present: exact stable shape, labels joined in
        // order.
        assert_eq!(
            refusal_message_from_snapshot(FreshnessSnapshot::Stale {
                current: current.clone(),
                recorded: Some(recorded.clone()),
                differing: vec!["content key", "schema"],
            }),
            Some(
                "graph is stale (recorded 1111111111111111111111111111111111111111@true, current 2222222222222222222222222222222222222222@false; differing: content key, schema) — run `apg scan` before mutating"
                    .to_string()
            )
        );

        // Stale with no recorded row renders `-@-` for recorded.
        assert_eq!(
            refusal_message_from_snapshot(FreshnessSnapshot::Stale {
                current: current.clone(),
                recorded: None,
                differing: vec!["recorded scan"],
            }),
            Some(
                "graph is stale (recorded -@-, current 2222222222222222222222222222222222222222@false; differing: recorded scan) — run `apg scan` before mutating"
                    .to_string()
            )
        );

        let database = Path::new("/repo/apg/.trans/db.lbug");
        let cause = "Could not set lock on file db.lbug";

        // Contended after a bounded transient retry: names the database and
        // the waited/budget pair, and never claims the graph is stale.
        let waited = Duration::from_millis(250);
        let budget = Duration::from_secs(1);
        let retried = refusal_message_from_snapshot(FreshnessSnapshot::Contended {
            current: current.clone(),
            database: database.to_path_buf(),
            waited,
            budget,
            presence_probe_failure: false,
            cause: cause.into(),
        })
        .expect("a retried contended snapshot refuses");
        assert_eq!(
            retried,
            format!(
                "database `{}` is unreadable — waited {waited:?} of a {budget:?} budget for the contention to clear; retry once the other process finishes (a stale-graph scan is not the fix)",
                database.display()
            )
        );
        for forbidden in ["graph is stale", "apg scan"] {
            assert!(
                !retried.contains(forbidden),
                "a retried read must not claim `{forbidden}`: {retried}"
            );
        }

        // Contended terminal first read: names the database and the cause and
        // makes no contention claim.
        let terminal = refusal_message_from_snapshot(FreshnessSnapshot::Contended {
            current: current.clone(),
            database: database.to_path_buf(),
            waited: Duration::ZERO,
            budget: Duration::ZERO,
            presence_probe_failure: false,
            cause: cause.into(),
        })
        .expect("a terminal contended snapshot refuses");
        assert_eq!(
            terminal,
            format!("database `{}` is unreadable: {cause}", database.display())
        );
        for forbidden in ["graph is stale", "waited", "budget", "apg scan"] {
            assert!(
                !terminal.contains(forbidden),
                "a terminal read must not claim `{forbidden}`: {terminal}"
            );
        }

        // Fresh and N/A refuse nothing.
        assert_eq!(
            refusal_message_from_snapshot(FreshnessSnapshot::Fresh {
                current: current.clone(),
                recorded: Some(recorded),
            }),
            None
        );
        assert_eq!(
            refusal_message_from_snapshot(FreshnessSnapshot::NotApplicable {
                current: current.clone(),
                recorded: None,
                differing: vec!["database"],
            }),
            None
        );
    }
}

// ---- The probe-driven freshness label matrix (int tier) ---------------------

const MATRIX_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const MATRIX_OTHER_SHA: &str = "1111111111111111111111111111111111111111";
const MATRIX_KEY: &str = "0123456789abcdef";
const MATRIX_OTHER_KEY: &str = "fedcba9876543210";
const MATRIX_DIGEST: &str = "authored-digest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FreshnessLabelVerdict {
    Fresh,
    Stale,
    NotApplicable,
}

/// One row of the in-memory freshness label matrix: the probe outcomes the
/// pure `freshness_facts_with_probes` gather sees, plus the differing-label set
/// and verdict it must produce. Every field is a constructed value, so a row
/// costs no filesystem, database or repository read.
struct FreshnessLabelCase {
    name: &'static str,
    present: bool,
    sha: Option<&'static str>,
    clean: bool,
    content_key: Option<&'static str>,
    /// `(sha, clean, content_key)` of the recorded `Scan` row, when read.
    recorded: Option<(&'static str, bool, Option<&'static str>)>,
    pending: bool,
    schema_broken: bool,
    authored: &'static str,
    tree: Result<&'static str, &'static str>,
    verdict: FreshnessLabelVerdict,
    differing: &'static [&'static str],
}

/// Run one matrix row through the pure probe gather and fold it through the
/// pure classifier: pins the database-present flag, the recorded row carried,
/// the differing-label set and the resulting `FreshnessSnapshot` verdict.
fn check_freshness_label_case(case: &FreshnessLabelCase) {
    use crate::artifacts::probe::SeedFallback;

    let state = GitState {
        sha: case.sha.map(str::to_string),
        clean: case.clean,
        content_key: case.content_key.map(str::to_string),
    };
    let recorded = case.recorded.map(|(sha, clean, key)| RecordedScan {
        sha: sha.to_string(),
        clean,
        content_key: key.map(str::to_string),
    });
    let (present, got_recorded, differing) = freshness_facts_with_probes(
        std::path::Path::new("/repo/apg"),
        &state,
        || Ok(case.present),
        || Ok(recorded.clone()),
        || Ok(case.pending),
        || {
            if case.schema_broken {
                Err(SeedFallback::IncompatibleSchema("missing table Foo".into()))
            } else {
                Ok(())
            }
        },
        || Ok(case.authored.to_string()),
        || match case.tree {
            Ok(digest) => Ok(digest.to_string()),
            Err(msg) => Err(anyhow::Error::msg(msg)),
        },
    )
    .unwrap_or_else(|err| {
        panic!(
            "{}: the probes must yield a verdict, not a read failure: {err:#}",
            case.name
        )
    });

    let want_recorded = if case.present && case.sha.is_some() {
        recorded.clone()
    } else {
        None
    };
    assert_eq!(present, case.present, "{}: database present", case.name);
    assert_eq!(got_recorded, want_recorded, "{}: recorded scan", case.name);
    assert_eq!(
        differing, case.differing,
        "{}: differing-label set",
        case.name
    );
    match case.verdict {
        FreshnessLabelVerdict::Fresh => assert!(
            differing.is_empty(),
            "{}: a fresh verdict names no differing input",
            case.name
        ),
        FreshnessLabelVerdict::Stale => assert!(
            !differing.is_empty(),
            "{}: a stale verdict always names at least one differing input",
            case.name
        ),
        FreshnessLabelVerdict::NotApplicable => {}
    }

    let snapshot = classify_freshness(
        state.clone(),
        got_recorded.clone(),
        present,
        differing.clone(),
    );
    match (case.verdict, &snapshot) {
        (FreshnessLabelVerdict::Fresh, FreshnessSnapshot::Fresh { current, recorded }) => {
            assert_eq!(
                current, &state,
                "{}: Fresh carries the captured state",
                case.name
            );
            assert_eq!(
                recorded, &got_recorded,
                "{}: Fresh carries the recorded scan",
                case.name
            );
        }
        (
            FreshnessLabelVerdict::Stale,
            FreshnessSnapshot::Stale {
                current,
                recorded,
                differing: stale,
            },
        ) => {
            assert_eq!(
                current, &state,
                "{}: Stale carries the captured state",
                case.name
            );
            assert_eq!(
                recorded, &got_recorded,
                "{}: Stale carries the recorded scan",
                case.name
            );
            assert_eq!(
                stale, &differing,
                "{}: Stale names the gathered labels",
                case.name
            );
        }
        (
            FreshnessLabelVerdict::NotApplicable,
            FreshnessSnapshot::NotApplicable {
                current,
                recorded,
                differing: not_applicable,
            },
        ) => {
            assert_eq!(
                current, &state,
                "{}: NotApplicable carries the captured state",
                case.name
            );
            assert_eq!(
                recorded, &got_recorded,
                "{}: NotApplicable carries the recorded scan",
                case.name
            );
            assert_eq!(
                not_applicable, &differing,
                "{}: NotApplicable names the precondition label",
                case.name
            );
        }
        (want, other) => panic!("{}: expected {want:?}, got {other:?}", case.name),
    }
}

/// Run the pure probe freshness snapshot with the given presence, recorded-scan
/// and schema probes and otherwise agreeing in-memory probes, so the
/// contention-classification tests drive `freshness_snapshot_with_probes` over
/// caller-supplied probes alone (no filesystem, database, git or clock read).
fn probed_freshness_snapshot(
    current: GitState,
    presence: impl FnMut() -> Result<bool, FreshnessReadFailure>,
    recorded_scan: impl FnMut() -> anyhow::Result<Option<RecordedScan>>,
    schema: impl FnMut() -> Result<(), crate::artifacts::probe::SeedFallback>,
) -> FreshnessSnapshot {
    freshness_snapshot_with_probes(
        std::path::Path::new("/repo/apg"),
        current,
        presence,
        recorded_scan,
        || Ok(false),
        schema,
        || Ok(MATRIX_DIGEST.to_string()),
        || Ok(MATRIX_DIGEST.to_string()),
    )
}

/// One row of the merged freshness render table: one `FreshnessSnapshot` and
/// the exact staleness line and refusal message both pure renderers must
/// produce from it.
struct FreshnessRenderCase {
    name: &'static str,
    snapshot: FreshnessSnapshot,
    line: String,
    refusal: Option<String>,
}

// ---- The freshness-gate refusal table (int tier) ----------------------------

/// One row of the freshness-gate refusal table: the `FreshnessSnapshot` built
/// by the probe seam and the exact refusal line `freshness_gate_refusal` must
/// return at each gate site for `project` (`None` when that gate proceeds).
struct GateRefusalCase {
    name: &'static str,
    snapshot: FreshnessSnapshot,
    project: &'static str,
    project_start: Option<String>,
    plan_verify: Option<String>,
}

/// Build the freshness-gate refusal rows, every snapshot constructed by the
/// shared digest-aware probe gather (`freshness_facts_with_probes` folded by
/// `classify_freshness`) from in-memory probes — no filesystem, database, git
/// or clock read.
fn gate_refusal_cases() -> Vec<GateRefusalCase> {
    /// Run the digest-aware probe gather over in-memory probes and fold it into
    /// a snapshot (`classify_freshness`, contention through `contended_snapshot`)
    /// — no filesystem, database, git or clock read.
    fn snapshot(
        current: GitState,
        presence: impl FnMut() -> Result<bool, FreshnessReadFailure>,
        recorded_scan: impl FnMut() -> anyhow::Result<Option<RecordedScan>>,
        tree_authored_digest: impl FnMut() -> anyhow::Result<String>,
    ) -> FreshnessSnapshot {
        let apg_root = std::path::Path::new("/repo/apg");
        match freshness_facts_with_probes(
            apg_root,
            &current,
            presence,
            recorded_scan,
            || Ok(false),
            || Ok(()),
            || Ok(MATRIX_DIGEST.to_string()),
            tree_authored_digest,
        ) {
            Ok((database_present, recorded, differing)) => {
                classify_freshness(current, recorded, database_present, differing)
            }
            Err(err) => contended_snapshot(
                current,
                std::path::PathBuf::from("/repo/apg/.trans/db.lbug"),
                err,
            ),
        }
    }

    let project = "demo";
    let current = GitState {
        sha: Some(MATRIX_SHA.to_string()),
        clean: true,
        content_key: Some(MATRIX_KEY.to_string()),
    };
    let recorded = RecordedScan {
        sha: MATRIX_SHA.to_string(),
        clean: true,
        content_key: Some(MATRIX_KEY.to_string()),
    };
    let stale_recorded = RecordedScan {
        sha: MATRIX_SHA.to_string(),
        clean: true,
        content_key: Some(MATRIX_OTHER_KEY.to_string()),
    };
    let database = std::path::Path::new("/repo/apg/.trans/db.lbug");
    let database_text = database.display().to_string();
    let not_applicable_line = format!(
        "refused: the main checkout's scan is stale or missing — `apg project start` copies main's scan into the branch, so main must have a current scan. Fix: run `apg scan` in the main checkout, then re-run `apg project start {project}`."
    );

    let fresh = snapshot(
        current.clone(),
        || Ok(true),
        || Ok(Some(recorded.clone())),
        || Ok(MATRIX_DIGEST.to_string()),
    );
    assert!(
        matches!(&fresh, FreshnessSnapshot::Fresh { .. }),
        "the agreeing probes must yield Fresh"
    );

    let absent = snapshot(
        current.clone(),
        || Ok(false),
        || Ok(Some(recorded.clone())),
        || Ok(MATRIX_DIGEST.to_string()),
    );
    assert!(
        matches!(&absent, FreshnessSnapshot::NotApplicable { .. }),
        "an absent database must yield NotApplicable"
    );

    let unborn = snapshot(
        GitState {
            sha: None,
            clean: false,
            content_key: None,
        },
        || Ok(true),
        || Ok(Some(recorded.clone())),
        || Ok(MATRIX_DIGEST.to_string()),
    );
    assert!(
        matches!(&unborn, FreshnessSnapshot::NotApplicable { .. }),
        "an unborn checkout must yield NotApplicable"
    );

    let stale = snapshot(
        current.clone(),
        || Ok(true),
        || Ok(Some(stale_recorded.clone())),
        || Ok(MATRIX_DIGEST.to_string()),
    );
    assert!(
        matches!(&stale, FreshnessSnapshot::Stale { .. }),
        "a differing content key must yield Stale"
    );

    let stale_authored_ingest = snapshot(
        current.clone(),
        || Ok(true),
        || Ok(Some(recorded.clone())),
        || Err(anyhow::Error::msg("tree read failed")),
    );
    assert!(
        matches!(&stale_authored_ingest, FreshnessSnapshot::Stale { .. }),
        "a failing tree-authored probe must yield Stale"
    );

    let contended_terminal = snapshot(
        current.clone(),
        || Ok(true),
        || Err(anyhow::Error::msg("not a database")),
        || Ok(MATRIX_DIGEST.to_string()),
    );
    assert!(
        matches!(
            &contended_terminal,
            FreshnessSnapshot::Contended { waited, .. } if waited.is_zero()
        ),
        "a terminal read must yield zero-waited Contended"
    );

    let contended_retried = snapshot(
        current.clone(),
        || {
            Err(FreshnessReadFailure {
                database: database.to_path_buf(),
                waited: std::time::Duration::from_millis(250),
                budget: std::time::Duration::from_secs(1),
                presence_probe_failure: false,
                source: anyhow::Error::msg("Could not set lock on file db.lbug"),
            })
        },
        || Ok(Some(recorded.clone())),
        || Ok(MATRIX_DIGEST.to_string()),
    );
    assert!(
        matches!(
            &contended_retried,
            FreshnessSnapshot::Contended { waited, .. } if !waited.is_zero()
        ),
        "a retried presence failure must yield waited Contended"
    );

    vec![
        GateRefusalCase {
            name: "fresh snapshot proceeds on both sites",
            snapshot: fresh,
            project,
            project_start: None,
            plan_verify: None,
        },
        GateRefusalCase {
            name: "absent database is refused at project start and proceeds at plan verify",
            snapshot: absent,
            project,
            project_start: Some(not_applicable_line.clone()),
            plan_verify: None,
        },
        GateRefusalCase {
            name: "unborn checkout is refused at project start and proceeds at plan verify",
            snapshot: unborn,
            project,
            project_start: Some(not_applicable_line),
            plan_verify: None,
        },
        GateRefusalCase {
            name: "stale without authored ingest keeps the scan remedy on both sites",
            snapshot: stale,
            project,
            project_start: Some(format!(
                "refused: the main checkout's scan is stale or missing — `apg project start` copies main's scan into the branch, so main must have a current scan (differing: content key). Fix: run `apg scan` in the main checkout, then re-run `apg project start {project}`"
            )),
            plan_verify: Some(format!(
                "cannot verify `{project}`: the branch graph is stale (differing: content key) — run `apg scan` inside the project worktree first (a verdict is only meaningful against a fresh branch graph)"
            )),
        },
        GateRefusalCase {
            name: "stale with authored ingest omits the scan remedy on both sites",
            snapshot: stale_authored_ingest,
            project,
            project_start: Some(
                "refused: the main checkout's scan is stale or missing — `apg project start` copies main's scan into the branch, so main must have a current scan (differing: authored digest, authored ingest)"
                    .to_string(),
            ),
            plan_verify: Some(format!(
                "cannot verify `{project}`: the branch graph is stale (differing: authored digest, authored ingest)"
            )),
        },
        GateRefusalCase {
            name: "terminal contention names the cause without a wait claim",
            snapshot: contended_terminal,
            project,
            project_start: Some(format!(
                "refused: the main checkout's scan is not stale or missing — its database at `{database_text}` is unreadable: not a database"
            )),
            plan_verify: Some(format!(
                "cannot verify `{project}`: the branch database at `{database_text}` is unreadable: not a database"
            )),
        },
        GateRefusalCase {
            name: "retried contention carries the waited/budget refusal on both sites",
            snapshot: contended_retried,
            project,
            project_start: Some(format!(
                "refused: the main checkout's scan is not stale or missing — its database at `{database_text}` is unreadable because another process holds it (waited 250ms of a 1s budget for the contention to clear). Fix: retry `apg project start {project}` once that process finishes; a stale-graph `apg scan` is not the fix."
            )),
            plan_verify: Some(format!(
                "cannot verify `{project}`: the branch database at `{database_text}` is unreadable — waited 250ms of a 1s budget for the contention to clear; retry once the other process finishes (a stale-graph `apg scan` is not the fix)"
            )),
        },
    ]
}

// ---- The identity/membership/context decision table (int tier) --------------

const MAIN_ROOT: &str = "/main";
const MAIN_LAYOUT: &str = "/main/apg";
const MAIN_GITDIR: &str = "/main/.git";
const FOO_WORKTREE: &str = "/main/apg/.worktrees/foo";
const FOO_LAYOUT: &str = "/main/apg/.worktrees/foo/apg";
const FOO_GITDIR: &str = "/main/.git/worktrees/foo";
const BAR_WORKTREE: &str = "/main/apg/.worktrees/bar";
const BAR_LAYOUT: &str = "/main/apg/.worktrees/bar/apg";
const BAR_GITDIR: &str = "/main/.git/worktrees/bar";

/// Build a [`RepoIdentity`] through the pure `identity_decision` seam from
/// constructed topology inputs — no filesystem, git or process read.
fn decided_identity(
    layout: &str,
    checkout_root: &str,
    gitdir: &str,
    branch: Option<&str>,
    head_sha: Option<&str>,
    origin_default: Option<&str>,
    main_checkout_head: Option<&str>,
) -> anyhow::Result<RepoIdentity> {
    identity_decision(
        std::path::Path::new(layout),
        std::path::Path::new(checkout_root),
        std::path::Path::new(gitdir),
        branch.map(str::to_string),
        head_sha.map(str::to_string),
        origin_default.map(str::to_string),
        main_checkout_head.map(str::to_string),
    )
}

/// One row of the pure identity decision table: the topology inputs handed to
/// `identity_decision` and the `RepoIdentity` it must produce — or the layout
/// path the divergence refusal must name when the layout sits outside the
/// checkout.
struct IdentityDecisionCase {
    name: &'static str,
    layout: &'static str,
    checkout_root: &'static str,
    gitdir: &'static str,
    branch: Option<&'static str>,
    head_sha: Option<&'static str>,
    origin_default: Option<&'static str>,
    main_checkout_head: Option<&'static str>,
    /// `Ok((main_root, is_worktree, default_branch))` or `Err(divergent layout)`.
    want: Result<(&'static str, bool, Option<&'static str>), &'static str>,
}

/// Run one identity row through the pure `identity_decision` seam.
fn check_identity_decision_case(case: &IdentityDecisionCase) {
    let got = decided_identity(
        case.layout,
        case.checkout_root,
        case.gitdir,
        case.branch,
        case.head_sha,
        case.origin_default,
        case.main_checkout_head,
    );
    match (case.want, got) {
        (Ok((main_root, is_worktree, default_branch)), Ok(identity)) => {
            assert_eq!(
                identity.main_root,
                std::path::PathBuf::from(main_root),
                "{}: main_root",
                case.name
            );
            assert_eq!(
                identity.checkout_root,
                std::path::PathBuf::from(case.checkout_root),
                "{}: checkout_root",
                case.name
            );
            assert_eq!(
                identity.is_worktree, is_worktree,
                "{}: is_worktree",
                case.name
            );
            assert_eq!(
                identity.branch.as_deref(),
                case.branch,
                "{}: branch carried through",
                case.name
            );
            assert_eq!(
                identity.head_sha.as_deref(),
                case.head_sha,
                "{}: head_sha carried through",
                case.name
            );
            assert_eq!(
                identity.default_branch.as_deref(),
                default_branch,
                "{}: default_branch",
                case.name
            );
        }
        (Err(layout), Err(err)) => {
            let msg = format!("{err:#}");
            assert!(
                msg.contains("layout divergence"),
                "{}: divergence marker: {msg}",
                case.name
            );
            assert!(
                msg.contains(layout),
                "{}: the refusal names the divergent layout `{layout}`: {msg}",
                case.name
            );
            assert!(
                msg.contains(case.checkout_root),
                "{}: the refusal names the checkout: {msg}",
                case.name
            );
        }
        (Ok(_), Err(err)) => panic!("{}: expected an identity, got refusal: {err:#}", case.name),
        (Err(_), Ok(identity)) => panic!("{}: expected divergence, got {identity:?}", case.name),
    }
}

/// One row of the pure project-context decision table: the topology inputs
/// that build a [`RepoIdentity`] through `identity_decision`, the optional
/// named-project guard, and the optional bound registry row handed to
/// `project_context_decision`, beside the `membership_holds` verdict. A
/// refusal marker prefixed `!` must be absent from the message.
struct ContextDecisionCase {
    name: &'static str,
    layout: &'static str,
    checkout_root: &'static str,
    gitdir: &'static str,
    branch: Option<&'static str>,
    origin_default: Option<&'static str>,
    main_checkout_head: Option<&'static str>,
    /// `Some(project)` judges the named-membership guard, `None` the universal
    /// project context.
    project: Option<&'static str>,
    /// The project whose `membership_holds` verdict the row pins.
    membership: (&'static str, bool),
    /// `(name, worktree, branch)` of the bound registry row, when bound.
    bound_row: Option<(&'static str, &'static str, Option<&'static str>)>,
    /// `Ok(())` for a pass, or the markers the refusal must carry (or omit,
    /// when prefixed `!`) — every refusal carries exactly one `Fix:` line.
    want: Result<(), &'static [&'static str]>,
}

/// Run one context row: build the identity through the pure
/// `identity_decision` seam, then drive `membership_holds` and
/// `project_context_decision` over it and the row's optional bound registry
/// row. No filesystem, git, process or registry access.
fn check_context_decision_case(case: &ContextDecisionCase) {
    let identity = decided_identity(
        case.layout,
        case.checkout_root,
        case.gitdir,
        case.branch,
        Some("abc"),
        case.origin_default,
        case.main_checkout_head,
    )
    .unwrap_or_else(|err| panic!("{}: identity must resolve: {err:#}", case.name));

    assert_eq!(
        membership_holds(&identity, case.membership.0),
        case.membership.1,
        "{}: membership_holds({:?})",
        case.name,
        case.membership.0
    );

    let row = case
        .bound_row
        .map(|(name, worktree, branch)| crate::registry::RegistryEntry {
            name: name.to_string(),
            worktree: std::path::PathBuf::from(worktree),
            branch: branch.map(str::to_string),
            owner: None,
            created_at: 0,
        });
    let got = project_context_decision(&identity, case.project, row.as_ref());
    match (case.want, got) {
        (Ok(()), Ok(())) => {}
        (Err(markers), Err(err)) => {
            let msg = format!("{err:#}");
            assert!(
                msg.starts_with("mutation refused — "),
                "{}: refusal prefix: {msg}",
                case.name
            );
            assert_eq!(
                msg.matches("Fix:").count(),
                1,
                "{}: exactly one Fix line: {msg}",
                case.name
            );
            assert!(
                msg.contains("apg project start"),
                "{}: the Fix line names `apg project start`: {msg}",
                case.name
            );
            for marker in markers {
                if let Some(forbidden) = marker.strip_prefix('!') {
                    assert!(
                        !msg.contains(forbidden),
                        "{}: the refusal must omit `{forbidden}`: {msg}",
                        case.name
                    );
                } else {
                    assert!(
                        msg.contains(marker),
                        "{}: the refusal names `{marker}`: {msg}",
                        case.name
                    );
                }
            }
        }
        (Ok(()), Err(err)) => panic!("{}: expected a pass, got refusal: {err:#}", case.name),
        (Err(markers), Ok(())) => {
            panic!(
                "{}: expected refusal carrying {markers:?}, got Ok",
                case.name
            )
        }
    }
}

mod int {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    /// The probe-driven freshness label matrix: every digest-aware row drives
    /// the pure `freshness_facts_with_probes` gather over in-memory presence,
    /// recorded-scan, pending-state, schema, authored-digest and tree-digest
    /// probes and pins its differing-label set and `classify_freshness`
    /// verdict — no filesystem, database or repository read. The write-path
    /// rows drive `freshness_snapshot_with_probes` over the same probes with
    /// disagreeing/erroring digest probes it ignores, pinning the digest-free
    /// verdict, differing-label set and refusal (never an `authored digest` or
    /// `authored ingest` label). Each differing input appears alone, the
    /// display-only recorded sha and cleanliness stay fresh, the short-circuits
    /// report their precondition alone, and the combinations report every
    /// differing label in the gather's order.
    #[test]
    fn freshness_label_matrix_over_probes() {
        use FreshnessLabelVerdict::{Fresh, NotApplicable, Stale};

        let fresh = |name: &'static str| FreshnessLabelCase {
            name,
            present: true,
            sha: Some(MATRIX_SHA),
            clean: true,
            content_key: Some(MATRIX_KEY),
            recorded: Some((MATRIX_SHA, true, Some(MATRIX_KEY))),
            pending: false,
            schema_broken: false,
            authored: MATRIX_DIGEST,
            tree: Ok(MATRIX_DIGEST),
            verdict: Fresh,
            differing: &[],
        };

        let cases = vec![
            // All probes agree: the all-fresh baseline.
            fresh("all probes agree"),
            // Recorded sha and cleanliness are display-only under content identity.
            FreshnessLabelCase {
                recorded: Some((MATRIX_OTHER_SHA, true, Some(MATRIX_KEY))),
                ..fresh("recorded sha differs, content key matches")
            },
            FreshnessLabelCase {
                recorded: Some((MATRIX_SHA, false, Some(MATRIX_KEY))),
                ..fresh("recorded dirty, current clean, content key matches")
            },
            FreshnessLabelCase {
                clean: false,
                ..fresh("recorded clean, current dirty, content key matches")
            },
            // NotApplicable preconditions: each reported alone, in precedence order.
            FreshnessLabelCase {
                present: false,
                verdict: NotApplicable,
                differing: &["database"],
                ..fresh("database absent")
            },
            FreshnessLabelCase {
                present: false,
                sha: None,
                recorded: None,
                pending: true,
                schema_broken: true,
                tree: Err("tree read failed"),
                verdict: NotApplicable,
                differing: &["database"],
                ..fresh("database absent wins over every other probe")
            },
            FreshnessLabelCase {
                sha: None,
                verdict: NotApplicable,
                differing: &["git sha"],
                ..fresh("git sha absent")
            },
            FreshnessLabelCase {
                sha: None,
                recorded: None,
                pending: true,
                schema_broken: true,
                authored: "db-digest",
                tree: Ok("tree-digest"),
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: NotApplicable,
                differing: &["git sha"],
                ..fresh("git sha absent wins over every other probe")
            },
            // recorded scan: absent row, and the pre-hardening row without a key.
            FreshnessLabelCase {
                recorded: None,
                verdict: Stale,
                differing: &["recorded scan"],
                ..fresh("recorded scan absent")
            },
            FreshnessLabelCase {
                recorded: None,
                pending: true,
                schema_broken: true,
                authored: "db-digest",
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["recorded scan"],
                ..fresh("recorded scan absent short-circuits the remaining probes")
            },
            FreshnessLabelCase {
                recorded: Some((MATRIX_SHA, true, None)),
                verdict: Stale,
                differing: &["content key"],
                ..fresh("recorded scan without a content key")
            },
            // Each remaining differing input alone.
            FreshnessLabelCase {
                pending: true,
                verdict: Stale,
                differing: &["pending state"],
                ..fresh("pending state differs")
            },
            FreshnessLabelCase {
                schema_broken: true,
                verdict: Stale,
                differing: &["schema"],
                ..fresh("schema shape differs")
            },
            FreshnessLabelCase {
                authored: "db-digest",
                verdict: Stale,
                differing: &["authored digest"],
                ..fresh("authored digest differs")
            },
            FreshnessLabelCase {
                tree: Err("tree read failed"),
                verdict: Stale,
                differing: &["authored digest", "authored ingest"],
                ..fresh("tree digest probe errors")
            },
            FreshnessLabelCase {
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["content key"],
                ..fresh("current content key differs")
            },
            FreshnessLabelCase {
                content_key: None,
                verdict: Stale,
                differing: &["content key"],
                ..fresh("current content key absent")
            },
            // recorded-scan short-circuit beside a failed tree probe.
            FreshnessLabelCase {
                recorded: None,
                tree: Err("tree read failed"),
                verdict: Stale,
                differing: &["recorded scan", "authored ingest"],
                ..fresh("recorded scan absent with a failed tree digest probe")
            },
            // Combinations: every differing label in the gather's order.
            FreshnessLabelCase {
                pending: true,
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["pending state", "content key"],
                ..fresh("pending state and content key both differ")
            },
            FreshnessLabelCase {
                schema_broken: true,
                authored: "db-digest",
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["schema", "authored digest", "content key"],
                ..fresh("schema, authored digest and content key all differ")
            },
            FreshnessLabelCase {
                pending: true,
                schema_broken: true,
                authored: "db-digest",
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["pending state", "schema", "authored digest", "content key"],
                ..fresh("pending state, schema, authored digest and content key all differ")
            },
            FreshnessLabelCase {
                pending: true,
                tree: Err("tree read failed"),
                verdict: Stale,
                differing: &["pending state", "authored digest", "authored ingest"],
                ..fresh("pending state with a failed tree digest probe")
            },
        ];

        for case in &cases {
            check_freshness_label_case(case);
        }

        // The matrix covers the whole label universe: every documented label
        // appears in at least one row's differing set, and no row invents one.
        let labels = [
            "database",
            "git sha",
            "recorded scan",
            "pending state",
            "schema",
            "authored digest",
            "authored ingest",
            "content key",
        ];
        for case in &cases {
            for label in case.differing {
                assert!(
                    labels.contains(label),
                    "{}: unknown differing label `{label}`",
                    case.name
                );
            }
        }
        for label in labels {
            assert!(
                cases.iter().any(|case| case.differing.contains(&label)),
                "the matrix must cover the `{label}` label"
            );
        }

        // Write-path rows over `freshness_snapshot_with_probes`: the two digest
        // probes are handed disagreeing/erroring values the snapshot must
        // ignore, so every row pins the digest-free verdict, differing-label
        // set and refusal (never an `authored digest` or `authored ingest`
        // label).
        let write_fresh = |name: &'static str| FreshnessLabelCase {
            name,
            present: true,
            sha: Some(MATRIX_SHA),
            clean: true,
            content_key: Some(MATRIX_KEY),
            recorded: Some((MATRIX_SHA, true, Some(MATRIX_KEY))),
            pending: false,
            schema_broken: false,
            authored: "db-digest-ignored",
            tree: Err("tree read failed"),
            verdict: Fresh,
            differing: &[],
        };
        let write_cases = vec![
            // The digest probes would differ and error in the digest-aware
            // gather; the write-path snapshot stays fresh on the content key.
            write_fresh("write path: digest probes disagree and error, all else agrees"),
            FreshnessLabelCase {
                recorded: Some((MATRIX_OTHER_SHA, true, Some(MATRIX_KEY))),
                ..write_fresh("write path: recorded sha differs, content key matches")
            },
            FreshnessLabelCase {
                recorded: Some((MATRIX_SHA, false, Some(MATRIX_KEY))),
                ..write_fresh("write path: recorded dirty, current clean, content key matches")
            },
            FreshnessLabelCase {
                clean: false,
                ..write_fresh("write path: recorded clean, current dirty, content key matches")
            },
            FreshnessLabelCase {
                present: false,
                verdict: NotApplicable,
                differing: &["database"],
                ..write_fresh("write path: database absent")
            },
            FreshnessLabelCase {
                present: false,
                sha: None,
                recorded: None,
                pending: true,
                schema_broken: true,
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: NotApplicable,
                differing: &["database"],
                ..write_fresh("write path: database absent wins over every other probe")
            },
            FreshnessLabelCase {
                sha: None,
                verdict: NotApplicable,
                differing: &["git sha"],
                ..write_fresh("write path: git sha absent")
            },
            FreshnessLabelCase {
                recorded: None,
                verdict: Stale,
                differing: &["recorded scan"],
                ..write_fresh("write path: recorded scan absent")
            },
            FreshnessLabelCase {
                recorded: None,
                pending: true,
                schema_broken: true,
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["recorded scan"],
                ..write_fresh(
                    "write path: recorded scan absent short-circuits the remaining probes",
                )
            },
            FreshnessLabelCase {
                recorded: Some((MATRIX_SHA, true, None)),
                verdict: Stale,
                differing: &["content key"],
                ..write_fresh("write path: recorded scan without a content key")
            },
            FreshnessLabelCase {
                pending: true,
                verdict: Stale,
                differing: &["pending state"],
                ..write_fresh("write path: pending state differs")
            },
            FreshnessLabelCase {
                schema_broken: true,
                verdict: Stale,
                differing: &["schema"],
                ..write_fresh("write path: schema shape differs")
            },
            FreshnessLabelCase {
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["content key"],
                ..write_fresh("write path: current content key differs")
            },
            FreshnessLabelCase {
                content_key: None,
                verdict: Stale,
                differing: &["content key"],
                ..write_fresh("write path: current content key absent")
            },
            FreshnessLabelCase {
                pending: true,
                schema_broken: true,
                content_key: Some(MATRIX_OTHER_KEY),
                verdict: Stale,
                differing: &["pending state", "schema", "content key"],
                ..write_fresh("write path: pending state, schema and content key all differ")
            },
        ];

        for case in &write_cases {
            let state = GitState {
                sha: case.sha.map(str::to_string),
                clean: case.clean,
                content_key: case.content_key.map(str::to_string),
            };
            let recorded = case.recorded.map(|(sha, clean, key)| RecordedScan {
                sha: sha.to_string(),
                clean,
                content_key: key.map(str::to_string),
            });
            let snapshot = freshness_snapshot_with_probes(
                Path::new("/repo/apg"),
                state.clone(),
                || Ok(case.present),
                || Ok(recorded.clone()),
                || Ok(case.pending),
                || {
                    if case.schema_broken {
                        Err(crate::artifacts::probe::SeedFallback::IncompatibleSchema(
                            "missing table Foo".into(),
                        ))
                    } else {
                        Ok(())
                    }
                },
                // The write-path snapshot ignores both digest probes: a
                // differing authored digest and a failing tree digest must not
                // move its verdict.
                || Ok(case.authored.to_string()),
                || match case.tree {
                    Ok(digest) => Ok(digest.to_string()),
                    Err(msg) => Err(anyhow::Error::msg(msg)),
                },
            );

            let want_recorded = if case.present && case.sha.is_some() {
                recorded.clone()
            } else {
                None
            };

            match (case.verdict, &snapshot) {
                (FreshnessLabelVerdict::Fresh, FreshnessSnapshot::Fresh { current, recorded }) => {
                    assert!(
                        case.differing.is_empty(),
                        "{}: a fresh write-path verdict names no differing input",
                        case.name
                    );
                    assert_eq!(
                        current, &state,
                        "{}: write-path Fresh carries the captured state",
                        case.name
                    );
                    assert_eq!(
                        recorded, &want_recorded,
                        "{}: write-path Fresh carries the recorded scan",
                        case.name
                    );
                }
                (
                    FreshnessLabelVerdict::Stale,
                    FreshnessSnapshot::Stale {
                        current,
                        recorded,
                        differing,
                    },
                ) => {
                    assert_eq!(
                        current, &state,
                        "{}: write-path Stale carries the captured state",
                        case.name
                    );
                    assert_eq!(
                        recorded, &want_recorded,
                        "{}: write-path Stale carries the recorded scan",
                        case.name
                    );
                    assert_eq!(
                        differing, case.differing,
                        "{}: write-path differing-label set",
                        case.name
                    );
                }
                (
                    FreshnessLabelVerdict::NotApplicable,
                    FreshnessSnapshot::NotApplicable {
                        current,
                        recorded,
                        differing,
                    },
                ) => {
                    assert_eq!(
                        current, &state,
                        "{}: write-path NotApplicable carries the captured state",
                        case.name
                    );
                    assert_eq!(
                        recorded, &want_recorded,
                        "{}: write-path NotApplicable carries the recorded scan",
                        case.name
                    );
                    assert_eq!(
                        differing, case.differing,
                        "{}: write-path NotApplicable names the precondition label",
                        case.name
                    );
                }
                (want, other) => {
                    panic!("{}: write path expected {want:?}, got {other:?}", case.name)
                }
            }

            assert!(
                !["authored digest", "authored ingest"]
                    .iter()
                    .any(|label| case.differing.contains(label)),
                "{}: the write-path differing set is digest-free",
                case.name
            );

            let refusal = refusal_message_from_snapshot(snapshot);
            match case.verdict {
                FreshnessLabelVerdict::Stale => {
                    let cur = format!(
                        "{}@{}",
                        case.sha.expect("a stale row has a current sha"),
                        case.clean
                    );
                    let rec = match &want_recorded {
                        Some(rec) => format!("{}@{}", rec.sha, rec.clean),
                        None => "-@-".to_string(),
                    };
                    let expected = format!(
                        "graph is stale (recorded {rec}, current {cur}; differing: {}) — run `apg scan` before mutating",
                        case.differing.join(", ")
                    );
                    assert_eq!(
                        refusal.as_deref(),
                        Some(expected.as_str()),
                        "{}: write-path refusal",
                        case.name
                    );
                }
                FreshnessLabelVerdict::Fresh | FreshnessLabelVerdict::NotApplicable => {
                    assert_eq!(
                        refusal, None,
                        "{}: a non-stale write-path verdict refuses nothing",
                        case.name
                    );
                }
            }
            if let Some(msg) = refusal {
                for forbidden in ["authored digest", "authored ingest"] {
                    assert!(
                        !msg.contains(forbidden),
                        "{}: write-path refusal omits `{forbidden}`: {msg}",
                        case.name
                    );
                }
            }
        }

        // The write-path rows cover the whole digest-free label universe and
        // never invent one.
        let write_labels = [
            "database",
            "git sha",
            "recorded scan",
            "pending state",
            "schema",
            "content key",
        ];
        for case in &write_cases {
            for label in case.differing {
                assert!(
                    write_labels.contains(label),
                    "{}: unknown write-path differing label `{label}`",
                    case.name
                );
            }
        }
        for label in write_labels {
            assert!(
                write_cases
                    .iter()
                    .any(|case| case.differing.contains(&label)),
                "the write-path matrix must cover the `{label}` label"
            );
        }
    }

    /// Terminal-vs-retried contention through the pure probe seam: every arm
    /// drives `freshness_snapshot_with_probes` over in-memory probe closures
    /// (no filesystem, database, git or clock read). An absent database is the
    /// N/A precondition, a presence-probe metadata failure keeps its
    /// discriminator, a terminal data read and a zero-budget probe failure stay
    /// unlabeled and claim no wait, and a retried failure keeps the waited/budget
    /// pair the pure retry loop spends — with `is_transient_read_error`
    /// classifying the lock/busy cause the retry acts on.
    #[test]
    fn freshness_snapshot_with_probes_classifies_terminal_retried_and_presence_contention() {
        use crate::artifacts::probe::SeedFallback;

        let database = Path::new("/repo/apg/.trans/db.lbug");
        let current = GitState {
            sha: Some(MATRIX_SHA.to_string()),
            clean: true,
            content_key: Some(MATRIX_KEY.to_string()),
        };
        let recorded = RecordedScan {
            sha: MATRIX_SHA.to_string(),
            clean: true,
            content_key: Some(MATRIX_KEY.to_string()),
        };
        let contended = |snapshot: FreshnessSnapshot| match snapshot {
            FreshnessSnapshot::Contended {
                database,
                waited,
                budget,
                presence_probe_failure,
                cause,
                ..
            } => (database, waited, budget, presence_probe_failure, cause),
            other => panic!("expected Contended, got {other:?}"),
        };

        // The absent arm is the N/A precondition, not contention.
        let absent = probed_freshness_snapshot(
            current.clone(),
            || Ok(false),
            || Ok(Some(recorded.clone())),
            || Ok(()),
        );
        assert_eq!(
            absent,
            FreshnessSnapshot::NotApplicable {
                current: current.clone(),
                recorded: None,
                differing: vec!["database"],
            }
        );

        // Presence-probe metadata failure: the no-retry probe keeps its
        // discriminator and its zero waited/budget pair.
        let presence_snapshot = probed_freshness_snapshot(
            current.clone(),
            || {
                Err(FreshnessReadFailure {
                    database: database.to_path_buf(),
                    waited: Duration::ZERO,
                    budget: Duration::ZERO,
                    presence_probe_failure: true,
                    source: anyhow::Error::msg("Permission denied"),
                })
            },
            || Ok(Some(recorded.clone())),
            || Ok(()),
        );
        let (db, waited, budget, presence, cause) = contended(presence_snapshot.clone());
        assert_eq!(db, database.to_path_buf());
        assert_eq!(waited, Duration::ZERO);
        assert_eq!(budget, Duration::ZERO);
        assert!(presence, "the presence failure keeps its discriminator");
        assert_eq!(cause, "Permission denied");
        assert_eq!(
            staleness_line_from_snapshot(presence_snapshot.clone()),
            format!(
                "Git state: recorded -@- vs current {MATRIX_SHA}@true → CONTENDED (database `{}` unreadable: Permission denied)",
                database.display()
            )
        );
        let presence_refusal =
            refusal_message_from_snapshot(presence_snapshot).expect("a presence failure refuses");
        assert_eq!(
            presence_refusal,
            format!(
                "database `{}` is unreadable: Permission denied",
                database.display()
            )
        );

        // A terminal data read fails on the first read: the wrapper reports the
        // budget it never spent, with zero waited and no presence marker.
        let terminal_snapshot = probed_freshness_snapshot(
            current.clone(),
            || Ok(true),
            || Err(anyhow::Error::msg("not a database")),
            || Ok(()),
        );
        let (db, waited, budget, presence, cause) = contended(terminal_snapshot.clone());
        assert_eq!(db, database.to_path_buf());
        assert_eq!(waited, Duration::ZERO, "a terminal read never waits");
        assert_eq!(
            budget, FRESHNESS_READ_BUDGET,
            "the data-read wrapper reports its retry budget even on a terminal first read"
        );
        assert!(!presence, "a terminal data read is not a presence failure");
        assert_eq!(cause, "not a database");
        let terminal_line = staleness_line_from_snapshot(terminal_snapshot.clone());
        assert_eq!(
            terminal_line,
            format!(
                "Git state: recorded -@- vs current {MATRIX_SHA}@true → database `{}` is unreadable: not a database",
                database.display()
            )
        );
        for forbidden in ["CONTENDED", "waited", "budget", "STALE"] {
            assert!(
                !terminal_line.contains(forbidden),
                "a terminal read must not claim `{forbidden}`: {terminal_line}"
            );
        }
        let terminal_refusal =
            refusal_message_from_snapshot(terminal_snapshot).expect("a terminal read refuses");
        assert_eq!(
            terminal_refusal,
            format!(
                "database `{}` is unreadable: not a database",
                database.display()
            )
        );
        for forbidden in [
            "graph is stale",
            "waited",
            "budget",
            "contention",
            "another process",
            "apg scan",
        ] {
            assert!(
                !terminal_refusal.to_lowercase().contains(forbidden),
                "a terminal read must not claim `{forbidden}`: {terminal_refusal}"
            );
        }

        // A zero-budget probe failure (the schema fold's unreadable arm) is
        // terminal too: zero waited, zero budget, no presence marker.
        let probe_failure = probed_freshness_snapshot(
            current.clone(),
            || Ok(true),
            || Ok(Some(recorded.clone())),
            || Err(SeedFallback::Unreadable("db.lbug is corrupt".into())),
        );
        let (db, waited, budget, presence, cause) = contended(probe_failure.clone());
        assert_eq!(db, database.to_path_buf());
        assert_eq!(waited, Duration::ZERO);
        assert_eq!(
            budget,
            Duration::ZERO,
            "a zero-budget probe carries no budget"
        );
        assert!(
            !presence,
            "a zero-budget probe failure is not a presence failure"
        );
        assert_eq!(cause, "db.lbug is corrupt");
        let probe_failure_line = staleness_line_from_snapshot(probe_failure.clone());
        assert_eq!(
            probe_failure_line,
            format!(
                "Git state: recorded -@- vs current {MATRIX_SHA}@true → database `{}` is unreadable: db.lbug is corrupt",
                database.display()
            )
        );
        assert!(
            !probe_failure_line.contains("CONTENDED"),
            "zero budget alone must not select the CONTENDED shape: {probe_failure_line}"
        );

        // The retry loop's own classification: a lock/busy cause is transient,
        // a corrupt or unparseable cause is terminal.
        assert!(is_transient_read_error(&anyhow::Error::msg(
            "Could not set lock on file /repo/apg/.trans/db.lbug"
        )));
        assert!(!is_transient_read_error(&anyhow::Error::msg(
            "not a database"
        )));

        // The retried contention arm: the pure retry loop over an injected
        // sleeper (no real clock) exhausts its budget on a transient lock
        // failure, yielding the waited/budget pair and the non-presence
        // discriminator.
        let retry_err = freshness_read_retry::<()>(
            database,
            || Err(anyhow::Error::msg("Could not set lock on file db.lbug")),
            |_| {},
        )
        .expect_err("an always-locked read exhausts the retry budget");
        let retried_failure = retry_err
            .downcast::<FreshnessReadFailure>()
            .expect("an exhausted retry is a FreshnessReadFailure");
        assert_eq!(retried_failure.database, database.to_path_buf());
        assert_eq!(retried_failure.waited, FRESHNESS_READ_BUDGET);
        assert_eq!(retried_failure.budget, FRESHNESS_READ_BUDGET);
        assert!(!retried_failure.presence_probe_failure);
        assert_eq!(
            format!("{:#}", retried_failure.source),
            "Could not set lock on file db.lbug"
        );

        // The probe seam carries the pair through unchanged: the presence probe
        // is unwrapped, so a constructed retried failure reaches
        // `contended_snapshot` as-is with no sleep.
        let retried_snapshot = probed_freshness_snapshot(
            current.clone(),
            || {
                Err(FreshnessReadFailure {
                    database: database.to_path_buf(),
                    waited: retried_failure.waited,
                    budget: retried_failure.budget,
                    presence_probe_failure: false,
                    source: anyhow::Error::msg("Could not set lock on file db.lbug"),
                })
            },
            || Ok(Some(recorded.clone())),
            || Ok(()),
        );
        let (db, waited, budget, presence, cause) = contended(retried_snapshot.clone());
        assert_eq!(db, database.to_path_buf());
        assert_eq!(waited, FRESHNESS_READ_BUDGET);
        assert_eq!(budget, FRESHNESS_READ_BUDGET);
        assert!(!presence);
        assert_eq!(cause, "Could not set lock on file db.lbug");
        let retried_line = staleness_line_from_snapshot(retried_snapshot.clone());
        assert_eq!(
            retried_line,
            format!(
                "Git state: recorded -@- vs current {MATRIX_SHA}@true → CONTENDED (database `{}` unreadable; waited {:?} of a {:?} budget)",
                database.display(),
                FRESHNESS_READ_BUDGET,
                FRESHNESS_READ_BUDGET
            )
        );
        let retried_refusal =
            refusal_message_from_snapshot(retried_snapshot).expect("retried contention refuses");
        assert_eq!(
            retried_refusal,
            format!(
                "database `{}` is unreadable — waited {:?} of a {:?} budget for the contention to clear; retry once the other process finishes (a stale-graph scan is not the fix)",
                database.display(),
                FRESHNESS_READ_BUDGET,
                FRESHNESS_READ_BUDGET
            )
        );
        for forbidden in ["graph is stale", "apg scan"] {
            assert!(
                !retried_refusal.contains(forbidden),
                "retried contention must not claim `{forbidden}`: {retried_refusal}"
            );
        }
    }

    /// The one merged freshness render table: each row is **one**
    /// `FreshnessSnapshot` driven through both pure renderers
    /// (`staleness_line_from_snapshot` and `refusal_message_from_snapshot`),
    /// pinning the exact line and refusal for N/A (no git sha), the absent
    /// database (`no scan yet`), FRESH, STALE with a differing list (the scan
    /// remedy present and omitted when authored ingest differs),
    /// presence-probe-failure contention, terminal unreadable (zero-waited data
    /// read and zero-budget probe failure) and retried contention. No
    /// filesystem, database, git or process read.
    #[test]
    fn freshness_render_table_over_one_snapshot() {
        let current = GitState {
            sha: Some(MATRIX_SHA.to_string()),
            clean: true,
            content_key: Some(MATRIX_KEY.to_string()),
        };
        let unborn = GitState {
            sha: None,
            clean: false,
            content_key: None,
        };
        let recorded = RecordedScan {
            sha: MATRIX_OTHER_SHA.to_string(),
            clean: false,
            content_key: Some(MATRIX_KEY.to_string()),
        };
        let cur = format!("{MATRIX_SHA}@true");
        let rec = format!("{MATRIX_OTHER_SHA}@false");
        let database = Path::new("/repo/apg/.trans/db.lbug");
        let database_text = database.display().to_string();
        let terminal_cause = "not a database";

        let cases = vec![
            FreshnessRenderCase {
                name: "not a git repo",
                snapshot: FreshnessSnapshot::NotApplicable {
                    current: unborn.clone(),
                    recorded: None,
                    differing: vec!["git sha"],
                },
                line: "Git state: N/A (not a git repo)".to_string(),
                refusal: None,
            },
            FreshnessRenderCase {
                name: "no db.lbug (the database precondition)",
                snapshot: FreshnessSnapshot::NotApplicable {
                    current: current.clone(),
                    recorded: None,
                    differing: vec!["database"],
                },
                line: format!("Git state: no scan yet (current {cur})"),
                refusal: None,
            },
            FreshnessRenderCase {
                name: "fresh",
                snapshot: FreshnessSnapshot::Fresh {
                    current: current.clone(),
                    recorded: Some(recorded.clone()),
                },
                line: format!("Git state: recorded {rec} vs current {cur} → FRESH"),
                refusal: None,
            },
            FreshnessRenderCase {
                name: "stale differing list keeps the scan remedy",
                snapshot: FreshnessSnapshot::Stale {
                    current: current.clone(),
                    recorded: Some(recorded.clone()),
                    differing: vec!["pending state", "content key"],
                },
                line: format!(
                    "Git state: recorded {rec} vs current {cur} → STALE (differing: pending state, content key)"
                ),
                refusal: Some(format!(
                    "graph is stale (recorded {rec}, current {cur}; differing: pending state, content key) — run `apg scan` before mutating"
                )),
            },
            FreshnessRenderCase {
                name: "stale authored digest with failed ingest omits the scan remedy",
                snapshot: FreshnessSnapshot::Stale {
                    current: current.clone(),
                    recorded: Some(recorded.clone()),
                    differing: vec!["authored digest", "authored ingest"],
                },
                line: format!(
                    "Git state: recorded {rec} vs current {cur} → STALE (differing: authored digest, authored ingest)"
                ),
                refusal: Some(format!(
                    "graph is stale (recorded {rec}, current {cur}; differing: authored digest, authored ingest)"
                )),
            },
            FreshnessRenderCase {
                name: "recorded-scan short-circuit with failed ingest omits the scan remedy",
                snapshot: FreshnessSnapshot::Stale {
                    current: current.clone(),
                    recorded: None,
                    differing: vec!["recorded scan", "authored ingest"],
                },
                line: format!(
                    "Git state: recorded -@- vs current {cur} → STALE (differing: recorded scan, authored ingest)"
                ),
                refusal: Some(format!(
                    "graph is stale (recorded -@-, current {cur}; differing: recorded scan, authored ingest)"
                )),
            },
            FreshnessRenderCase {
                name: "presence-probe failure contention",
                snapshot: FreshnessSnapshot::Contended {
                    current: current.clone(),
                    database: database.to_path_buf(),
                    waited: Duration::ZERO,
                    budget: Duration::ZERO,
                    presence_probe_failure: true,
                    cause: "Permission denied".to_string(),
                },
                line: format!(
                    "Git state: recorded -@- vs current {cur} → CONTENDED (database `{database_text}` unreadable: Permission denied)"
                ),
                refusal: Some(format!(
                    "database `{database_text}` is unreadable: Permission denied"
                )),
            },
            FreshnessRenderCase {
                name: "terminal unreadable database",
                snapshot: FreshnessSnapshot::Contended {
                    current: current.clone(),
                    database: database.to_path_buf(),
                    waited: Duration::ZERO,
                    budget: FRESHNESS_READ_BUDGET,
                    presence_probe_failure: false,
                    cause: terminal_cause.to_string(),
                },
                line: format!(
                    "Git state: recorded -@- vs current {cur} → database `{database_text}` is unreadable: {terminal_cause}"
                ),
                refusal: Some(format!(
                    "database `{database_text}` is unreadable: {terminal_cause}"
                )),
            },
            FreshnessRenderCase {
                name: "zero-budget probe failure stays unlabeled",
                snapshot: FreshnessSnapshot::Contended {
                    current: current.clone(),
                    database: database.to_path_buf(),
                    waited: Duration::ZERO,
                    budget: Duration::ZERO,
                    presence_probe_failure: false,
                    cause: "db.lbug is corrupt".to_string(),
                },
                line: format!(
                    "Git state: recorded -@- vs current {cur} → database `{database_text}` is unreadable: db.lbug is corrupt"
                ),
                refusal: Some(format!(
                    "database `{database_text}` is unreadable: db.lbug is corrupt"
                )),
            },
            FreshnessRenderCase {
                name: "retried contention keeps the waited/budget pair",
                snapshot: FreshnessSnapshot::Contended {
                    current: current.clone(),
                    database: database.to_path_buf(),
                    waited: Duration::from_millis(250),
                    budget: Duration::from_secs(1),
                    presence_probe_failure: false,
                    cause: "Could not set lock on file db.lbug".to_string(),
                },
                line: format!(
                    "Git state: recorded -@- vs current {cur} → CONTENDED (database `{database_text}` unreadable; waited 250ms of a 1s budget)"
                ),
                refusal: Some(format!(
                    "database `{database_text}` is unreadable — waited 250ms of a 1s budget for the contention to clear; retry once the other process finishes (a stale-graph scan is not the fix)"
                )),
            },
        ];

        for case in &cases {
            let line = staleness_line_from_snapshot(case.snapshot.clone());
            assert_eq!(line, case.line, "{}: staleness line", case.name);
            let refusal = refusal_message_from_snapshot(case.snapshot.clone());
            assert_eq!(refusal, case.refusal, "{}: refusal message", case.name);

            match &case.snapshot {
                FreshnessSnapshot::NotApplicable { .. } => {
                    assert!(refusal.is_none(), "{}: N/A refuses nothing", case.name);
                    assert!(!line.contains("STALE"), "{}: {line}", case.name);
                    assert!(!line.contains("CONTENDED"), "{}: {line}", case.name);
                }
                FreshnessSnapshot::Fresh { .. } => {
                    assert!(refusal.is_none(), "{}: Fresh refuses nothing", case.name);
                    assert!(line.ends_with("→ FRESH"), "{}: {line}", case.name);
                    assert!(
                        !line.contains("differing:"),
                        "{}: a fresh line stays bare: {line}",
                        case.name
                    );
                }
                FreshnessSnapshot::Stale { differing, .. } => {
                    let labels = differing.join(", ");
                    let msg = refusal.as_ref().expect("Stale refuses");
                    assert!(
                        line.contains(&format!("→ STALE (differing: {labels})")),
                        "{}: {line}",
                        case.name
                    );
                    assert!(!line.contains("FRESH"), "{}: {line}", case.name);
                    assert!(!line.contains("CONTENDED"), "{}: {line}", case.name);
                    assert!(
                        msg.contains(&format!("differing: {labels})")),
                        "{}: {msg}",
                        case.name
                    );
                    assert!(
                        msg.starts_with("graph is stale (recorded "),
                        "{}: {msg}",
                        case.name
                    );
                    if differing.contains(&"authored ingest") {
                        assert!(
                            !msg.contains("apg scan"),
                            "{}: a failed authored-ingest probe omits the scan remedy: {msg}",
                            case.name
                        );
                        assert!(
                            msg.ends_with(&format!("differing: {labels})")),
                            "{}: {msg}",
                            case.name
                        );
                    } else {
                        assert!(
                            msg.ends_with(&format!(
                                "differing: {labels}) — run `apg scan` before mutating"
                            )),
                            "{}: {msg}",
                            case.name
                        );
                    }
                }
                FreshnessSnapshot::Contended {
                    database,
                    waited,
                    presence_probe_failure,
                    ..
                } => {
                    let msg = refusal.as_ref().expect("Contended refuses");
                    let db_text = database.display().to_string();
                    assert!(
                        msg.contains(&db_text),
                        "{}: refusal names the database: {msg}",
                        case.name
                    );
                    assert!(msg.contains("unreadable"), "{}: {msg}", case.name);
                    assert!(!line.contains("STALE"), "{}: {line}", case.name);
                    assert!(!msg.contains("graph is stale"), "{}: {msg}", case.name);
                    assert!(!msg.contains("apg scan"), "{}: {msg}", case.name);
                    if *presence_probe_failure {
                        assert!(
                            line.contains("CONTENDED"),
                            "{}: the presence probe keeps its CONTENDED shape: {line}",
                            case.name
                        );
                        for claim in ["waited", "budget"] {
                            assert!(
                                !line.contains(claim),
                                "{}: a presence failure claims no `{claim}`: {line}",
                                case.name
                            );
                        }
                    } else if waited.is_zero() {
                        for claim in ["CONTENDED", "waited", "budget"] {
                            assert!(
                                !line.contains(claim),
                                "{}: a zero-waited terminal failure claims no `{claim}`: {line}",
                                case.name
                            );
                        }
                    } else {
                        assert!(line.contains("CONTENDED"), "{}: {line}", case.name);
                        assert!(line.contains("waited"), "{}: {line}", case.name);
                        assert!(line.contains("budget"), "{}: {line}", case.name);
                        assert!(
                            msg.contains("waited") && msg.contains("budget"),
                            "{}: a retried refusal keeps the waited/budget pair: {msg}",
                            case.name
                        );
                    }
                    if waited.is_zero() {
                        for claim in [
                            "waited",
                            "budget",
                            "contention",
                            "another process",
                            "retry once the other process",
                        ] {
                            assert!(
                                !msg.to_lowercase().contains(claim),
                                "{}: a zero-waited failure must not claim `{claim}`: {msg}",
                                case.name
                            );
                        }
                    }
                }
            }
        }
    }

    /// The pure identity decision table: every row drives `identity_decision`
    /// over constructed topology inputs — main-root derivation from the gitdir,
    /// the worktree flag, branch/HEAD carry-through, origin-first default
    /// branch precedence (the bootstrap state included) and the layout
    /// divergence refusal — with no filesystem, git or process read.
    #[test]
    fn identity_decision_table_over_topology_and_default_branch_precedence() {
        let cases = [
            IdentityDecisionCase {
                name: "main checkout",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                head_sha: Some("abc"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                want: Ok((MAIN_ROOT, false, Some("main"))),
            },
            IdentityDecisionCase {
                name: "main checkout without origin falls back to its own HEAD",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                head_sha: Some("abc"),
                origin_default: None,
                main_checkout_head: Some("main"),
                want: Ok((MAIN_ROOT, false, Some("main"))),
            },
            IdentityDecisionCase {
                name: "project worktree derives the main root from its gitdir",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                head_sha: Some("abc"),
                origin_default: None,
                main_checkout_head: Some("main"),
                want: Ok((MAIN_ROOT, true, Some("main"))),
            },
            IdentityDecisionCase {
                name: "origin default beats the main checkout's project branch (bootstrap)",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("apg-feature"),
                head_sha: Some("abc"),
                origin_default: Some("main"),
                main_checkout_head: Some("apg-feature"),
                want: Ok((MAIN_ROOT, false, Some("main"))),
            },
            IdentityDecisionCase {
                name: "main checkout head is the fallback without an origin default",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("apg-feature"),
                head_sha: Some("abc"),
                origin_default: None,
                main_checkout_head: Some("apg-feature"),
                want: Ok((MAIN_ROOT, false, Some("apg-feature"))),
            },
            IdentityDecisionCase {
                name: "no origin and no main-checkout branch leaves the default absent",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                head_sha: Some("abc"),
                origin_default: None,
                main_checkout_head: None,
                want: Ok((MAIN_ROOT, true, None)),
            },
            IdentityDecisionCase {
                name: "detached or unborn HEAD carries no branch or sha",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: None,
                head_sha: None,
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                want: Ok((MAIN_ROOT, false, Some("main"))),
            },
            IdentityDecisionCase {
                name: "layout outside the checkout is a divergence refusal",
                layout: "/outside/apg",
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                head_sha: Some("abc"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                want: Err("/outside/apg"),
            },
            IdentityDecisionCase {
                name: "worktree layout outside its checkout is a divergence refusal",
                layout: "/outside/apg",
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                head_sha: Some("abc"),
                origin_default: None,
                main_checkout_head: Some("main"),
                want: Err("/outside/apg"),
            },
        ];
        for case in &cases {
            check_identity_decision_case(case);
        }
    }

    /// The pure membership/context decision table: every row builds its
    /// `RepoIdentity` through `identity_decision` and drives `membership_holds`
    /// and `project_context_decision` over constructed inputs — no filesystem,
    /// git, process or registry access. Covers a passing project worktree and
    /// universal context, the branch-half refusal on the default branch and
    /// from another project's worktree, the worktree-half refusal, the
    /// bootstrap carve-out and its exclusion of the default branch, the
    /// detached-checkout refusals, and the bound registry row's mismatch
    /// precedence over the membership decision.
    #[test]
    fn project_context_decision_table_over_membership_context_and_bound_rows() {
        let cases = [
            ContextDecisionCase {
                name: "project worktree on its branch passes the named guard",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", true),
                bound_row: None,
                want: Ok(()),
            },
            ContextDecisionCase {
                name: "project worktree on its branch is a universal project context",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: None,
                membership: ("foo", true),
                bound_row: None,
                want: Ok(()),
            },
            ContextDecisionCase {
                name: "another project's worktree refuses the branch half",
                layout: BAR_LAYOUT,
                checkout_root: BAR_WORKTREE,
                gitdir: BAR_GITDIR,
                branch: Some("bar"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", false),
                bound_row: None,
                want: Err(&[
                    "half 1 (branch)",
                    "branch `bar`",
                    "branch `foo`",
                    "apg project start foo",
                ]),
            },
            ContextDecisionCase {
                name: "worktree on the right branch but not the project's worktree refuses the worktree half",
                layout: BAR_LAYOUT,
                checkout_root: BAR_WORKTREE,
                gitdir: BAR_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", false),
                bound_row: None,
                want: Err(&[
                    "half 2 (worktree)",
                    "branch `foo`",
                    BAR_WORKTREE,
                    FOO_WORKTREE,
                ]),
            },
            ContextDecisionCase {
                name: "default branch refuses the named guard with the branch half",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", false),
                bound_row: None,
                want: Err(&[
                    "half 1 (branch)",
                    "branch `main`",
                    "default branch is never a mutation place",
                    "apg project start foo",
                ]),
            },
            ContextDecisionCase {
                name: "default branch never passes under its own name",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: Some("main"),
                membership: ("main", false),
                bound_row: None,
                want: Err(&[
                    "half 1 (branch)",
                    "branch `main`",
                    "default branch is never a mutation place",
                ]),
            },
            ContextDecisionCase {
                name: "default branch is no universal project context",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: None,
                membership: ("main", false),
                bound_row: None,
                want: Err(&[
                    "no project context",
                    "branch `main`",
                    "the repo's default branch",
                    "default branch is never a mutation place",
                    "apg project start <name>",
                ]),
            },
            ContextDecisionCase {
                name: "bootstrap branch in the main checkout is a project context",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("apg-feature"),
                origin_default: Some("main"),
                main_checkout_head: Some("apg-feature"),
                project: Some("apg-feature"),
                membership: ("apg-feature", true),
                bound_row: None,
                want: Ok(()),
            },
            ContextDecisionCase {
                name: "bootstrap branch in the main checkout is a universal project context",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("apg-feature"),
                origin_default: Some("main"),
                main_checkout_head: Some("apg-feature"),
                project: None,
                membership: ("apg-feature", true),
                bound_row: None,
                want: Ok(()),
            },
            ContextDecisionCase {
                name: "bootstrap branch is refused as the default without an origin default",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("apg-feature"),
                origin_default: None,
                main_checkout_head: Some("apg-feature"),
                project: Some("apg-feature"),
                membership: ("apg-feature", false),
                bound_row: None,
                want: Err(&[
                    "half 1 (branch)",
                    "branch `apg-feature`",
                    "default branch is never a mutation place",
                ]),
            },
            ContextDecisionCase {
                name: "main checkout on the default branch refuses a project branch by the branch half",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: Some("apg-feature"),
                membership: ("apg-feature", false),
                bound_row: None,
                want: Err(&[
                    "half 1 (branch)",
                    "branch `main`",
                    "default branch is never a mutation place",
                    "apg project start apg-feature",
                ]),
            },
            ContextDecisionCase {
                name: "detached checkout refuses the named guard",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: None,
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", false),
                bound_row: None,
                want: Err(&["half 1 (branch)", "branch `<detached>`", "branch `foo`"]),
            },
            ContextDecisionCase {
                name: "detached checkout holds no branch and no universal project context",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: None,
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: None,
                membership: ("foo", false),
                bound_row: None,
                want: Err(&[
                    "no project context",
                    "holds no branch",
                    "detached or unborn HEAD",
                    "!branch `",
                    "apg project start <name>",
                ]),
            },
            ContextDecisionCase {
                name: "bound row mismatch on worktree refuses before the context decision",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: None,
                membership: ("foo", false),
                bound_row: Some(("foo", FOO_WORKTREE, Some("foo"))),
                want: Err(&[
                    "project `foo` is registered at /main/apg/.worktrees/foo on branch `foo`",
                    "you are on branch `main` at /main",
                    "apg project start foo",
                ]),
            },
            ContextDecisionCase {
                name: "bound-row mismatch precedes the default-branch refusal",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: Some("main"),
                membership: ("main", false),
                bound_row: Some(("foo", FOO_WORKTREE, Some("foo"))),
                want: Err(&[
                    "project `foo` is registered at",
                    "!half 1 (branch)",
                    "!default branch",
                    "apg project start foo",
                ]),
            },
            ContextDecisionCase {
                name: "bound row mismatch on branch refuses",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", true),
                bound_row: Some(("foo", FOO_WORKTREE, Some("bar"))),
                want: Err(&[
                    "registered at /main/apg/.worktrees/foo on branch `bar`",
                    "you are on branch `foo` at /main/apg/.worktrees/foo",
                ]),
            },
            ContextDecisionCase {
                name: "bound row without a branch refuses a branch checkout",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", true),
                bound_row: Some(("foo", FOO_WORKTREE, None)),
                want: Err(&[
                    "registered at /main/apg/.worktrees/foo on branch `<detached>`",
                    "you are on branch `foo` at /main/apg/.worktrees/foo",
                ]),
            },
            ContextDecisionCase {
                name: "matching bound row passes the named guard",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("foo"),
                membership: ("foo", true),
                bound_row: Some(("foo", FOO_WORKTREE, Some("foo"))),
                want: Ok(()),
            },
            ContextDecisionCase {
                name: "matching bound row leaves the named guard to judge the project",
                layout: FOO_LAYOUT,
                checkout_root: FOO_WORKTREE,
                gitdir: FOO_GITDIR,
                branch: Some("foo"),
                origin_default: None,
                main_checkout_head: Some("main"),
                project: Some("bar"),
                membership: ("bar", false),
                bound_row: Some(("foo", FOO_WORKTREE, Some("foo"))),
                want: Err(&["half 1 (branch)", "branch `foo`", "branch `bar`"]),
            },
            ContextDecisionCase {
                name: "matching bound row does not make the default branch a context",
                layout: MAIN_LAYOUT,
                checkout_root: MAIN_ROOT,
                gitdir: MAIN_GITDIR,
                branch: Some("main"),
                origin_default: Some("main"),
                main_checkout_head: Some("main"),
                project: None,
                membership: ("main", false),
                bound_row: Some(("main", MAIN_ROOT, Some("main"))),
                want: Err(&[
                    "no project context",
                    "branch `main`",
                    "default branch is never a mutation place",
                ]),
            },
        ];
        for case in &cases {
            check_context_decision_case(case);
        }
    }

    /// The project-start freshness gate over the probe seam: every row drives
    /// `freshness_gate_refusal` with `FreshnessGateSite::ProjectStart` over a
    /// probe-built `FreshnessSnapshot` (no filesystem, database or repository
    /// read), pinning Fresh proceeding, NotApplicable refused with the stale or
    /// missing line, Stale differing labels with the scan remedy present or
    /// omitted when `authored ingest` differs, and the terminal-cause vs
    /// retried waited/budget contention refusal lines.
    #[test]
    fn project_start_gate_verdict_and_refusal_over_probes() {
        for case in &gate_refusal_cases() {
            assert_eq!(
                freshness_gate_refusal(
                    case.snapshot.clone(),
                    FreshnessGateSite::ProjectStart,
                    case.project,
                ),
                case.project_start,
                "{}: project-start gate refusal",
                case.name
            );
        }
    }

    /// The plan-verify freshness gate over the probe seam: every row drives
    /// `freshness_gate_refusal` with `FreshnessGateSite::PlanVerify` over the
    /// same probe-built snapshots (no filesystem, database or repository read),
    /// pinning Fresh and NotApplicable proceeding, Stale differing labels with
    /// the scan remedy present or omitted when `authored ingest` differs, and
    /// the terminal-cause vs retried waited/budget contention refusal lines.
    #[test]
    fn plan_verify_gate_verdict_and_refusal_over_probes() {
        for case in &gate_refusal_cases() {
            assert_eq!(
                freshness_gate_refusal(
                    case.snapshot.clone(),
                    FreshnessGateSite::PlanVerify,
                    case.project,
                ),
                case.plan_verify,
                "{}: plan-verify gate refusal",
                case.name
            );
        }
    }
}
