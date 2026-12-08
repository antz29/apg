use std::cell::RefCell;
use std::rc::Rc;

use super::*;

/// Drive a `Progress` over an in-memory writer and return everything it
/// emitted as text.
fn render(gate: bool, run: impl FnOnce(&mut Progress<'_>)) -> String {
    let mut out = Vec::new();
    {
        let mut progress = Progress::new(gate, &mut out);
        run(&mut progress);
    }
    String::from_utf8(out).expect("progress output is UTF-8")
}

/// An in-memory writer that records every `write` call separately, so a test
/// can observe both the bytes emitted and how many writes carried them.
/// Cloning shares the record, letting a test read what `Progress` holds mutably.
#[derive(Clone, Default)]
struct RecordingSink(Rc<RefCell<Vec<Vec<u8>>>>);

impl RecordingSink {
    /// One entry per `write` call, in emission order.
    fn writes(&self) -> Vec<Vec<u8>> {
        self.0.borrow().clone()
    }
}

impl std::io::Write for RecordingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().push(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

mod unit {
    use super::*;

    #[test]
    fn symbol_maps_each_code_kind_and_rejects_others() {
        for (kind, symbol) in [
            (NodeKind::Language, "🌍"),
            (NodeKind::Module, "📦"),
            (NodeKind::File, "📄"),
            (NodeKind::Struct, "🧱"),
            (NodeKind::Function, "⚙️"),
        ] {
            assert_eq!(symbol_for(kind), Some(symbol), "{kind:?}");
        }
        for kind in [
            NodeKind::UnresolvedTarget,
            NodeKind::Requirement,
            NodeKind::Note,
            NodeKind::Feedback,
            NodeKind::Plan,
            NodeKind::PlanPhase,
            NodeKind::Task,
            NodeKind::Scan,
        ] {
            assert_eq!(symbol_for(kind), None, "{kind:?}");
        }
    }

    #[test]
    fn start_emits_the_start_line() {
        assert_eq!(
            render(true, |progress| progress.start()),
            "Scan running...\n"
        );
    }

    #[test]
    fn node_emits_one_symbol_per_code_kind_and_nothing_else() {
        let rendered = render(true, |progress| {
            progress.node(NodeKind::Module);
            progress.node(NodeKind::Module);
            progress.node(NodeKind::Function);
            progress.node(NodeKind::Requirement);
        });
        assert_eq!(rendered, "📦📦⚙️");
    }

    #[test]
    fn summary_tallies_each_kind_and_carries_the_legend() {
        let rendered = render(true, |progress| {
            progress.node(NodeKind::Language);
            progress.node(NodeKind::Module);
            progress.node(NodeKind::Module);
            for _ in 0..3 {
                progress.node(NodeKind::File);
            }
            for _ in 0..4 {
                progress.node(NodeKind::Struct);
            }
            for _ in 0..5 {
                progress.node(NodeKind::Function);
            }
            progress.summary();
        });
        assert_eq!(
            rendered,
            "🌍📦📦📄📄📄🧱🧱🧱🧱⚙️⚙️⚙️⚙️⚙️\n🌍 Language: 1, 📦 Module: 2, 📄 File: 3, 🧱 Struct: 4, ⚙️ Function: 5\n"
        );
    }

    #[test]
    fn summary_tallies_each_language_in_scan_order() {
        let rendered = render(true, |progress| {
            progress.language("rust");
            progress.node(NodeKind::Module);
            progress.node(NodeKind::Module);
            progress.node(NodeKind::File);
            progress.language("go");
            progress.node(NodeKind::Module);
            progress.language("rust");
            progress.node(NodeKind::Function);
            progress.summary();
        });
        assert_eq!(
            rendered,
            "📦📦📄📦⚙️\n🌍 Language: 0, 📦 Module: 3, 📄 File: 1, 🧱 Struct: 0, ⚙️ Function: 1 | rust: 4, go: 1\n"
        );
    }

    #[test]
    fn disabled_progress_emits_nothing() {
        let rendered = render(false, |progress| {
            progress.start();
            progress.language("rust");
            progress.node(NodeKind::Function);
            progress.summary();
        });
        assert!(rendered.is_empty(), "{rendered:?}");
    }

    #[test]
    fn node_buffers_symbols_until_a_flush_boundary() {
        let sink = RecordingSink::default();
        let mut out = sink.clone();
        let mut progress = Progress::new(true, &mut out);
        progress.node(NodeKind::Module);
        progress.node(NodeKind::File);
        assert!(sink.writes().is_empty(), "a node wrote before a boundary");
        progress.language("go");
        assert_eq!(sink.writes(), vec!["📦📄".as_bytes().to_vec()]);
        progress.node(NodeKind::Struct);
        assert_eq!(
            sink.writes().len(),
            1,
            "a node wrote after a boundary, before the next one"
        );
    }

    #[test]
    fn batched_bytes_equal_the_per_node_symbol_stream() {
        let sink = RecordingSink::default();
        let mut out = sink.clone();
        {
            let mut progress = Progress::new(true, &mut out);
            progress.node(NodeKind::Language);
            progress.node(NodeKind::Module);
            progress.language("go");
            progress.node(NodeKind::File);
            progress.node(NodeKind::Struct);
            progress.language("rust");
            progress.node(NodeKind::Function);
        }
        let bytes = sink.writes().concat();
        assert_eq!(String::from_utf8(bytes).unwrap(), "🌍📦📄🧱⚙️");
    }

    #[test]
    fn one_write_per_language_boundary() {
        let sink = RecordingSink::default();
        let mut out = sink.clone();
        {
            let mut progress = Progress::new(true, &mut out);
            for _ in 0..5 {
                progress.node(NodeKind::Module);
            }
            progress.language("go");
            for _ in 0..4 {
                progress.node(NodeKind::File);
            }
            progress.language("rust");
        }
        assert_eq!(
            sink.writes(),
            vec![
                "📦📦📦📦📦".as_bytes().to_vec(),
                "📄📄📄📄".as_bytes().to_vec(),
            ]
        );
    }

    #[test]
    fn drop_flushes_pending_symbols() {
        let sink = RecordingSink::default();
        let mut out = sink.clone();
        {
            let mut progress = Progress::new(true, &mut out);
            progress.node(NodeKind::Struct);
            progress.node(NodeKind::Struct);
            assert!(sink.writes().is_empty(), "nodes wrote before drop");
        }
        assert_eq!(sink.writes(), vec!["🧱🧱".as_bytes().to_vec()]);
    }

    #[test]
    fn start_and_summary_flush_their_pending_symbols() {
        let sink = RecordingSink::default();
        let mut out = sink.clone();
        {
            let mut progress = Progress::new(true, &mut out);
            progress.node(NodeKind::Module);
            progress.start();
            progress.node(NodeKind::Function);
            progress.summary();
        }
        let text = String::from_utf8(sink.writes().concat()).unwrap();
        assert!(text.starts_with("📦Scan running...\n"), "{text:?}");
        assert!(text.contains("⚙️\n🌍 Language:"), "{text:?}");
    }

    #[test]
    fn disabled_progress_buffers_and_writes_nothing() {
        let sink = RecordingSink::default();
        let mut out = sink.clone();
        {
            let mut progress = Progress::new(false, &mut out);
            progress.start();
            progress.language("rust");
            progress.node(NodeKind::Function);
            progress.summary();
        }
        assert!(sink.writes().is_empty(), "{:?}", sink.writes());
    }
}
