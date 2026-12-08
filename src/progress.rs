//! Live `apg scan` progress on stderr: the start line, one kind symbol per
//! node as it enters the graph, and the closing per-language/per-kind summary
//! carrying the symbol legend inline.
//!
//! Progress reaches stderr alone (never `apg-frontend.log`), and the whole
//! stream is gated on stderr being a terminal and the run carrying no
//! `--no-progress` flag.

use std::io::Write;

use crate::graph::NodeKind;

/// The five code kinds that stream progress — `(symbol, kind label)` — and the
/// inline legend the closing summary carries. Only these kinds emit: authored
/// layer, plan, and feedback nodes never do.
pub const KINDS: [(&str, &str); 5] = [
    ("🌍", "Language"),
    ("📦", "Module"),
    ("📄", "File"),
    ("🧱", "Struct"),
    ("⚙️", "Function"),
];

/// The [`KINDS`] position of a code node kind, or `None` for a kind that never
/// streams (authored layer, plan, and feedback nodes).
fn kind_index(kind: NodeKind) -> Option<usize> {
    Some(match kind {
        NodeKind::Language => 0,
        NodeKind::Module => 1,
        NodeKind::File => 2,
        NodeKind::Struct => 3,
        NodeKind::Function => 4,
        _ => return None,
    })
}

/// The symbol [`KINDS`] pairs with a code node kind, or `None` for a kind that
/// never streams.
pub fn symbol_for(kind: NodeKind) -> Option<&'static str> {
    kind_index(kind).map(|index| KINDS[index].0)
}

/// The line printed before the first node enters the graph.
pub const START_LINE: &str = "Scan running...";

/// One scan run's live progress: the resolved gate, the writer the stream
/// reaches, the per-kind tallies, and the per-language node tally the closing
/// summary reports.
///
/// The gate is the resolved terminal/flag decision, so every method is a no-op
/// while it is false and the caller never branches on it.
///
/// Per-node symbols are appended to an in-memory buffer and written to the
/// writer in one batch at the next flush point ([`Progress::start`], each
/// [`Progress::language`] boundary, [`Progress::summary`], and drop), so a scan
/// of many nodes costs one write per language segment instead of one write per
/// node while emitting the identical bytes in the identical order.
pub struct Progress<'a> {
    /// Whether the stream is enabled (stderr is a terminal and the run carries
    /// no `--no-progress` flag).
    gate: bool,
    /// Where the start line, the per-node symbols, and the summary go: stderr
    /// in a real scan, an in-memory buffer under test.
    out: &'a mut dyn Write,
    /// The node symbols admitted since the last flush, in emission order.
    pending: String,
    /// Per-kind tallies, indexed by the kind's position in [`KINDS`].
    counts: [usize; KINDS.len()],
    /// The per-language node tally, one `(language, node count)` entry per
    /// language in scan order.
    languages: Vec<(String, usize)>,
    /// The [`Self::languages`] bucket later node admissions count against: the
    /// language [`Progress::language`] last selected.
    current: Option<usize>,
}

impl<'a> Progress<'a> {
    /// One run's progress stream: the resolved gate and the writer every line
    /// reaches (stderr in a real scan, an in-memory buffer under test).
    pub fn new(gate: bool, out: &'a mut dyn Write) -> Self {
        Self {
            gate,
            out,
            pending: String::new(),
            counts: [0; KINDS.len()],
            languages: Vec::new(),
            current: None,
        }
    }

    /// Write the buffered node symbols to the writer in one batch and clear
    /// the buffer. The bytes are the ones [`Progress::node`] appended, in the
    /// same order, so the flush points only change how many writes carry them.
    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let _ = self.out.write_all(self.pending.as_bytes());
        self.pending.clear();
    }

    /// Print [`START_LINE`] before the first node enters the graph, flushing
    /// any buffered symbols first so the start line keeps its place. A no-op
    /// while the gate is off.
    pub fn start(&mut self) {
        if self.gate {
            self.flush();
            let _ = writeln!(self.out, "{START_LINE}");
        }
    }

    /// Record a scanned language: flush the symbols admitted under the previous
    /// language, establish its bucket in the closing per-language tally and make
    /// it the language subsequent `node` admissions count against. Re-selecting
    /// an already-recorded language keeps its position and running count. A
    /// no-op while the gate is off.
    pub fn language(&mut self, language: &str) {
        if !self.gate {
            return;
        }
        self.flush();
        let index = match self.languages.iter().position(|(name, _)| name == language) {
            Some(index) => index,
            None => {
                self.languages.push((language.to_string(), 0));
                self.languages.len() - 1
            }
        };
        self.current = Some(index);
    }

    /// Emit one admitted node: append its kind's symbol to the batch buffer,
    /// one increment of that kind's tally, and one increment of the current
    /// language's tally (none while [`Progress::language`] has selected no
    /// language). Kinds outside the five code kinds stream nothing. A no-op
    /// while the gate is off.
    pub fn node(&mut self, kind: NodeKind) {
        if !self.gate {
            return;
        }
        let Some(index) = kind_index(kind) else {
            return;
        };
        self.pending.push_str(KINDS[index].0);
        self.counts[index] += 1;
        if let Some(current) = self.current {
            self.languages[current].1 += 1;
        }
    }

    /// Print the closing summary on its own line: the [`KINDS`] legend with one
    /// node count per kind, then one count per scanned language (omitted when
    /// [`Progress::language`] recorded none). The buffered node symbols are
    /// flushed first, and a leading newline ends that trailing run of symbols,
    /// which [`Progress::node`] leaves unterminated. A no-op while the gate is
    /// off.
    pub fn summary(&mut self) {
        if !self.gate {
            return;
        }
        self.flush();
        let _ = writeln!(self.out);
        for (index, (symbol, label)) in KINDS.iter().enumerate() {
            let separator = if index == 0 { "" } else { ", " };
            let _ = write!(
                self.out,
                "{separator}{symbol} {label}: {}",
                self.counts[index]
            );
        }
        for (index, (language, count)) in self.languages.iter().enumerate() {
            let separator = if index == 0 { " | " } else { ", " };
            let _ = write!(self.out, "{separator}{language}: {count}");
        }
        let _ = writeln!(self.out);
    }
}

impl Drop for Progress<'_> {
    /// Flush the batch a caller left unflushed (a run with no summary, or an
    /// in-memory test that never reaches one), so dropping the emitter can
    /// never lose an admitted symbol.
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests;
