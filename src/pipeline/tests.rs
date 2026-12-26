//! Unit tests for the pipeline module.

use super::*;

/// Pure-in-memory unit tests for the pipeline's decision helpers.
mod unit {
    use super::*;

    /// The whole-base-scope decision is a pure table over the re-emitted file
    /// scope and the base's file count: a non-empty scope at least as large as
    /// the base takes the full-load fallback, a smaller or empty scope splices.
    #[test]
    fn whole_base_scope_decision_table() {
        let cases: &[(&[&str], usize, bool)] = &[
            // Empty scope always splices, whatever the base count.
            (&[], 0, false),
            (&[], 3, false),
            // A non-empty scope at least as large as the base takes the full load.
            (&["a.rs"], 0, true),
            (&["a.rs"], 1, true),
            (&["a.rs", "b.rs"], 1, true),
            (&["a.rs", "b.rs"], 2, true),
            (&["a.rs", "b.rs", "c.rs", "d.rs"], 4, true),
            // A scope smaller than the base splices, including one just below it.
            (&["a.rs"], 2, false),
            (&["a.rs", "b.rs"], 3, false),
            (&["a.rs", "b.rs", "c.rs"], 4, false),
        ];
        for &(names, base_file_count, expected) in cases {
            let scope: BTreeSet<String> = names.iter().map(|name| (*name).to_string()).collect();
            assert_eq!(
                whole_base_scope_takes_full_load(&scope, base_file_count),
                expected,
                "scope={names:?}, base_file_count={base_file_count}",
            );
        }
    }
}
