//! The change-set log's JSONL rendering.
//!
//! [`serialise_log`] turns the in-flight event log into its durable record: one
//! JSON object per event, one per line, newline-terminated, in ascending `seq`
//! order, and the events alone — never a folded stamp or feedback state. It is a
//! pure renderer: no I/O, no lock, no store read; the caller reads the seq-ordered
//! `(seq, event)` pairs from [`super::store`] and passes them in.

use serde::Serialize;

use super::event::StampEvent;

/// One rendered log line: the store-assigned sequence number beside the event's
/// own fields, e.g. `{"seq":1,"kind":"stamp-issued","sha":…,"name":…,"signer":…}`.
#[derive(Serialize)]
struct LogEntry<'a> {
    seq: u64,
    #[serde(flatten)]
    event: &'a StampEvent,
}

/// Renders `events`, in ascending `seq` order, as one JSON object per
/// newline-terminated line. No events render as the empty string.
pub fn serialise_log(events: &[(u64, StampEvent)]) -> String {
    let mut out = String::new();
    for (seq, event) in events {
        out.push_str(
            &serde_json::to_string(&LogEntry { seq: *seq, event })
                .expect("a stamp log event always serialises"),
        );
        out.push('\n');
    }
    out
}
