//! Per-phase scan timing (`domain.entity.phase-timing-report`,
//! `requirements.requirement.per-phase-timing-report`).
//!
//! `apg scan` measures four phases — **startup/overhead**, **frontend**,
//! **ingest-assembly**, **db-load** — and reports them first-class: a human
//! `[timing]` log line plus a machine-readable `[timing-json]` line, so
//! incremental gains can be measured against the recorded full-scan baseline.
//! On the one write-through scan path an unchanged tree spawns zero frontends
//! and still rebuilds `db.lbug` from the stored fact sets; a zero-target scan
//! prints no `frontend-skipped` marker and all four phase keys stay present.
//! The marker is appended to the human line only when a report's
//! `frontend_skipped` flag is set — a report parsed from a machine line whose
//! `frontend_skipped` was true; the one scan path never sets the flag.
//!
//! The four phase keys are always in the report (structurally, an array indexed
//! by [`Phase`]), so "a scan prints each phase's duration" holds on every path
//! and a reader never has to infer a missing phase.

use std::time::Duration;

/// The four scan phases, in canonical report order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Argument parsing, git state, version gate, layout, incremental
    /// preparation — everything before the first frontend spawn.
    Startup,
    /// The per-language frontend spawn loop.
    Frontend,
    /// Ingest + graph assembly: the ingestor passes and the `apg/layers` tree
    /// ingestion.
    IngestAssembly,
    /// The DB build: one full bulk load (parquet load files, `Database::new`,
    /// `create_schema`, `copy_from`) — the derived `db.lbug` alone, nothing
    /// exported.
    DbLoad,
}

impl Phase {
    /// Every phase, in report order.
    pub(crate) const ALL: [Phase; 4] = [
        Phase::Startup,
        Phase::Frontend,
        Phase::IngestAssembly,
        Phase::DbLoad,
    ];

    /// The stable report key used by both the human and machine lines.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Phase::Startup => "startup",
            Phase::Frontend => "frontend",
            Phase::IngestAssembly => "ingest-assembly",
            Phase::DbLoad => "db-load",
        }
    }

    fn index(self) -> usize {
        match self {
            Phase::Startup => 0,
            Phase::Frontend => 1,
            Phase::IngestAssembly => 2,
            Phase::DbLoad => 3,
        }
    }
}

/// The human report line's prefix.
pub(crate) const HUMAN_PREFIX: &str = "[timing]";

/// The machine-readable report line's prefix (the JSON object follows it).
pub const MACHINE_PREFIX: &str = "[timing-json] ";

/// The `frontend-skipped` marker appended to the human line only when the
/// report's `frontend_skipped` flag is set — a report parsed from a machine
/// line whose `frontend_skipped` was true; the one scan path never sets the
/// flag, so a zero-target scan prints no marker.
pub(crate) const FRONTEND_SKIPPED_MARKER: &str = "frontend-skipped";

/// A per-phase timing report for one scan. Every phase has a duration (zero
/// when it did no work). The `frontend-skipped` flag is set only for a report
/// parsed via [`TimingReport::from_machine_line`] whose `frontend_skipped`
/// field was true, and the one scan path never sets it — a zero-target scan
/// records the Frontend phase with all four keys present and leaves
/// `frontend_skipped` false (no `frontend-skipped` marker).
///
/// The frontend phase also carries one entry per frontend that ran — the
/// language id and that frontend's own elapsed spawn time — in the order the
/// caller recorded them. The machine line's derived `frontend_sum_ns` is their
/// aggregate; `frontend_ns` remains the phase-wall figure and is a distinct
/// number (below the per-frontend sum when more than one frontend runs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimingReport {
    durations: [Duration; 4],
    frontend_skipped: bool,
    /// One `(language id, elapsed)` entry per frontend that ran this scan, in
    /// the order recorded (a run-stable order once the caller canonicalises it).
    pub(crate) frontend_entries: Vec<(String, Duration)>,
}

impl TimingReport {
    pub(crate) fn new() -> TimingReport {
        TimingReport::default()
    }

    /// Records one phase's measured duration, replacing any previous value.
    pub(crate) fn record(&mut self, phase: Phase, elapsed: Duration) {
        self.durations[phase.index()] = elapsed;
    }

    /// Accumulates more time into a phase (the per-language frontends add up).
    pub(crate) fn add(&mut self, phase: Phase, elapsed: Duration) {
        self.durations[phase.index()] += elapsed;
    }

    /// The recorded duration of `phase`.
    pub(crate) fn duration(&self, phase: Phase) -> Duration {
        self.durations[phase.index()]
    }

    /// Sets the `frontend-skipped` flag on this report. The one scan path never
    /// calls this, so a zero-target scan leaves the flag false; the flag is
    /// set only by [`TimingReport::from_machine_line`] when a parsed machine
    /// line carried `frontend_skipped: true`.
    pub(crate) fn mark_frontend_skipped(&mut self) {
        self.frontend_skipped = true;
    }

    /// Returns the `frontend_skipped` flag parsed from a machine line's
    /// `frontend_skipped` field via [`TimingReport::from_machine_line`]; the
    /// one scan path never sets it.
    pub fn frontend_skipped(&self) -> bool {
        self.frontend_skipped
    }

    /// The human log line: `[timing] startup=<s>s frontend=<s>s
    /// ingest-assembly=<s>s db-load=<s>s`, with the `frontend-skipped` marker
    /// appended only when the report's `frontend_skipped` flag is set — a
    /// report parsed via [`TimingReport::from_machine_line`] whose
    /// `frontend_skipped` field was true; the one scan path never sets the
    /// flag, so a zero-target scan prints no marker. All four phase keys are
    /// always present.
    pub(crate) fn human_line(&self) -> String {
        let mut line = String::from(HUMAN_PREFIX);
        for phase in Phase::ALL {
            line.push(' ');
            line.push_str(phase.key());
            line.push('=');
            line.push_str(&format!("{:.3}s", self.duration(phase).as_secs_f64()));
        }
        if self.frontend_skipped() {
            line.push(' ');
            line.push_str(FRONTEND_SKIPPED_MARKER);
        }
        line
    }

    /// The machine-readable JSON line (prefixed by [`MACHINE_PREFIX`]). Durations
    /// are nanoseconds so the line round-trips exactly through
    /// [`TimingReport::from_machine_line`].
    ///
    /// Besides the four phase durations, the line carries `frontend_entries` —
    /// one `{language, elapsed_ns}` object per frontend that ran, in recorded
    /// order — and the derived `frontend_sum_ns`, their aggregate. `frontend_ns`
    /// stays the phase-wall figure (a distinct number, not the aggregate).
    pub(crate) fn machine_line(&self) -> String {
        let frontend_entries: Vec<serde_json::Value> = self
            .frontend_entries
            .iter()
            .map(|(language, elapsed)| {
                serde_json::json!({
                    "language": language,
                    "elapsed_ns": elapsed.as_nanos() as u64,
                })
            })
            .collect();
        let frontend_sum: Duration = self
            .frontend_entries
            .iter()
            .map(|(_, elapsed)| *elapsed)
            .sum();
        let json = serde_json::json!({
            "type": "scan_timing",
            "startup_ns": self.duration(Phase::Startup).as_nanos() as u64,
            "frontend_ns": self.duration(Phase::Frontend).as_nanos() as u64,
            "ingest_assembly_ns": self.duration(Phase::IngestAssembly).as_nanos() as u64,
            "db_load_ns": self.duration(Phase::DbLoad).as_nanos() as u64,
            "frontend_skipped": self.frontend_skipped(),
            "frontend_entries": frontend_entries,
            "frontend_sum_ns": frontend_sum.as_nanos() as u64,
        });
        format!("{MACHINE_PREFIX}{json}")
    }

    /// Parses a [`TimingReport::machine_line`] back into a report. Returns
    /// `None` for anything that is not a complete `scan_timing` object (so a
    /// malformed or foreign line is never mistaken for a report). The parser is
    /// the report model's reader and is exercised by the in-process round-trip
    /// tests and the real-scan acceptance test.
    ///
    /// `frontend_entries` is read back in its recorded order. Both it and the
    /// derived `frontend_sum_ns` are optional: a line written before they
    /// existed still parses (to an empty entry list, with the sum recomputed
    /// from the entries on emission rather than stored).
    pub fn from_machine_line(line: &str) -> Option<TimingReport> {
        let line = line.trim();
        let json = line.strip_prefix(MACHINE_PREFIX).unwrap_or(line);
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        if value.get("type")?.as_str()? != "scan_timing" {
            return None;
        }
        let mut report = TimingReport::new();
        for (phase, key) in [
            (Phase::Startup, "startup_ns"),
            (Phase::Frontend, "frontend_ns"),
            (Phase::IngestAssembly, "ingest_assembly_ns"),
            (Phase::DbLoad, "db_load_ns"),
        ] {
            report.record(phase, Duration::from_nanos(value.get(key)?.as_u64()?));
        }
        if value.get("frontend_skipped")?.as_bool()? {
            report.mark_frontend_skipped();
        }
        if let Some(entries) = value.get("frontend_entries") {
            for entry in entries.as_array()? {
                let language = entry.get("language")?.as_str()?.to_string();
                let elapsed = Duration::from_nanos(entry.get("elapsed_ns")?.as_u64()?);
                report.frontend_entries.push((language, elapsed));
            }
        }
        Some(report)
    }
}

/// The two phase durations [`crate::pipeline::run_pipeline_impl`] owns in the
/// full-store assembly and hands back to `cmd_scan` for the report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PipelineTimings {
    /// Ingest + graph assembly inside the pipeline.
    pub ingest_assembly: Duration,
    /// The DB build (one full bulk load) of the derived `db.lbug`.
    pub db_load: Duration,
}

#[cfg(test)]
mod tests;
