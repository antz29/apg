//! Unit tests for the `apg backlog` read-flag parser.

use super::*;

mod unit {
    use super::*;

    #[test]
    fn parse_read_flags_decision_table() {
        let cases: &[(&[&str], Result<bool, &str>)] = &[
            (&[], Ok(false)),
            (&["--full"], Ok(true)),
            (&["--full", "--full"], Ok(true)),
            (&["--full=true"], Err("--full takes no value")),
            (&["--full="], Err("--full takes no value")),
            (&["extra"], Err("unexpected argument `extra`")),
            (&["--full", "extra"], Err("unexpected argument `extra`")),
        ];
        for (input, expected) in cases {
            let args: Vec<String> = input.iter().map(|s| s.to_string()).collect();
            let got = parse_read_flags(&args);
            match expected {
                Ok(expected_full) => {
                    assert_eq!(got.as_ref().ok(), Some(expected_full), "input {input:?}");
                }
                Err(expected_msg) => {
                    let err = got.expect_err("expected a refusal");
                    assert_eq!(err.to_string(), *expected_msg, "input {input:?}");
                }
            }
        }
    }
}
