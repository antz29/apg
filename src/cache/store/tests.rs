//! Unit-tier tests for the fact store's in-memory surface.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

/// Assertions over the declared schema, the format predicate and the
/// writer-wait/contention reporting.
mod unit {
    use super::*;

    #[test]
    fn the_declared_table_set_is_the_named_schema() {
        let mut declared = table_names();
        declared.sort_unstable();
        let expected = vec![
            "language_facts",
            "language_identity_bases",
            "language_records",
            "meta",
            "scan_history",
        ];
        assert_eq!(declared, expected);
        assert_eq!(declared.len(), 5);
    }

    #[test]
    fn a_missing_or_other_format_needs_a_rebuild() {
        assert!(format_needs_rebuild(None));
        assert!(!format_needs_rebuild(Some(FACTS_FORMAT_VERSION)));
        assert!(format_needs_rebuild(Some(FACTS_FORMAT_VERSION + 1)));
    }

    #[test]
    fn the_writer_wait_budget_bounds_the_retry_loop() {
        assert_eq!(WRITER_WAIT_BUDGET, Duration::from_secs(30));
        assert!(WRITER_WAIT_POLL > Duration::ZERO);
        assert!(WRITER_WAIT_POLL < WRITER_WAIT_BUDGET);
        assert!(
            WRITER_WAIT_BUDGET.as_millis() / WRITER_WAIT_POLL.as_millis() >= 2,
            "the loop must retry more than once inside its budget"
        );
        assert!(!writer_wait_exhausted(
            WRITER_WAIT_BUDGET - WRITER_WAIT_POLL
        ));
        assert!(writer_wait_exhausted(WRITER_WAIT_BUDGET));
        assert!(writer_wait_exhausted(WRITER_WAIT_BUDGET * 2));
    }

    #[test]
    fn the_writer_wait_budget_boundary_is_inclusive() {
        assert!(!writer_wait_exhausted(
            WRITER_WAIT_BUDGET - Duration::from_millis(1)
        ));
        assert!(writer_wait_exhausted(WRITER_WAIT_BUDGET));
        assert!(writer_wait_exhausted(
            WRITER_WAIT_BUDGET + Duration::from_millis(1)
        ));
    }

    #[test]
    fn the_lock_path_is_the_facts_lock_sibling_of_the_database() {
        assert_eq!(
            lock_path(Path::new("/root/apg/facts.db")),
            PathBuf::from("/root/apg/facts.lock")
        );
        assert_eq!(LOCK_FILE, "facts.lock");
        // Any database name in the directory maps to the one `facts.lock`
        // gate beside it.
        assert_eq!(
            lock_path(Path::new("/root/apg/store.db")),
            PathBuf::from("/root/apg/facts.lock")
        );
        assert_eq!(
            lock_path(Path::new("facts.db")),
            PathBuf::from("facts.lock")
        );
    }

    #[test]
    fn the_contention_error_names_the_path_the_contention_and_the_wait() {
        let message =
            contention_error(Path::new("/x/facts.db"), Duration::from_secs(30)).to_string();
        assert!(
            message.contains("/x/facts.db"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("held by another writer"),
            "unexpected error: {message}"
        );
        assert!(message.contains("30s"), "unexpected error: {message}");
        assert!(
            message.contains("write lock"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn the_contention_error_is_typed_while_an_ordinary_failure_is_not() {
        let err = contention_error(Path::new("/root/apg/facts.db"), Duration::from_secs(30));
        assert!(is_contention(&err), "the named contention must be typed");
        let contention = err
            .downcast_ref::<Contention>()
            .expect("the contention error downcasts to `Contention`");
        assert_eq!(contention.path, PathBuf::from("/root/apg/facts.db"));
        assert_eq!(contention.waited, Duration::from_secs(30));
        assert!(
            err.to_string()
                .contains(&format!("budget {WRITER_WAIT_BUDGET:?}")),
            "the message must name the budget"
        );
        assert!(
            !is_contention(&anyhow::anyhow!("an ordinary store failure")),
            "an ordinary failure must not read as contention"
        );
    }
}
