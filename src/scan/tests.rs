use super::*;

mod unit {
    use super::*;

    /// A non-empty failed list returns the failed stream names in scan order,
    /// joined by ", ", even when successful runs are also present; both lists
    /// empty return `success`; a non-empty successful list with no failed
    /// streams returns `success: <names joined by ", ">`.
    #[test]
    fn scan_history_outcome_pins_failure_success_and_empty_outcomes() {
        assert_eq!(
            scan_history_outcome(
                &["go".to_string(), "ts".to_string()],
                &["rust".to_string(), "py".to_string()]
            ),
            "rust, py"
        );
        assert_eq!(scan_history_outcome(&[], &[]), "success");
        assert_eq!(
            scan_history_outcome(&["go".to_string(), "ts".to_string()], &[]),
            "success: go, ts"
        );
    }
}
