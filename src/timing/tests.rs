use super::*;

/// Parses a report's machine line into its JSON body for field-level
/// assertions (the round-trip itself goes through [`TimingReport`]).
fn machine_json(report: &TimingReport) -> serde_json::Value {
    let line = report.machine_line();
    let body = line
        .strip_prefix(MACHINE_PREFIX)
        .expect("the machine line carries the prefix");
    serde_json::from_str(body).expect("the machine line carries valid JSON")
}

mod unit {
    use super::*;

    /// All four phase durations are present on every report
    /// and the machine-readable line round-trips exactly.
    #[test]
    fn report_carries_all_four_phases_and_machine_line_round_trips() {
        let mut report = TimingReport::new();
        report.record(Phase::Startup, Duration::from_micros(1_234));
        report.record(Phase::Frontend, Duration::from_millis(9_001));
        report.record(Phase::IngestAssembly, Duration::from_micros(7));
        report.record(Phase::DbLoad, Duration::from_nanos(250));

        // Every phase key appears in the human line.
        let human = report.human_line();
        assert!(human.starts_with(HUMAN_PREFIX));
        for phase in Phase::ALL {
            assert!(
                human.contains(&format!("{}=", phase.key())),
                "the human line must carry {}: {human}",
                phase.key()
            );
        }

        // The machine line carries all four durations and round-trips.
        let machine = report.machine_line();
        assert!(machine.starts_with(MACHINE_PREFIX));
        let back = TimingReport::from_machine_line(&machine).expect("the line must parse");
        assert_eq!(back, report);
        for phase in Phase::ALL {
            assert_eq!(back.duration(phase), report.duration(phase));
        }
    }

    /// The `frontend-skipped` marker/flag round-trips through
    /// `TimingReport::from_machine_line`; the one scan path never sets it.
    #[test]
    fn frontend_skip_marker_sets_and_clears() {
        let mut report = TimingReport::new();
        assert!(!report.frontend_skipped());
        assert!(!report.human_line().contains(FRONTEND_SKIPPED_MARKER));

        report.mark_frontend_skipped();
        assert!(report.frontend_skipped());
        assert!(report.human_line().contains(FRONTEND_SKIPPED_MARKER));
        let back = TimingReport::from_machine_line(&report.machine_line()).unwrap();
        assert!(back.frontend_skipped(), "the flag must round-trip");
        assert_eq!(back, report);

        // A normal scan (a fresh report) has no marker.
        assert!(!TimingReport::new().frontend_skipped());
    }

    /// `add` accumulates a phase (the per-language frontends add up) and the
    /// parser rejects anything that is not a complete timing line.
    #[test]
    fn add_accumulates_and_incomplete_lines_are_rejected() {
        let mut report = TimingReport::new();
        report.add(Phase::Frontend, Duration::from_millis(10));
        report.add(Phase::Frontend, Duration::from_millis(5));
        assert_eq!(report.duration(Phase::Frontend), Duration::from_millis(15));

        assert!(TimingReport::from_machine_line("[timing] startup=0.000s").is_none());
        assert!(
            TimingReport::from_machine_line(r#"[timing-json] {"type":"scan_timing"}"#).is_none(),
            "missing phase durations must not parse"
        );
    }

    /// Each per-frontend entry carries its own language id and elapsed
    /// duration; the machine line round-trips the list in recorded order.
    #[test]
    fn frontend_entries_carry_each_duration_and_round_trip() {
        let mut report = TimingReport::new();
        report.frontend_entries = vec![
            ("go".to_string(), Duration::from_millis(7)),
            ("ts".to_string(), Duration::from_micros(2_500)),
            ("rust".to_string(), Duration::from_nanos(42)),
        ];

        let back = TimingReport::from_machine_line(&report.machine_line()).unwrap();
        assert_eq!(
            back.frontend_entries,
            vec![
                ("go".to_string(), Duration::from_millis(7)),
                ("ts".to_string(), Duration::from_micros(2_500)),
                ("rust".to_string(), Duration::from_nanos(42)),
            ],
            "each (language, duration) pair must round-trip individually in order"
        );
    }

    /// The emitted `frontend_sum_ns` is exactly the sum of the entries'
    /// `elapsed_ns` (`0` for an empty entry list).
    #[test]
    fn frontend_sum_is_the_entries_sum() {
        let mut report = TimingReport::new();
        report.frontend_entries = vec![
            ("go".to_string(), Duration::from_millis(7)),
            ("ts".to_string(), Duration::from_millis(3)),
        ];
        assert_eq!(
            machine_json(&report)["frontend_sum_ns"].as_u64().unwrap(),
            10_000_000,
            "the aggregate is the sum of the entry durations"
        );
        assert_eq!(
            machine_json(&TimingReport::new())["frontend_sum_ns"]
                .as_u64()
                .unwrap(),
            0,
            "no entries sum to zero"
        );
    }

    /// A report carrying entries round-trips through the machine line, and an
    /// old line without `frontend_entries`/`frontend_sum_ns` still parses to an
    /// empty entry list.
    #[test]
    fn machine_line_round_trips_entries_and_reads_old_lines() {
        let mut report = TimingReport::new();
        report.record(Phase::Startup, Duration::from_micros(5));
        report.record(Phase::Frontend, Duration::from_millis(20));
        report.record(Phase::IngestAssembly, Duration::from_micros(9));
        report.record(Phase::DbLoad, Duration::from_nanos(11));
        report.frontend_entries = vec![
            ("go".to_string(), Duration::from_millis(7)),
            ("ts".to_string(), Duration::from_millis(3)),
        ];

        let back = TimingReport::from_machine_line(&report.machine_line()).unwrap();
        assert_eq!(back, report, "entries and phase durations must round-trip");

        let old = r#"[timing-json] {"type":"scan_timing","startup_ns":0,"frontend_ns":0,"ingest_assembly_ns":0,"db_load_ns":0,"frontend_skipped":false}"#;
        let old_report = TimingReport::from_machine_line(old)
            .expect("a line written before the entry keys must still parse");
        assert!(old_report.frontend_entries.is_empty());
    }

    /// `frontend_ns` stays the phase-wall figure, not the entries' aggregate.
    #[test]
    fn frontend_ns_stays_the_phase_wall_figure() {
        let mut report = TimingReport::new();
        report.record(Phase::Frontend, Duration::from_millis(20));
        report.frontend_entries = vec![
            ("go".to_string(), Duration::from_millis(7)),
            ("ts".to_string(), Duration::from_millis(3)),
        ];

        let json = machine_json(&report);
        let frontend_ns = json["frontend_ns"].as_u64().unwrap();
        let sum_ns = json["frontend_sum_ns"].as_u64().unwrap();
        assert_eq!(frontend_ns, 20_000_000, "frontend_ns is the phase wall");
        assert_ne!(
            frontend_ns, sum_ns,
            "frontend_ns must not be the entries' sum"
        );

        let back = TimingReport::from_machine_line(&report.machine_line()).unwrap();
        assert_eq!(back.duration(Phase::Frontend), Duration::from_millis(20));
    }
}
