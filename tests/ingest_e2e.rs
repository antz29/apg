mod common;

use apg::classify::gitignore::Gitignore;
use apg::graph::{Graph, NodeKind};
use apg::ingest::*;
use apg::layers::NodeProperties;
use apg::schema::{Record, SCAN_HEAD};
use apg::testutil::{CodeGraphSnapshot, EdgeRow, NodeRow, fixture_db_config, schema_db_at};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn srec(id: &str, parent: &str, name: &str, path: &str) -> Record {
    Record::Struct {
        id: id.to_string(),
        parent: parent.to_string(),
        name: name.to_string(),
        path: path.to_string(),
        start: 0,
        end: 1,
        start_line: 1,
        end_line: 1,
    }
}

fn frec(id: &str, parent: &str, name: &str, path: &str) -> Record {
    Record::Function {
        id: id.to_string(),
        parent: parent.to_string(),
        name: name.to_string(),
        params: vec![],
        file: path.to_string(),
        path: path.to_string(),
        start: 0,
        end: 1,
        start_line: 1,
        end_line: 1,
    }
}

fn file_rec(path: &str, parent: &str, end_line: u32) -> Record {
    Record::File {
        path: path.to_string(),
        parent: parent.to_string(),
        start_line: 1,
        end_line,
    }
}

/// A fresh scratch directory for one test's fact store / database files.
fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("apg-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes one stream's record and standard fact set into the shared fact store
/// through the same write-through `replace_language` entry the scan driver
/// uses, so the store-backed assembly reads it back exactly as after a scan.
fn write_stream(store: &apg::cache::FactStore, language: &str, facts: &[Record]) {
    let record = apg::cache::LanguageRecord {
        apg_version: env!("CARGO_PKG_VERSION").to_string(),
        scanner_version: "test".to_string(),
        git_sha: String::new(),
        config_digest: String::new(),
        scanned_at: "2026-01-01T00:00:00Z".to_string(),
        file_map: BTreeMap::new(),
        trigger_map: BTreeMap::new(),
    };
    store.replace_language(language, &record, facts).unwrap();
}

// -----------------------------------------------------------------------
// Real-DB oracle readers (phase-03 task-9). Non-#[test] harness helpers, so
// they live at the `mod tests` root and are shared by the whole module.
// -----------------------------------------------------------------------

/// Runs `query` against a DB file opened read-only and returns every row's
/// cells as strings (empty when the DB cannot be opened/queried).
fn db_rows(path: &Path, query: &str) -> Vec<Vec<String>> {
    let db = lbug::Database::new(path, fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let rows = conn
        .query(query)
        .map(|r| {
            r.map(|row| row.iter().map(|v| v.to_string()).collect::<Vec<String>>())
                .collect::<Vec<Vec<String>>>()
        })
        .unwrap_or_default();
    drop(conn);
    drop(db);
    rows
}

/// Every table's row count in a DB file opened read-only — the per-label
/// NODE counts AND the per-rel-type COUNTS in one map (`show_tables()`
/// enumerates both node and REL tables).
fn db_table_counts(path: &Path) -> std::collections::BTreeMap<String, i64> {
    let mut out = std::collections::BTreeMap::new();
    let tables = db_rows(path, "CALL show_tables() RETURN name, type");
    for row in tables {
        let table = row.first().cloned().unwrap_or_default();
        let kind = row.get(1).cloned().unwrap_or_default();
        let q = if kind == "REL" {
            format!("MATCH ()-[r:{table}]->() RETURN count(*)")
        } else {
            format!("MATCH (n:{table}) RETURN count(*)")
        };
        let n = db_rows(path, &q)
            .first()
            .and_then(|r| r.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(-1);
        out.insert(table, n);
    }
    out
}

/// The `UnresolvedTarget` rows of a DB file as `(fqn, category)`.
fn db_unresolved_rows(path: &Path) -> std::collections::BTreeSet<(String, String)> {
    db_rows(path, "MATCH (n:UnresolvedTarget) RETURN n.fqn, n.category")
        .into_iter()
        .map(|r| {
            (
                r.first().cloned().unwrap_or_default(),
                r.get(1).cloned().unwrap_or_default(),
            )
        })
        .collect()
}

/// The `RETURN` projection of one code node table's full row — identity,
/// location where the model has one, classification, and the `status` flag a
/// planned row carries until it is realized.
fn code_table_projection(label: &str) -> &'static str {
    match label {
        "Module" => "n.fqn, n.status",
        "File" => "n.fqn, n.start_line, n.end_line, n.code_type, n.status",
        _ => "n.fqn, n.path, n.start, n.`end`, n.start_line, n.end_line, n.code_type, n.status",
    }
}

/// Every row of the four code node tables as a per-table row set — the
/// row-set half of the database oracle (codes are the rows a full rebuild and
/// a splice must agree on; `Language` is scaffolding and is scoped out).
fn db_code_rows(path: &Path) -> std::collections::BTreeMap<String, BTreeSet<Vec<String>>> {
    ["Module", "File", "Struct", "Function"]
        .into_iter()
        .map(|label| {
            let rows = db_rows(
                path,
                &format!("MATCH (n:{label}) RETURN {}", code_table_projection(label)),
            )
            .into_iter()
            .collect();
            (label.to_string(), rows)
        })
        .collect()
}

/// One code node table's row for `fqn`, asserted to exist exactly once — the
/// realized-row half of the database oracle.
fn db_node_row(path: &Path, label: &str, fqn: &str) -> Vec<String> {
    let rows = db_rows(
        path,
        &format!(
            "MATCH (n:{label} {{fqn: '{fqn}'}}) RETURN {}",
            code_table_projection(label)
        ),
    );
    assert_eq!(
        rows.len(),
        1,
        "exactly one {label} row for `{fqn}` in {}",
        path.display()
    );
    rows.into_iter().next().unwrap()
}

/// The `Contains` edges between two code labels as `(from, to)` pairs — the
/// incident-edge half of the database oracle.
fn db_contains_pairs(path: &Path, from: &str, to: &str) -> BTreeSet<Vec<String>> {
    db_rows(
        path,
        &format!("MATCH (a:{from})-[:Contains]->(b:{to}) RETURN a.fqn, b.fqn"),
    )
    .into_iter()
    .collect()
}

/// Every `Language` root row of a DB file as `{fqn}` — the scaffolding rows a
/// skipped language's replay must reproduce exactly.
fn db_language_rows(path: &Path) -> BTreeSet<Vec<String>> {
    db_rows(path, "MATCH (n:Language) RETURN n.fqn")
        .into_iter()
        .collect()
}

/// Every containment edge of a DB file as `(from label, from fqn, to label,
/// to fqn)` — the WHOLE `Contains` set, so a replayed language root or module
/// edge cannot go unnoticed.
fn db_containment_rows(path: &Path) -> BTreeSet<Vec<String>> {
    db_rows(
        path,
        "MATCH (a)-[:Contains]->(b) RETURN label(a), a.fqn, label(b), b.fqn",
    )
    .into_iter()
    .collect()
}

/// Bulk-loads `graph` into a real on-disk `db.lbug` at `path`: the schema half
/// is the process [`schema_db_at`] template copy (not a per-call
/// `create_schema`), and the data half is the same `build_load_files +
/// copy_from` full load the scan path uses — the database, not the JSONL
/// export, is the oracle.
fn build_db(path: &Path, graph: &apg::graph::Graph) {
    let ldir = path.parent().unwrap().join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    apg::load::build_load_files(graph, &ldir).unwrap();
    let db = schema_db_at(path);
    let conn = lbug::Connection::new(&db).unwrap();
    apg::load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);
}

/// Writes a small spine fixture tree under `<root>/layers/…`: a service
/// `driven-by` a requirement, a component `realises` the service and is
/// `implemented-by` the fixture's scanned `Store` struct. Fully paired in/out
/// halves, so `layers::ingest_tree` validates it.
fn write_fixture_spec_tree(root: &Path) {
    let mut req = apg::testutil::node("requirements", "requirement", "place-order");
    req.in_edges.push(apg::testutil::in_edge(
        "driven-by",
        "domain.service.checkout",
    ));
    let mut svc = apg::testutil::node("domain", "service", "checkout");
    svc.out.push(apg::testutil::out_edge(
        "driven-by",
        "requirements.requirement.place-order",
    ));
    svc.in_edges.push(apg::testutil::in_edge(
        "realises",
        "solution.component.payments",
    ));
    let mut comp = apg::testutil::node("solution", "component", "payments");
    comp.out.push(apg::testutil::out_edge(
        "realises",
        "domain.service.checkout",
    ));
    comp.out.push(apg::testutil::out_edge(
        "implemented-by",
        "go.fixture.mod.Store",
    ));
    for n in [req, svc, comp] {
        apg::layers::write_node(root, &n).unwrap();
    }
}

/// The code-graph parity snapshot of an in-memory [`Graph`]: the five code node
/// tables and the five code rel tables [`apg::testutil::read_code_graph_snapshot`]
/// reads, built from the graph's own sets (so the two ingest paths compare under
/// the same oracle without a database round-trip). A rel row's `properties`
/// column is the graph's stored `NodeProperties`, canonicalised by the
/// comparator.
fn code_snapshot(graph: &Graph) -> CodeGraphSnapshot {
    let nodes = graph
        .nodes
        .iter()
        .filter_map(|(fqn, node)| {
            let label = match node.kind {
                NodeKind::Module => "Module",
                NodeKind::File => "File",
                NodeKind::Struct => "Struct",
                NodeKind::Function => "Function",
                NodeKind::UnresolvedTarget => "UnresolvedTarget",
                _ => return None,
            };
            Some(NodeRow::new(label, fqn.clone()))
        })
        .collect();
    let mut edges = Vec::new();
    let properties = |kind: &'static str, from: &str, to: &str| {
        graph
            .edge_properties
            .get(&(kind, from.to_string(), to.to_string()))
            .map(apg::layers::properties_json)
    };
    for (from, to) in &graph.contains {
        let mut edge = EdgeRow::new(from.clone(), "Contains", to.clone());
        edge.properties = properties("contains", from, to);
        edges.push(edge);
    }
    for (from, to) in &graph.calls {
        let mut edge = EdgeRow::new(from.clone(), "Calls", to.clone());
        edge.properties = properties("calls", from, to);
        edges.push(edge);
    }
    for (from, to) in &graph.uses {
        let mut edge = EdgeRow::new(from.clone(), "Uses", to.clone());
        edge.properties = properties("uses", from, to);
        edges.push(edge);
    }
    for (from, to, target_type) in &graph.unresolved_calls {
        let mut edge = EdgeRow::new(from.clone(), "UnresolvedCall", to.clone());
        edge.target_type = Some(target_type.clone());
        edges.push(edge);
    }
    for (from, to) in &graph.unresolved_uses {
        edges.push(EdgeRow::new(from.clone(), "UnresolvedUse", to.clone()));
    }
    CodeGraphSnapshot::new(nodes, edges)
}

/// A one-shot scanner record stream whose `next()` yields are counted and whose
/// single `IntoIterator` claim is observable: a second consumption of the same
/// stream panics, and the caller compares the yield count to the known length.
struct CountingRecords {
    records: Vec<Record>,
    yields: std::rc::Rc<std::cell::Cell<usize>>,
    claimed: std::rc::Rc<std::cell::Cell<bool>>,
}

struct CountingIter {
    inner: std::vec::IntoIter<Record>,
    yields: std::rc::Rc<std::cell::Cell<usize>>,
}

impl Iterator for CountingIter {
    type Item = Record;

    fn next(&mut self) -> Option<Record> {
        let next = self.inner.next();
        if next.is_some() {
            self.yields.set(self.yields.get() + 1);
        }
        next
    }
}

impl IntoIterator for CountingRecords {
    type Item = Record;
    type IntoIter = CountingIter;

    fn into_iter(self) -> CountingIter {
        assert!(
            !self.claimed.replace(true),
            "the scanner stream was consumed more than once"
        );
        CountingIter {
            inner: self.records.into_iter(),
            yields: self.yields,
        }
    }
}

/// e2e tier -- real I/O: these tests drive `ingest` and the store-backed
/// `ingest_with_tail`, whose `ingest_records` spools to `std::env::temp_dir()`
/// (several also stage real temp dirs / fact stores of their own). Each is
/// `#[ignore]`d, so a plain `cargo test` never runs one; the only entry point
/// is the named guard `cargo test-e2e` (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    // The empty-base (`None`) render passes each scanner path through verbatim,
    // so the cross-source duplicate must name both contributing paths.
    #[should_panic(expected = "FQN collision: `go.pkg.A` claimed by both `/x/a.go` and `/x/b.go`")]
    fn duplicate_fqn_panics() {
        let records = vec![
            Record::Module {
                fqn: "pkg".to_string(),
            },
            srec("n1", "pkg", "A", "/x/a.go"),
            srec("n2", "pkg", "A", "/x/b.go"),
        ];
        ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn module_shadowed_by_type_does_not_panic() {
        // Java permits a package `org.pkg.A` and a class `org.pkg.A` to coexist.
        // The type wins; the shadowed module is dropped and its Module→File edge
        // pruned (the File node stays, containing the units declared in it),
        // while unrelated modules, files, and edges survive.
        let records = vec![
            Record::Module {
                fqn: "org.pkg".to_string(),
            },
            Record::Module {
                fqn: "org.pkg.A".to_string(),
            },
            Record::Module {
                fqn: "org.pkg.A.deep".to_string(),
            },
            srec("n1", "org.pkg", "A", "/x/A.java"),
            srec("n2", "org.pkg.A.deep", "B", "/y/B.java"),
            file_rec("/x/A.java", "org.pkg", 30),
            file_rec("/y/B.java", "org.pkg.A.deep", 40),
            Record::Contains {
                from: "org.pkg".to_string(),
                to: "org.pkg.A".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "org.pkg.A".to_string(),
                to: "org.pkg.A.deep".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "java",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        assert_eq!(report.shadowed_modules, 1);
        // PHASE_09: the module/type collision is at the ROOTED FQN — every
        // module is rooted under its `lang_switch` id (`java.`); the class
        // survives with its rooted canonical FQN.
        assert!(graph.nodes.contains_key("java.org.pkg.A"));
        assert_eq!(graph.nodes["java.org.pkg.A"].kind, NodeKind::Struct);
        // The parent package and the package nested under the shadowed name
        // survive; the shadowed package itself is not present.
        assert!(graph.nodes.contains_key("java.org.pkg"));
        assert!(graph.nodes.contains_key("java.org.pkg.A.deep"));
        assert!(graph.nodes.contains_key("java.org.pkg.A.deep.B"));
        // Files survive (their FQNs are absolute paths, never rooted) with
        // their own module·file·unit containment chains.
        assert!(graph.nodes.contains_key("/x/A.java"));
        assert!(graph.nodes.contains_key("/y/B.java"));
        assert_eq!(graph.nodes["/x/A.java"].kind, NodeKind::File);
        assert!(
            graph
                .contains
                .contains(&("java.org.pkg".to_string(), "/x/A.java".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.org.pkg.A".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("java.org.pkg.A.deep".to_string(), "/y/B.java".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/y/B.java".to_string(), "java.org.pkg.A.deep.B".to_string()))
        );
        // But the shadowed package is not a parent: its Module→File edge and the
        // package chain through it are pruned.
        assert!(
            !graph
                .contains
                .contains(&("java.org.pkg.A".to_string(), "/x/A.java".to_string()))
        );
        assert!(!graph.contains.contains(&(
            "java.org.pkg.A".to_string(),
            "java.org.pkg.A.deep".to_string()
        )));
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn function_shadowed_by_struct_does_not_panic() {
        // A class in a shadowed package (`p.A.test` in package `p.A`) renders
        // the same FQN as a method of the class `p.A`; the struct wins and the
        // function is dropped. Function-vs-function still panics.
        let records = vec![
            Record::Module {
                fqn: "p".to_string(),
            },
            Record::Module {
                fqn: "p.A".to_string(),
            },
            srec("n1", "p", "A", "/x/A.java"),
            srec("n2", "p.A", "test", "/y/test.java"),
            frec("n3", "p.A", "test", "/x/A.java"),
            frec("n5", "p.A", "other", "/x/A.java"),
            file_rec("/x/A.java", "p", 60),
            file_rec("/y/test.java", "p.A", 20),
            Record::Contains {
                from: "p".to_string(),
                to: "p.A".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "n1".to_string(),
                to: "n3".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "n1".to_string(),
                to: "n5".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "java",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        // The struct `p.A.test` (from the shadowed package) wins over the
        // method `p.A.test`; the distinct method `p.A.other` survives.
        // PHASE_09: rooting changes only the CROSS-language case — the
        // within-language shadow counts are unchanged and the collision is at
        // the rooted FQN (`java.`).
        assert_eq!(report.shadowed_functions, 1);
        assert_eq!(report.shadowed_modules, 1);
        assert!(graph.nodes.contains_key("java.p.A.test"));
        assert_eq!(graph.nodes["java.p.A.test"].kind, NodeKind::Struct);
        assert!(graph.nodes.contains_key("java.p.A.other"));
        // The shadowed module is gone as a module — `java.p.A` exists only as
        // the winning struct — and the file in it survives but loses its
        // module parent chain (`java.p→java.p.A` module edge pruned).
        assert_eq!(graph.nodes["java.p.A"].kind, NodeKind::Struct);
        assert!(graph.nodes.contains_key("/x/A.java"));
        assert!(graph.nodes.contains_key("/y/test.java"));
        assert!(
            graph
                .contains
                .contains(&("java.p".to_string(), "/x/A.java".to_string()))
        );
        assert!(
            !graph
                .contains
                .contains(&("java.p".to_string(), "java.p.A".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.p.A".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/y/test.java".to_string(), "java.p.A.test".to_string()))
        );
        // The dropped function's containment (by struct and by file) is pruned;
        // the surviving function's edges stay.
        assert!(
            !graph
                .contains
                .contains(&("java.p.A".to_string(), "java.p.A.test".to_string()))
        );
        assert!(
            !graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.p.A.test".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("java.p.A".to_string(), "java.p.A.other".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/x/A.java".to_string(), "java.p.A.other".to_string()))
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn module_replaces_unresolved_target() {
        // PHASE_09: rooting retires the original 'replaces' premise. A module's
        // identity is rooted (`java.tests`) while a foreign/unresolved name
        // stays verbatim (`tests`), so the module and the unresolved placeholder
        // no longer share an FQN — both survive, each with its own kind. (The
        // original behaviour, a real declaration superseding an
        // UnresolvedTarget placeholder at the SAME FQN, is still exercised by
        // `store_assembly_reresolves_unresolved_edges_to_stored_real_nodes`.)
        let records = vec![
            Record::Unresolved {
                fqn: "tests".to_string(),
                category: Some("unknown".to_string()),
            },
            Record::Module {
                fqn: "tests".to_string(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "java",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        // The module is rooted; the unresolved name is not.
        assert!(graph.nodes.contains_key("java.tests"));
        assert_eq!(graph.nodes["java.tests"].kind, NodeKind::Module);
        assert!(graph.nodes.contains_key("tests"));
        assert_eq!(graph.nodes["tests"].kind, NodeKind::UnresolvedTarget);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn lang_switch_classifies_and_renders_per_record() {
        // A multi-language scan merges several frontend streams, each preceded
        // by a `lang_switch` record. code_type classification uses each
        // record's language (ts test rules vs go test rules), and Go `init`
        // disambiguation applies only to Go declarations.
        let records = vec![
            Record::LangSwitch {
                language: "go".to_string(),
            },
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
            srec("g1", "github.com/x/y", "Store", "/abs/store.go"),
            Record::Function {
                id: "g2".to_string(),
                parent: "github.com/x/y".to_string(),
                name: "init".to_string(),
                params: vec![],
                file: "/abs/store.go".to_string(),
                path: "/abs/store.go".to_string(),
                start: 1,
                end: 5,
                start_line: 1,
                end_line: 5,
            },
            file_rec("/abs/store.go", "github.com/x/y", 100),
            Record::LangSwitch {
                language: "ts".to_string(),
            },
            Record::Module {
                fqn: "@co/ui".to_string(),
            },
            srec("t1", "@co/ui.src.app", "App", "/proj/src/app.ts"),
            Record::Function {
                id: "t2".to_string(),
                parent: "@co/ui.src.app".to_string(),
                name: "init".to_string(),
                params: vec![],
                file: "/proj/src/app.ts".to_string(),
                path: "/proj/src/app.ts".to_string(),
                start: 1,
                end: 5,
                start_line: 1,
                end_line: 5,
            },
            file_rec("/proj/src/app.ts", "@co/ui", 30),
            file_rec("/proj/src/app.test.ts", "@co/ui", 20),
            srec("t3", "@co/ui.src.app", "Helper", "/proj/src/app.test.ts"),
            // Two further languages reuse the SAME module identity `apg`:
            // rooting keeps them distinct (`rust.apg` vs `py.apg`).
            Record::LangSwitch {
                language: "rust".to_string(),
            },
            Record::Module {
                fqn: "apg".to_string(),
            },
            Record::LangSwitch {
                language: "py".to_string(),
            },
            Record::Module {
                fqn: "apg".to_string(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        assert_eq!(report.skipped, 0);
        // PHASE_09: rooting makes a cross-language module-module FQN
        // collision impossible by construction, so nothing is shadowed.
        assert_eq!(
            report.shadowed_modules, 0,
            "rooting must keep rust.apg and py.apg distinct"
        );
        assert_eq!(report.shadowed_functions, 0);
        // Rooted module FQNs, one per language.
        for m in ["go.github.com/x/y", "ts.@co/ui", "rust.apg", "py.apg"] {
            assert_eq!(
                graph.nodes.get(m).map(|n| n.kind),
                Some(NodeKind::Module),
                "module `{m}` must be rooted under its language"
            );
        }
        // One Language node per `lang_switch` stream, bare id.
        for l in ["go", "ts", "rust", "py"] {
            assert_eq!(
                graph.nodes.get(l).map(|n| n.kind),
                Some(NodeKind::Language),
                "language root `{l}` must be materialised"
            );
        }
        // `Language -Contains-> Module` exactly once per module.
        for (lang, m) in [
            ("go", "go.github.com/x/y"),
            ("ts", "ts.@co/ui"),
            ("rust", "rust.apg"),
            ("py", "py.apg"),
        ] {
            assert!(
                graph.contains.contains(&(lang.to_string(), m.to_string())),
                "Language `{lang}` must contain `{m}`"
            );
        }
        // Rooted symbols inherit through `parent.name`; Go init is
        // file-disambiguated, the TS function named `init` is not.
        assert!(graph.nodes.contains_key("go.github.com/x/y.Store"));
        assert!(graph.nodes.contains_key("go.github.com/x/y.init#store.go"));
        assert!(graph.nodes.contains_key("ts.@co/ui.src.app.App"));
        assert!(graph.nodes.contains_key("ts.@co/ui.src.app.init"));
        // code_type is per-language: the Go store is src, the .test.ts file
        // (ts test rule) and its struct are test. File FQNs are paths.
        assert_eq!(graph.nodes["/abs/store.go"].code_type, "src");
        assert_eq!(graph.nodes["/proj/src/app.ts"].code_type, "src");
        assert_eq!(graph.nodes["/proj/src/app.test.ts"].code_type, "test");
        assert_eq!(graph.nodes["ts.@co/ui.src.app.Helper"].code_type, "test");
        // Module→File containment is rooted too.
        assert!(
            graph
                .contains
                .contains(&("go.github.com/x/y".to_string(), "/abs/store.go".to_string())),
            "the rooted module must contain its file"
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn scan_meta_record_becomes_scan_node() {
        // `apg scan` leads the stream with a scan_meta record (git state at
        // scan time); the ingestor turns it into the `scan/HEAD` Scan node.
        let records = vec![
            Record::ScanMeta {
                git_sha: Some("abc123".to_string()),
                git_clean: Some(true),
                content_key: Some("deadbeef".to_string()),
                scanned_at: "2026-09-07T00:00:00Z".to_string(),
            },
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        let n = &graph.nodes[SCAN_HEAD];
        assert_eq!(n.kind, NodeKind::Scan);
        assert_eq!(n.git_sha.as_deref(), Some("abc123"));
        assert_eq!(n.git_clean, Some(true));
        assert_eq!(
            n.content_key.as_deref(),
            Some("deadbeef"),
            "the stream's content-identity key must reach the DB Scan node"
        );
        assert_eq!(n.scanned_at.as_deref(), Some("2026-09-07T00:00:00Z"));

        // A non-git scan emits a scan_meta with no git fields; the node still
        // records the timestamp.
        let (graph, _) = ingest(
            vec![Record::ScanMeta {
                git_sha: None,
                git_clean: None,
                content_key: None,
                scanned_at: "2026-09-07T00:00:00Z".to_string(),
            }],
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        let n = &graph.nodes[SCAN_HEAD];
        assert_eq!(n.kind, NodeKind::Scan);
        assert_eq!(n.git_sha, None);
        assert_eq!(n.git_clean, None);
        assert_eq!(n.content_key, None);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn end_to_end_ingest_resolves_edges() {
        let records = vec![
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
            srec("n1", "github.com/x/y", "Store", "/abs/store.go"),
            frec("n2", "github.com/x/y", "Compute", "/abs/store.go"),
            Record::Function {
                id: "n2b".to_string(),
                parent: "github.com/x/y.Store".to_string(),
                name: "Get".to_string(),
                params: vec![],
                file: "/abs/store.go".to_string(),
                path: "/abs/store.go".to_string(),
                start: 1,
                end: 50,
                start_line: 1,
                end_line: 50,
            },
            file_rec("/abs/store.go", "github.com/x/y", 100),
            Record::Unresolved {
                fqn: "fmt.Errorf".to_string(),
                category: Some("stdlib".to_string()),
            },
            Record::Contains {
                from: "n1".to_string(),
                to: "n2b".to_string(),
                properties: NodeProperties::default(),
            },
            Record::UnresolvedCall {
                from: "n2".to_string(),
                to: "fmt.Errorf".to_string(),
                target_type: String::new(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        assert_eq!(report.skipped, 0);
        // PHASE_09: every module/symbol FQN is rooted under the scan's
        // `lang_switch` id (`go.`); the unresolved target stays verbatim.
        assert!(graph.nodes.contains_key("go.github.com/x/y.Store"));
        assert!(graph.nodes.contains_key("go.github.com/x/y.Compute"));
        assert!(graph.nodes.contains_key("go.github.com/x/y.Store.Get"));
        assert!(graph.nodes.contains_key("fmt.Errorf"));
        // File layer: module contains the file, the file contains its units,
        // and methods stay under their struct.
        assert!(
            graph
                .contains
                .contains(&("go.github.com/x/y".to_string(), "/abs/store.go".to_string()))
        );
        assert!(graph.contains.contains(&(
            "/abs/store.go".to_string(),
            "go.github.com/x/y.Store".to_string()
        )));
        assert!(graph.contains.contains(&(
            "/abs/store.go".to_string(),
            "go.github.com/x/y.Compute".to_string()
        )));
        assert!(!graph.contains.contains(&(
            "go.github.com/x/y".to_string(),
            "go.github.com/x/y.Store".to_string()
        )));
        assert!(graph.contains.contains(&(
            "go.github.com/x/y.Store".to_string(),
            "go.github.com/x/y.Store.Get".to_string()
        )));
        assert!(graph.unresolved_calls.contains(&(
            "go.github.com/x/y.Compute".to_string(),
            "fmt.Errorf".to_string(),
            String::new()
        )));
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn planned_node_lands_with_parent_contains() {
        // A plan-side planned_node record lands as an Implementation node with
        // `status: planned` (no location); a `parent` names the containing node
        // via a Contains edge (a valid File→Struct pair).
        let records = vec![
            Record::PlannedNode {
                fqn: "/abs/gateway.go".to_string(),
                kind: "file".to_string(),
                name: "gateway.go".to_string(),
                parent: String::new(),
            },
            Record::PlannedNode {
                fqn: "github.com/x/gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: "/abs/gateway.go".to_string(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        // The planned node lands as a Struct with status=planned (no location).
        let fqn = "github.com/x/gateway".to_string();
        assert_eq!(graph.nodes[&fqn].kind, NodeKind::Struct);
        assert_eq!(graph.nodes[&fqn].status.as_deref(), Some("planned"));
        assert!(graph.nodes[&fqn].location.is_none());
        assert_eq!(
            graph.nodes["/abs/gateway.go"].status.as_deref(),
            Some("planned")
        );
        // The planned File→Struct containment lands (a valid Contains pair).
        assert!(
            graph
                .contains
                .contains(&("/abs/gateway.go".to_string(), fqn))
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn scanner_replace_supersedes_planned_node_and_keeps_edges() {
        // The scanner-replace (PlanExecution-SPEC.md): a real declaration at a
        // planned FQN supersedes the planned node (status cleared, location
        // filled), and FQN-keyed incident edges (implemented-by) re-point to
        // the real node automatically — the why-to-code chain resolves to real
        // code.
        let records = vec![
            Record::Module {
                fqn: "github.com/x/y".to_string(),
            },
            // The scanner's real declaration of the planned FQN.
            srec("n1", "github.com/x/y", "Gateway", "/abs/gateway.go"),
            file_rec("/abs/gateway.go", "github.com/x/y", 50),
            // A solution component the planned node is implemented-by.
            Record::Component {
                fqn: "solution.component.checkout".to_string(),
                name: "checkout".to_string(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            Record::SpecImplementedBy {
                from: "solution.component.checkout".to_string(),
                to: "go.github.com/x/y.Gateway".to_string(),
                properties: NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "go.github.com/x/y.Gateway".to_string(),
                kind: "struct".to_string(),
                name: "Gateway".to_string(),
                parent: String::new(),
            },
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        let fqn = "go.github.com/x/y.Gateway".to_string();
        let node = &graph.nodes[&fqn];
        // The real (scanned) node won: present, located, not planned.
        assert_eq!(node.kind, NodeKind::Struct);
        assert!(node.status.is_none(), "scanner-replace clears status");
        assert!(node.location.is_some(), "real node carries its location");
        // The implemented-by edge re-points to the realized node (FQN-keyed).
        assert!(
            graph
                .spec_implemented_by
                .contains(&("solution.component.checkout".to_string(), fqn.clone()))
        );
        // The real File→Struct containment landed from the scanner.
        assert!(
            graph
                .contains
                .contains(&("/abs/gateway.go".to_string(), fqn))
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn blacklisted_nodes_and_edges_dropped() {
        // The user-`blacklist` arm of `is_blacklisted` was removed; the
        // surviving config-driven exclusion is the `ignore` matcher built from
        // `apg/config.json`'s `ignore` list. It is the authoritative drop for
        // every path-carrying record AND for a path-less module identity (a
        // repo-relative tree in disguise), so this restates the original
        // drop test over that mechanism: an ignored tree loses its module,
        // its file, its unit and every edge that touched it, while the
        // surviving tree keeps its module, file and containment edges.
        let records = vec![
            Record::Module {
                fqn: "keep.mod".to_string(),
            },
            Record::Module {
                fqn: "drop.mod".to_string(),
            },
            srec("n1", "keep.mod", "A", "/keep.mod/a.go"),
            srec("n2", "drop.mod", "B", "/drop.mod/b.go"),
            file_rec("/keep.mod/a.go", "keep.mod", 10),
            file_rec("/drop.mod/b.go", "drop.mod", 10),
            // An edge into the ignored tree dangles once its endpoint is
            // dropped, and the final cleanup prunes it.
            Record::Contains {
                from: "drop.mod".to_string(),
                to: "/drop.mod/b.go".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let ignore = Gitignore::parse(&["drop.mod/"]);
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: Some(&ignore),
                stamps: None,
            },
            None,
        );
        // The ignored module identity, its file and its unit are all dropped.
        assert!(report.skipped >= 3);
        assert!(graph.nodes.contains_key("go.keep.mod"));
        assert!(!graph.nodes.contains_key("go.drop.mod"));
        assert!(!graph.nodes.contains_key("go.drop.mod.B"));
        assert!(!graph.nodes.contains_key("/drop.mod/b.go"));
        // The surviving tree keeps its file and unit edges.
        assert!(graph.nodes.contains_key("/keep.mod/a.go"));
        assert!(
            graph
                .contains
                .contains(&("go.keep.mod".to_string(), "/keep.mod/a.go".to_string()))
        );
        assert!(
            graph
                .contains
                .contains(&("/keep.mod/a.go".to_string(), "go.keep.mod.A".to_string()))
        );
        // No edge still references the dropped tree, and the surviving set is
        // non-empty (the dropped edge did not empty it).
        assert!(
            !graph
                .contains
                .iter()
                .any(|(a, b)| a.contains("drop.mod") || b.contains("drop.mod"))
        );
        assert!(!graph.contains.is_empty());
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn agent_record_skipped_while_module_and_file_admitted() {
        // The agent frontend's stream: the directory module record and each
        // definition's file record are admitted, and each `agent` record is
        // admitted beside its File node as one tier-4 Agent node whose FQN is
        // `agent.<file-stem>` — a distinct FQN per stem. (The name is the
        // phase-02 skip arm's; phase-03 task-4 turned that arm into admission.)
        let definitions = [("go-frontend-implementer", 274u32), ("implementer", 120u32)];
        let mut agent_stream = vec![Record::Module {
            fqn: ".opencode/agents".to_string(),
        }];
        for &(stem, end_line) in &definitions {
            let path = format!(".opencode/agents/{stem}.md");
            agent_stream.push(file_rec(&path, ".opencode/agents", end_line));
            agent_stream.push(Record::Agent {
                name: stem.to_string(),
                path,
                start_line: 1,
                end_line,
            });
        }
        let opts = IngestOptions {
            blacklist: &[],
            language: "agent",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let (graph, report) = ingest(agent_stream.clone(), &opts, None);
        assert!(
            graph.nodes.contains_key("agent..opencode/agents"),
            "the rooted directory module node is admitted"
        );
        for &(stem, end_line) in &definitions {
            let file = format!(".opencode/agents/{stem}.md");
            let node = graph
                .nodes
                .get(&file)
                .unwrap_or_else(|| panic!("{file} is admitted"));
            assert_eq!(node.kind, NodeKind::File);
            // The definition is a Markdown document: the md stream's `docs` rule.
            assert_eq!(node.code_type, "docs");
            assert!(
                graph
                    .contains
                    .contains(&("agent..opencode/agents".to_string(), file.clone())),
                "Module -> File contains edge for {file}"
            );
            // The Agent node sits beside that File node, located at the
            // definition's path and line span.
            let agent_fqn = format!("agent.{stem}");
            let agent = graph
                .nodes
                .get(&agent_fqn)
                .unwrap_or_else(|| panic!("{agent_fqn} is admitted beside its File node"));
            assert_eq!(agent.kind, NodeKind::Agent);
            let location = agent.location.as_ref().expect("agent node is located");
            assert_eq!(location.path, std::path::PathBuf::from(&file));
            assert_eq!((location.start_line, location.end_line), (1, end_line));
        }
        // One Agent node per streamed definition, distinct per stem.
        let agent_fqns: BTreeSet<&str> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == NodeKind::Agent)
            .map(|(fqn, _)| fqn.as_str())
            .collect();
        assert_eq!(
            agent_fqns,
            BTreeSet::from(["agent.go-frontend-implementer", "agent.implementer"]),
            "one agent.<stem> node per record, distinct per stem"
        );
        assert_eq!(report.skipped, 0, "agent records are admitted, not skipped");

        // Beside it, a build-output file record is the one record that DOES
        // increment the tally, so `skipped` counts only the blacklisted record.
        let mut records = agent_stream;
        records.push(file_rec("target/build/out.md", ".opencode/agents", 3));
        let (graph, report) = ingest(records, &opts, None);
        assert_eq!(report.skipped, 1, "only the build-output file is skipped");
        assert!(graph.nodes.contains_key("agent..opencode/agents"));
        for &(stem, _) in &definitions {
            assert!(
                graph
                    .nodes
                    .contains_key(&format!(".opencode/agents/{stem}.md"))
            );
            assert!(graph.nodes.contains_key(&format!("agent.{stem}")));
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn cached_cross_file_edges_survive_unit_order() {
        // A cross-file `calls` edge whose callee's records land later in the
        // stored fact set still survives the store-backed assembly: every
        // stored record is ingested into one assembly before edges resolve, so
        // record order across files cannot drop it.
        let dir = scratch_dir("store-order");
        let opts = IngestOptions {
            blacklist: &[],
            language: "go",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        // b/b.go's caller comes BEFORE a/a.go's callee in emitted order.
        let facts = vec![
            Record::Module {
                fqn: "scratch".to_string(),
            },
            frec("b1", "scratch", "Later", "b/b.go"),
            frec("a1", "scratch", "Leaf", "a/a.go"),
            file_rec("a/a.go", "scratch", 10),
            file_rec("b/b.go", "scratch", 10),
            Record::Calls {
                from: "b1".to_string(),
                to: "a1".to_string(),
                properties: NodeProperties::default(),
            },
        ];
        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "go", &facts);
        let (graph, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();
        // All nodes landed and the cross-file call survived.
        assert!(graph.nodes.contains_key("b/b.go"), "{:?}", graph.nodes);
        assert!(graph.nodes.contains_key("a/a.go"));
        assert!(graph.nodes.contains_key("go.scratch.Later"));
        assert!(graph.nodes.contains_key("go.scratch.Leaf"));
        assert!(
            graph.calls.contains(&(
                "go.scratch.Later".to_string(),
                "go.scratch.Leaf".to_string()
            )),
            "the stored cross-file call must survive record order: {:?}",
            graph.calls
        );
        assert!(
            graph
                .contains
                .contains(&("go.scratch".to_string(), "b/b.go".to_string()))
        );
        // The store-backed assembly equals a direct ingest of the same stream.
        let mut records = vec![Record::LangSwitch {
            language: "go".to_string(),
        }];
        records.extend(facts);
        let (full, _) = ingest(records, &opts, None);
        assert_eq!(
            graph.nodes.keys().collect::<BTreeSet<_>>(),
            full.nodes.keys().collect::<BTreeSet<_>>()
        );
        assert_eq!(graph.contains, full.contains);
        assert_eq!(graph.calls, full.calls);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The store-backed assembly re-resolves unresolved edges whose target FQN
    /// the stored facts declare as a real node: the unresolved edges still name
    /// the FQN, the assembly converts them to `calls`/`uses` and GCs the
    /// now-unreferenced row, so the assembled graph equals a direct ingest of the
    /// same resolved stream.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn store_assembly_reresolves_unresolved_edges_to_stored_real_nodes() {
        let dir = scratch_dir("store-reresolve");
        let opts = IngestOptions {
            blacklist: &[],
            language: "go",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        // a.go's Caller authors unresolved edges at BOTH real FQNs (declared
        // beside them in the same stored stream) plus one genuinely-unresolved
        // target.
        let facts = vec![
            Record::Module {
                fqn: "scratch".to_string(),
            },
            frec("f1", "scratch", "Caller", "a.go"),
            frec("f2", "scratch", "Callee", "b.go"),
            srec("f3", "scratch", "Model", "b.go"),
            file_rec("a.go", "scratch", 10),
            file_rec("b.go", "scratch", 9),
            Record::Unresolved {
                fqn: "go.scratch.Callee".to_string(),
                category: Some("unknown".to_string()),
            },
            Record::Unresolved {
                fqn: "go.scratch.Model".to_string(),
                category: Some("external".to_string()),
            },
            Record::Unresolved {
                fqn: "ghost.External".to_string(),
                category: Some("external".to_string()),
            },
            Record::UnresolvedCall {
                from: "f1".to_string(),
                to: "go.scratch.Callee".to_string(),
                target_type: "func()".to_string(),
            },
            Record::UnresolvedUse {
                from: "f1".to_string(),
                to: "go.scratch.Model".to_string(),
            },
            Record::UnresolvedCall {
                from: "f1".to_string(),
                to: "ghost.External".to_string(),
                target_type: String::new(),
            },
        ];
        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "go", &facts);
        let (assembled, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();

        // The same tree resolved from scratch: the cached targets are declared
        // here and the call/use are RESOLVED edges.
        let full = vec![
            Record::Module {
                fqn: "scratch".to_string(),
            },
            Record::Function {
                id: "f1".to_string(),
                parent: "scratch".to_string(),
                name: "Caller".to_string(),
                params: vec![],
                file: "a.go".to_string(),
                path: "a.go".to_string(),
                start: 0,
                end: 1,
                start_line: 1,
                end_line: 1,
            },
            Record::Function {
                id: "f2".to_string(),
                parent: "scratch".to_string(),
                name: "Callee".to_string(),
                params: vec![],
                file: "b.go".to_string(),
                path: "b.go".to_string(),
                start: 0,
                end: 1,
                start_line: 2,
                end_line: 2,
            },
            srec("f3", "scratch", "Model", "b.go"),
            file_rec("a.go", "scratch", 10),
            file_rec("b.go", "scratch", 9),
            Record::Unresolved {
                fqn: "ghost.External".to_string(),
                category: Some("external".to_string()),
            },
            Record::Calls {
                from: "f1".to_string(),
                to: "f2".to_string(),
                properties: NodeProperties::default(),
            },
            Record::Uses {
                from: "f1".to_string(),
                to: "f3".to_string(),
                properties: NodeProperties::default(),
            },
            Record::UnresolvedCall {
                from: "f1".to_string(),
                to: "ghost.External".to_string(),
                target_type: String::new(),
            },
        ];
        let (reference, _) = ingest(
            full,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );

        // (a) the converted edges appear in `calls`/`uses`.
        assert!(
            assembled.calls.contains(&(
                "go.scratch.Caller".to_string(),
                "go.scratch.Callee".to_string()
            )),
            "the unresolved call to a cached real Function must move to calls: {:?}",
            assembled.calls
        );
        assert!(
            assembled.uses.contains(&(
                "go.scratch.Caller".to_string(),
                "go.scratch.Model".to_string()
            )),
            "the unresolved use of a cached real Struct must move to uses: {:?}",
            assembled.uses
        );
        // (b) NO unresolved edge targets a real (non-UnresolvedTarget) node.
        for (from, to, _) in &assembled.unresolved_calls {
            assert!(
                assembled
                    .nodes
                    .get(to)
                    .is_some_and(|n| n.kind == NodeKind::UnresolvedTarget),
                "unresolved_call {from} -> {to} must not target a real project FQN"
            );
        }
        for (from, to) in &assembled.unresolved_uses {
            assert!(
                assembled
                    .nodes
                    .get(to)
                    .is_some_and(|n| n.kind == NodeKind::UnresolvedTarget),
                "unresolved_use {from} -> {to} must not target a real project FQN"
            );
        }
        // (c) the genuine unresolved edge + exactly ONE UnresolvedTarget row.
        assert!(assembled.unresolved_calls.contains(&(
            "go.scratch.Caller".to_string(),
            "ghost.External".to_string(),
            String::new()
        )));
        let unresolved = |g: &Graph| -> BTreeSet<String> {
            g.nodes
                .iter()
                .filter(|(_, n)| n.kind == NodeKind::UnresolvedTarget)
                .map(|(fqn, _)| fqn.clone())
                .collect()
        };
        assert_eq!(
            unresolved(&assembled),
            BTreeSet::from(["ghost.External".to_string()]),
            "exactly one shared UnresolvedTarget row may survive"
        );
        // (d) the assembled node/edge/unresolved sets equal a full-scan assembly.
        let node_set = |g: &Graph| -> BTreeSet<String> { g.nodes.keys().cloned().collect() };
        assert_eq!(node_set(&assembled), node_set(&reference));
        assert_eq!(assembled.contains, reference.contains);
        assert_eq!(assembled.calls, reference.calls);
        assert_eq!(assembled.uses, reference.uses);
        assert_eq!(assembled.unresolved_calls, reference.unresolved_calls);
        assert_eq!(assembled.unresolved_uses, reference.unresolved_uses);
        assert_eq!(unresolved(&assembled), unresolved(&reference));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every stored stream is assembled from its record and standard fact set
    /// whether or not its scanner ran: the two namespace-less C# files have no
    /// Module to contain them, so the assembly rebuilds the `Language` root
    /// itself and its database rows equal a direct ingest of the same stream.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/FactStore dir, db.lbug); run via cargo test-e2e"]
    fn skipped_namespace_less_csharp_reuse_rebuilds_its_language_root() {
        let dir = scratch_dir("nsless-cs");
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let files = [("cs/A.cs", "Alpha"), ("cs/B.cs", "Beta")];
        let facts = || {
            let mut facts = Vec::new();
            for (i, (path, name)) in files.iter().enumerate() {
                facts.push(file_rec(path, "", 10));
                facts.push(srec(&format!("s{i}"), "", name, path));
            }
            facts
        };

        // The direct ingest of the namespace-less stream is the reference graph.
        let mut records = vec![Record::LangSwitch {
            language: "csharp".to_string(),
        }];
        records.extend(facts());
        let (full, _) = ingest(records, &opts, None);

        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "csharp", &facts());
        let (assembled, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();

        assert_eq!(
            assembled.nodes.get("csharp").map(|n| n.kind),
            Some(NodeKind::Language),
            "the namespace-less language's root must be rebuilt: {:?}",
            assembled.nodes.keys().collect::<Vec<_>>()
        );
        for (path, _) in files {
            assert!(
                assembled
                    .contains
                    .contains(&("csharp".to_string(), path.to_string())),
                "csharp -> {path} must be contained: {:?}",
                assembled.contains
            );
        }
        let structs: BTreeSet<&String> = full
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == NodeKind::Struct)
            .map(|(fqn, _)| fqn)
            .collect();
        assert_eq!(structs.len(), files.len(), "each file declares a Struct");
        // The global-namespace structs render language-rooted, and the
        // FactStore round-trip carries exactly those identities.
        let struct_fqns = |g: &apg::graph::Graph| -> BTreeSet<String> {
            g.nodes
                .iter()
                .filter(|(_, n)| n.kind == NodeKind::Struct)
                .map(|(fqn, _)| fqn.clone())
                .collect()
        };
        let pinned: BTreeSet<String> = ["csharp.Alpha".to_string(), "csharp.Beta".to_string()]
            .into_iter()
            .collect();
        assert_eq!(struct_fqns(&full), pinned, "full ingest Struct set");
        assert_eq!(
            struct_fqns(&assembled),
            pinned,
            "store-backed assembly Struct set"
        );
        let node_set =
            |g: &apg::graph::Graph| -> BTreeSet<String> { g.nodes.keys().cloned().collect() };
        assert_eq!(node_set(&assembled), node_set(&full));
        assert_eq!(assembled.contains, full.contains);

        // Both graphs land the same, non-empty Language rows and Language⊃File pairs.
        let full_db = dir.join("full").join("db.lbug");
        let assembled_db = dir.join("assembled").join("db.lbug");
        for (db, g) in [(&full_db, &full), (&assembled_db, &assembled)] {
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            build_db(db, g);
        }
        let languages = |p: &Path| -> BTreeSet<Vec<String>> {
            db_rows(p, "MATCH (n:Language) RETURN n.fqn")
                .into_iter()
                .collect()
        };
        assert!(!languages(&full_db).is_empty());
        assert_eq!(languages(&assembled_db), languages(&full_db));
        let pairs = db_contains_pairs(&full_db, "Language", "File");
        assert_eq!(pairs.len(), files.len(), "{pairs:?}");
        assert_eq!(db_contains_pairs(&assembled_db, "Language", "File"), pairs);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every stored stream's record and standard fact set reproduce every node
    /// it produced: the stored `Language` root, its `Module` rows and each
    /// module's `Language -> Module` edge, plus every containment edge — the
    /// store-backed assembly equals a direct ingest of the same stream.
    #[test]
    #[ignore = "e2e tier: real I/O (temp FactStore + db.lbug); run via cargo test-e2e"]
    fn reused_stream_replays_its_language_root_and_module_rows() {
        let dir = scratch_dir("reused-stream");
        let opts = IngestOptions {
            blacklist: &[],
            language: "go",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        // `demo` is a pure-intermediate module above two file-bearing modules.
        let facts = || {
            let mut records = Vec::new();
            for fqn in ["demo", "demo/core", "demo/util"] {
                records.push(Record::Module {
                    fqn: fqn.to_string(),
                });
            }
            for (from, to) in [("demo", "demo/core"), ("demo", "demo/util")] {
                records.push(Record::Contains {
                    from: from.to_string(),
                    to: to.to_string(),
                    properties: NodeProperties::default(),
                });
            }
            records.push(file_rec("pkg/a.go", "demo/core", 10));
            records.push(file_rec("pkg/b.go", "demo/util", 10));
            records.push(srec("s1", "demo/core", "Core", "pkg/a.go"));
            records.push(frec("f1", "demo/util", "Run", "pkg/b.go"));
            records
        };
        let mut records = vec![Record::LangSwitch {
            language: "go".to_string(),
        }];
        records.extend(facts());
        let (full, _) = ingest(records, &opts, None);

        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "go", &facts());
        let (assembled, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();

        assert_eq!(
            assembled.nodes.get("go").map(|n| n.kind),
            Some(NodeKind::Language),
            "the stored stream's `Language` root must be assembled"
        );
        for m in ["go.demo", "go.demo/core", "go.demo/util"] {
            assert!(
                assembled
                    .nodes
                    .get(m)
                    .is_some_and(|n| n.kind == NodeKind::Module),
                "module `{m}` must be assembled: {:?}",
                assembled.nodes.keys().collect::<Vec<_>>()
            );
            assert!(
                assembled
                    .contains
                    .contains(&("go".to_string(), m.to_string())),
                "the `Language -> Module` edge go -> {m} must be assembled"
            );
        }
        assert_eq!(
            assembled.nodes.keys().collect::<BTreeSet<_>>(),
            full.nodes.keys().collect::<BTreeSet<_>>(),
            "every scanned node"
        );
        assert_eq!(assembled.contains, full.contains, "every containment edge");

        // And in the database it lands in: the `Language` root row, every module
        // row and every `Language -> Module` row, plus both declarations closing
        // over their module and language root.
        let full_db = dir.join("full").join("db.lbug");
        std::fs::create_dir_all(full_db.parent().unwrap()).unwrap();
        build_db(&full_db, &full);
        let assembled_db = dir.join("assembled").join("db.lbug");
        std::fs::create_dir_all(assembled_db.parent().unwrap()).unwrap();
        build_db(&assembled_db, &assembled);
        assert_eq!(
            db_rows(&assembled_db, "MATCH (n:Language) RETURN n.fqn")
                .into_iter()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([vec!["go".to_string()]]),
            "exactly the language root row"
        );
        assert_eq!(
            db_code_rows(&assembled_db),
            db_code_rows(&full_db),
            "every Module/File/Struct/Function row"
        );
        assert_eq!(
            db_contains_pairs(&assembled_db, "Language", "Module"),
            db_contains_pairs(&full_db, "Language", "Module"),
            "every `Language -> Module` row"
        );
        let chain = db_rows(
            &assembled_db,
            "MATCH (l:Language)-[:Contains]->(m:Module)-[:Contains]->(f:File)-[:Contains]->(d) RETURN count(*)",
        );
        assert_eq!(
            chain
                .first()
                .and_then(|r| r.first())
                .and_then(|n| n.parse::<i64>().ok()),
            Some(2),
            "every declaration closes over its module and language root"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The store-backed assembly reports each stored stream's admissions
    /// through the same `Progress` emitter — exactly one symbol (and one
    /// summary tally) per node that enters the graph, never a second one: the
    /// deferred Functions, Modules and Language roots re-select their own
    /// language bucket.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn store_assembly_reports_one_progress_symbol_per_admission() {
        use apg::progress::Progress;

        let dir = scratch_dir("store-progress");
        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(
            &store,
            "csharp",
            &[
                Record::Module {
                    fqn: "Apg".to_string(),
                },
                file_rec("cs/Program.cs", "Apg", 10),
                srec("c1", "Apg", "Program", "cs/Program.cs"),
            ],
        );
        write_stream(
            &store,
            "go",
            &[
                Record::Module {
                    fqn: "scratch".to_string(),
                },
                file_rec("a.go", "scratch", 10),
                srec("g1", "scratch", "Model", "a.go"),
                frec("g2", "scratch", "Caller", "a.go"),
            ],
        );

        let mut out: Vec<u8> = Vec::new();
        {
            let mut progress = Progress::new(true, &mut out);
            let (graph, _) = ingest_with_tail(
                Vec::<Record>::new(),
                &IngestOptions {
                    blacklist: &[],
                    language: "go",
                    config: None,
                    base: None,
                    ignore: None,
                    stamps: None,
                },
                Some(&store),
                Some(&mut progress),
                None,
            )
            .unwrap();
            progress.summary();
            assert!(graph.nodes.contains_key("csharp.Apg.Program"));
            assert!(graph.nodes.contains_key("go.scratch.Model"));
            assert!(graph.nodes.contains_key("go.scratch.Caller"));
        }

        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                // csharp stream (File cs/Program.cs, Struct Program) and go
                // stream (File a.go, Struct Model)
                "📄🧱📄🧱",
                // pass B (deferred Functions): Caller (go)
                "⚙️",
                // pass B2 (deferred Modules): the two stream modules
                "📦📦",
                // pass B4 (deferred Language roots): the two streams' roots
                "🌍🌍",
                "\n🌍 Language: 2, 📦 Module: 2, 📄 File: 2, 🧱 Struct: 2, ⚙️ Function: 1",
                " | go: 5, csharp: 4\n",
            ),
            "one symbol per admitted node, then one summary tally per kind and language"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A two-stream (`go` then `rust`) spool reports each
    /// language's own node count, including the DEFERRED admissions — Functions
    /// (pass B), Modules (pass B2), and Language roots (pass B4) — which are
    /// inserted after the stream loop and must re-select their own language
    /// rather than inherit the last `lang_switch`. If attribution collapsed to
    /// the last-selected language, `go` would be absent and `rust` would carry
    /// all ten admissions.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn lang_switch_progress_reports_each_language_bucket() {
        use apg::progress::Progress;

        let records = vec![
            Record::LangSwitch {
                language: "go".to_string(),
            },
            Record::Module {
                fqn: "scratch".to_string(),
            },
            file_rec("a.go", "scratch", 10),
            srec("g1", "scratch", "Model", "a.go"),
            frec("g2", "scratch", "Caller", "a.go"),
            Record::LangSwitch {
                language: "rust".to_string(),
            },
            Record::Module {
                fqn: "scratch".to_string(),
            },
            file_rec("src/lib.rs", "scratch", 10),
            srec("r1", "scratch", "Widget", "src/lib.rs"),
            frec("r2", "scratch", "run", "src/lib.rs"),
        ];

        let mut out: Vec<u8> = Vec::new();
        {
            let mut progress = Progress::new(true, &mut out);
            let (graph, _) = ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "go",
                    config: None,
                    base: None,
                    ignore: None,
                    stamps: None,
                },
                Some(&mut progress),
            );
            progress.summary();
            // The two streams render distinct rooted FQNs, so the tally below
            // counts two real language buckets, not one shadowed stream.
            assert!(graph.nodes.contains_key("go.scratch.Model"));
            assert!(graph.nodes.contains_key("rust.scratch.Widget"));
        }

        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                // go stream: File a.go, Struct Model
                "📄🧱",
                // rust stream: File src/lib.rs, Struct Widget
                "📄🧱",
                // pass B (deferred Functions): Caller (go), run (rust)
                "⚙️⚙️",
                // pass B2 (deferred Modules): go.scratch, rust.scratch
                "📦📦",
                // pass B4 (deferred Language roots): go, rust
                "🌍🌍",
                "\n🌍 Language: 2, 📦 Module: 2, 📄 File: 2, 🧱 Struct: 2, ⚙️ Function: 2",
                " | go: 5, rust: 5\n",
            ),
            "each language's deferred admissions must land in its own bucket"
        );
    }

    /// The store-backed assembly realization contract: a stored declaration
    /// supersedes a `planned` placeholder for all four kinds — status cleared,
    /// the FQN kept, the stored location restored (a Module is location-less by
    /// model) — and the assembled database is table- and row-equal to a direct
    /// ingest of the same stored stream plus placeholders.
    ///
    /// Fixture shape: the `FactStore` holds the rust stream's real declarations
    /// (one record + standard fact set); the passed records re-emit the plan
    /// store's `planned_node` placeholders (and their parent `contains` edges)
    /// and a `scan_meta` record. A stored declaration supersedes only a
    /// placeholder it can fill, so the three placeholders no stored declaration
    /// covers keep `status: planned`, their location-less rows, and their
    /// incident `Contains` edges in both the assembled graph and its `db.lbug`.
    #[test]
    #[ignore = "e2e tier: real I/O (temp FactStore dir/db.lbug); run via cargo test-e2e"]
    fn cached_declaration_supersedes_a_planned_placeholder() {
        let dir = scratch_dir("stored-declaration-planned");

        let opts = IngestOptions {
            blacklist: &[],
            language: "rust",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let scan = Record::ScanMeta {
            git_sha: Some("abc123".to_string()),
            git_clean: Some(true),
            content_key: Some("deadbeef".to_string()),
            scanned_at: "2026-10-27T00:00:00Z".to_string(),
        };
        // The four realized identities the stored fact set declares. A File FQN
        // is its repo-relative path; the rest are language-rooted.
        const MODULE: &str = "rust.diagcrate";
        const FILE: &str = "crate/src/lib.rs";
        const STRUCT: &str = "rust.diagcrate.Widget";
        const FUNCTION: &str = "rust.diagcrate.compute";
        // The still-planned half: a location-less Module, its planned child
        // File, and a planned Function under the REALIZED File. No stored fact
        // covers them, so no stored declaration can supersede them.
        const FUTURE_MODULE: &str = "rust.futurecrate";
        const FUTURE_FILE: &str = "crate/src/future.rs";
        const FUTURE_FN: &str = "rust.diagcrate.future";

        // The plan store's `planned_node` records exactly as it emits them: the
        // four a stored declaration supersedes and the three that stay planned.
        // `insert_node` re-derives each non-empty `parent` `contains` edge.
        let planned_records = || {
            vec![
                Record::PlannedNode {
                    fqn: MODULE.to_string(),
                    kind: "module".to_string(),
                    name: "diagcrate".to_string(),
                    parent: String::new(),
                },
                Record::PlannedNode {
                    fqn: FILE.to_string(),
                    kind: "file".to_string(),
                    name: "lib.rs".to_string(),
                    parent: MODULE.to_string(),
                },
                Record::PlannedNode {
                    fqn: STRUCT.to_string(),
                    kind: "struct".to_string(),
                    name: "Widget".to_string(),
                    parent: FILE.to_string(),
                },
                Record::PlannedNode {
                    fqn: FUNCTION.to_string(),
                    kind: "function".to_string(),
                    name: "compute".to_string(),
                    parent: FILE.to_string(),
                },
                Record::PlannedNode {
                    fqn: FUTURE_MODULE.to_string(),
                    kind: "module".to_string(),
                    name: "futurecrate".to_string(),
                    parent: String::new(),
                },
                Record::PlannedNode {
                    fqn: FUTURE_FILE.to_string(),
                    kind: "file".to_string(),
                    name: "future.rs".to_string(),
                    parent: FUTURE_MODULE.to_string(),
                },
                Record::PlannedNode {
                    fqn: FUTURE_FN.to_string(),
                    kind: "function".to_string(),
                    name: "future".to_string(),
                    parent: FILE.to_string(),
                },
            ]
        };

        // The rust stream's standard fact set the store holds.
        let stream_facts = || {
            vec![
                Record::Module {
                    fqn: "diagcrate".to_string(),
                },
                file_rec(FILE, "diagcrate", 40),
                srec("n1", "diagcrate", "Widget", FILE),
                frec("n2", "diagcrate", "compute", FILE),
                file_rec("other.rs", "diagcrate", 12),
            ]
        };

        // The equality reference: the same stored stream ingested directly WITH
        // the plan store's seven placeholders — the graph the assembled graph
        // must reproduce row for row.
        let reference = {
            let mut records = vec![
                scan.clone(),
                Record::LangSwitch {
                    language: "rust".to_string(),
                },
            ];
            records.extend(stream_facts());
            records.extend(planned_records());
            let (graph, _) = ingest(records, &opts, None);
            for fqn in [MODULE, FILE, STRUCT, FUNCTION] {
                assert!(
                    graph.nodes.contains_key(fqn),
                    "the reference must declare `{fqn}`: {:?}",
                    graph.nodes.keys()
                );
            }
            graph
        };
        let reference_db = dir.join("reference").join("db.lbug");
        build_db(&reference_db, &reference);

        // The store holds the rust stream's real record and fact set; the
        // passed records re-emit the plan store's `planned_node` placeholders
        // (as it emits them, plus their parent `contains` edges) and a
        // `scan_meta` record. No Module record rides the passed records — the
        // module declaration can only arrive from the store.
        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "rust", &stream_facts());
        let planned = {
            let mut records = vec![scan.clone()];
            records.extend(planned_records());
            // The realized pairs travel explicitly; the still-planned pairs
            // are re-derived from each placeholder's `parent`.
            records.extend([
                Record::Contains {
                    from: MODULE.to_string(),
                    to: FILE.to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: FILE.to_string(),
                    to: STRUCT.to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: FILE.to_string(),
                    to: FUNCTION.to_string(),
                    properties: NodeProperties::default(),
                },
            ]);
            records
        };
        let (assembled, _) = ingest_with_tail(planned, &opts, Some(&store), None, None).unwrap();

        // The per-kind realization matrix. Every kind is reported, so a RED run
        // names exactly which kinds the store-backed assembly fails to realize.
        let loc_key = |n: &apg::graph::Node| {
            n.location.as_ref().map(|l| {
                (
                    l.path.to_string_lossy().into_owned(),
                    l.start,
                    l.end,
                    l.start_line,
                    l.end_line,
                )
            })
        };
        let mut matrix: Vec<String> = Vec::new();
        let mut failed = false;
        for (label, fqn, kind) in [
            ("Module", MODULE, NodeKind::Module),
            ("File", FILE, NodeKind::File),
            ("Struct", STRUCT, NodeKind::Struct),
            ("Function", FUNCTION, NodeKind::Function),
        ] {
            let want = &reference.nodes[fqn];
            let Some(got) = assembled.nodes.get(fqn) else {
                failed = true;
                matrix.push(format!(
                    "{label:<8} RED    `{fqn}` ABSENT from the assembly"
                ));
                continue;
            };
            let mut problems: Vec<String> = Vec::new();
            if got.kind != kind {
                problems.push(format!("kind {:?} (want {kind:?})", got.kind));
            }
            if got.status.as_deref() == Some("planned") {
                problems.push(
                    "status still `planned` — the placeholder masked the cached declaration"
                        .to_string(),
                );
            } else if got.status.is_some() {
                problems.push(format!("status {:?} (want cleared)", got.status));
            }
            if loc_key(got) != loc_key(want) {
                problems.push(format!(
                    "location {:?} (want {:?})",
                    loc_key(got),
                    loc_key(want)
                ));
            }
            if problems.is_empty() {
                matrix.push(format!("{label:<8} GREEN  `{fqn}` realized"));
            } else {
                failed = true;
                matrix.push(format!(
                    "{label:<8} RED    `{fqn}`: {}",
                    problems.join("; ")
                ));
            }
        }
        assert!(
            !failed,
            "a stored declaration must supersede the planned placeholder for all four kinds:\n{}",
            matrix.join("\n")
        );

        // The still-planned half: a placeholder no stored declaration fills keeps
        // `status: planned`, its location-less row, and its `Contains` edges in
        // the assembled graph.
        for (label, fqn, kind) in [
            ("Module", FUTURE_MODULE, NodeKind::Module),
            ("File", FUTURE_FILE, NodeKind::File),
            ("Function", FUTURE_FN, NodeKind::Function),
        ] {
            let got = assembled.nodes.get(fqn).unwrap_or_else(|| {
                panic!("{label} `{fqn}` must survive the cache merge as a placeholder")
            });
            assert_eq!(
                got.kind, kind,
                "{label} `{fqn}` must keep its {kind:?} kind"
            );
            assert_eq!(
                got.status.as_deref(),
                Some("planned"),
                "{label} `{fqn}` must stay `planned`: no cached declaration supersedes it"
            );
            assert!(
                got.location.is_none(),
                "{label} `{fqn}` must stay location-less like the plan store's placeholder"
            );
        }
        for (from, to) in [(FUTURE_MODULE, FUTURE_FILE), (FILE, FUTURE_FN)] {
            assert!(
                assembled
                    .contains
                    .contains(&(from.to_string(), to.to_string())),
                "the still-planned `{from}` -> `{to}` Contains edge must survive the cache merge"
            );
        }

        // The database is the artifact both consumers read: the assembled
        // `db.lbug` must be table- and row-equal to the direct-ingest
        // reference's. `ingest_with_tail` feeds the stored stream's facts
        // (including its `Record::Module`) through a `lang_switch`, so the
        // assembly carries the `rust` `Language` root and its
        // `rust -> rust.diagcrate` edge exactly as the reference does — the
        // stored-stream replay is pinned by
        // `reused_stream_replays_its_language_root_and_module_rows`. The Module
        // ROW itself is realized from the stored declaration, superseding its
        // planned placeholder.
        let assembled_db = dir.join("assembled").join("db.lbug");
        build_db(&assembled_db, &assembled);

        let reference_counts = db_table_counts(&reference_db);
        let assembled_counts = db_table_counts(&assembled_db);
        for table in ["Module", "File", "Struct", "Function"] {
            assert_eq!(
                assembled_counts.get(table),
                reference_counts.get(table),
                "the {table} table must hold as many rows as a no-reuse full rebuild"
            );
        }
        assert_eq!(
            db_code_rows(&assembled_db),
            db_code_rows(&reference_db),
            "every Module/File/Struct/Function row (identity, location, code_type, status) must \
             equal a no-reuse full rebuild's"
        );

        // Each realized planned node's own row: status CLEARED and the stored
        // location FILLED, identical to the direct-ingest reference row (a
        // Module is location-less by model).
        for (label, fqn) in [
            ("Module", MODULE),
            ("File", FILE),
            ("Struct", STRUCT),
            ("Function", FUNCTION),
        ] {
            let got = db_node_row(&assembled_db, label, fqn);
            assert_eq!(
                got,
                db_node_row(&reference_db, label, fqn),
                "{label} `{fqn}` row must equal a no-reuse full rebuild's"
            );
            assert_eq!(
                got.last().map(String::as_str),
                Some(""),
                "{label} `{fqn}` must not carry `status: planned`"
            );
        }

        // Each still-planned node's own row: identity kept, `status: planned`
        // intact, identical to the direct-ingest reference row (which was given
        // the same placeholders).
        for (label, fqn) in [
            ("Module", FUTURE_MODULE),
            ("File", FUTURE_FILE),
            ("Function", FUTURE_FN),
        ] {
            let got = db_node_row(&assembled_db, label, fqn);
            assert_eq!(
                got,
                db_node_row(&reference_db, label, fqn),
                "still-planned {label} `{fqn}` row must equal a no-reuse full rebuild's"
            );
            assert_eq!(
                got.last().map(String::as_str),
                Some("planned"),
                "still-planned {label} `{fqn}` must keep `status: planned` in db.lbug"
            );
        }

        // Its incident edges, both halves: every code-side `Contains` pair must
        // equal the direct-ingest reference's, and the three edges the
        // placeholder records declared survive the stored declaration
        // superseding it — as do the still-planned pairs (Module -> planned
        // File, realized File -> planned Function).
        for (from, to) in [
            ("Module", "File"),
            ("File", "Struct"),
            ("File", "Function"),
            ("Struct", "Function"),
        ] {
            assert_eq!(
                db_contains_pairs(&assembled_db, from, to),
                db_contains_pairs(&reference_db, from, to),
                "the {from} -> {to} Contains edges must equal a no-reuse full rebuild's"
            );
        }
        for (from, to, a, b) in [
            ("Module", "File", MODULE, FILE),
            ("File", "Struct", FILE, STRUCT),
            ("File", "Function", FILE, FUNCTION),
            ("Module", "File", FUTURE_MODULE, FUTURE_FILE),
            ("File", "Function", FILE, FUTURE_FN),
        ] {
            assert!(
                db_contains_pairs(&assembled_db, from, to)
                    .contains(&vec![a.to_string(), b.to_string()]),
                "the assembled database must carry the {from} -> {to} edge \
                 `{a}` -> `{b}`"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stored Struct `csharp.Acme.Foo` shadows the Module `Acme.Foo` its
    /// sibling file emits, exactly as Pass B2's "type beats module" does on a
    /// full ingest; the store-backed assembly equals the direct ingest.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/fact store dir); run via cargo test-e2e"]
    fn cached_type_beats_fresh_same_fqn_module() {
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let cs = || Record::LangSwitch {
            language: "csharp".to_string(),
        };
        let module = |fqn: &str| Record::Module {
            fqn: fqn.to_string(),
        };
        let p1 = || {
            vec![
                module("Acme"),
                file_rec("cs/Foo.cs", "Acme", 10),
                srec("f0", "Acme", "Foo", "cs/Foo.cs"),
                frec("f1", "Acme.Foo", "M", "cs/Foo.cs"),
                Record::Contains {
                    from: "f0".to_string(),
                    to: "f1".to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let p2 = |use_to: &str| {
            vec![
                module("Acme"),
                module("Acme.Foo"),
                file_rec("cs/Bar.cs", "Acme.Foo", 10),
                srec("b0", "Acme.Foo", "Bar", "cs/Bar.cs"),
                Record::Uses {
                    from: "b0".to_string(),
                    to: use_to.to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let edges = |g: &apg::graph::Graph| -> BTreeSet<(&'static str, String, String)> {
            let mut set = BTreeSet::new();
            for (kind, pairs) in [
                ("contains", &g.contains),
                ("calls", &g.calls),
                ("uses", &g.uses),
                ("unresolved_uses", &g.unresolved_uses),
            ] {
                set.extend(pairs.iter().map(|(a, b)| (kind, a.clone(), b.clone())));
            }
            set.extend(
                g.unresolved_calls
                    .iter()
                    .map(|(a, b, _)| ("unresolved_calls", a.clone(), b.clone())),
            );
            set
        };
        let nodes = |g: &apg::graph::Graph| -> BTreeSet<(String, String)> {
            g.nodes
                .iter()
                .map(|(fqn, n)| (fqn.clone(), format!("{:?}", n.kind)))
                .collect()
        };
        let check = |g: &apg::graph::Graph, run: &str| {
            assert_eq!(
                g.nodes.get("csharp.Acme.Foo").map(|n| n.kind),
                Some(NodeKind::Struct),
                "{run}: {:?}",
                nodes(g)
            );
            let c = |a: &str, b: &str| g.contains.contains(&(a.to_string(), b.to_string()));
            assert!(
                c("csharp.Acme.Foo", "csharp.Acme.Foo.M"),
                "{run}: {:?}",
                g.contains
            );
            assert!(
                g.uses.contains(&(
                    "csharp.Acme.Foo.Bar".to_string(),
                    "csharp.Acme.Foo".to_string()
                )),
                "{run}: {:?}",
                g.uses
            );
            assert!(
                !g.nodes
                    .iter()
                    .any(|(f, n)| f == "csharp.Acme.Foo" && n.kind == NodeKind::Module),
                "{run}: no Module csharp.Acme.Foo"
            );
            assert!(
                !g.contains.iter().any(|(_, b)| b == "cs/Bar.cs"),
                "{run}: cs/Bar.cs has no contains in-edge: {:?}",
                g.contains
            );
            assert!(!c("csharp", "csharp.Acme.Foo"), "{run}");
            assert!(!c("csharp.Acme", "csharp.Acme.Foo"), "{run}");
        };

        // (a) Full stream, Bar→Foo Uses by Foo's opaque id.
        let mut facts = p1();
        facts.extend(p2("f0"));
        let mut records = vec![cs()];
        records.extend(facts.clone());
        let (full, _) = ingest(records, &opts, None);
        check(&full, "full");

        // (b) The same stream facts read back from the fact store assemble to
        // the same graph and edges.
        let dir = scratch_dir("type-beats-mod");
        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "csharp", &facts);
        let (assembled, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();
        check(&assembled, "store-assembled");
        assert_eq!(nodes(&assembled), nodes(&full));
        assert_eq!(edges(&assembled), edges(&full));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Struct beats a Function at the same FQN — global type `Acme`'s method
    /// `Foo` and namespace `Acme`'s type `Foo` both render `csharp.Acme.Foo` —
    /// in both a direct ingest and the store-backed assembly.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/fact store dir); run via cargo test-e2e"]
    fn cached_struct_beats_fresh_same_fqn_function() {
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let cs = || Record::LangSwitch {
            language: "csharp".to_string(),
        };
        let edge = |kind: &str, from: &str, to: &str| {
            let (from, to, properties) = (from.to_string(), to.to_string(), Default::default());
            match kind {
                "contains" => Record::Contains {
                    from,
                    to,
                    properties,
                },
                "calls" => Record::Calls {
                    from,
                    to,
                    properties,
                },
                _ => Record::Uses {
                    from,
                    to,
                    properties,
                },
            }
        };
        // cs/A.cs: global type Acme { Foo() uses Bar, calls Baz; Baz() calls Foo }.
        let a = |bar: Option<&str>| {
            let mut r = vec![
                file_rec("cs/A.cs", "", 10),
                srec("a0", "", "Acme", "cs/A.cs"),
                frec("a1", "Acme", "Foo", "cs/A.cs"),
                frec("a2", "Acme", "Baz", "cs/A.cs"),
                edge("contains", "a0", "a1"),
                edge("contains", "a0", "a2"),
                edge("calls", "a1", "a2"),
                edge("calls", "a2", "a1"),
            ];
            r.extend(bar.map(|b| edge("uses", "a1", b)));
            r
        };
        // cs/B.cs: namespace Acme { type Foo; type Bar }.
        let b = || {
            vec![
                Record::Module {
                    fqn: "Acme".to_string(),
                },
                file_rec("cs/B.cs", "Acme", 10),
                srec("b1", "Acme", "Foo", "cs/B.cs"),
                srec("b2", "Acme", "Bar", "cs/B.cs"),
            ]
        };
        // cs/C.cs: global type User { Run() uses Acme.Foo }.
        let c = |foo: &str| {
            vec![
                file_rec("cs/C.cs", "", 10),
                srec("c0", "", "User", "cs/C.cs"),
                frec("c1", "User", "Run", "cs/C.cs"),
                edge("contains", "c0", "c1"),
                edge("uses", "c1", foo),
            ]
        };
        let edges = |g: &apg::graph::Graph| -> BTreeSet<(&'static str, String, String)> {
            let mut set = BTreeSet::new();
            for (kind, pairs) in [
                ("contains", &g.contains),
                ("calls", &g.calls),
                ("uses", &g.uses),
                ("unresolved_uses", &g.unresolved_uses),
            ] {
                set.extend(pairs.iter().map(|(a, b)| (kind, a.clone(), b.clone())));
            }
            set.extend(
                g.unresolved_calls
                    .iter()
                    .map(|(a, b, _)| ("unresolved_calls", a.clone(), b.clone())),
            );
            set
        };
        let nodes = |g: &apg::graph::Graph| -> BTreeSet<(String, String)> {
            g.nodes
                .iter()
                .map(|(fqn, n)| (fqn.clone(), format!("{:?}", n.kind)))
                .collect()
        };
        let foo = "csharp.Acme.Foo".to_string();

        // (a) Full stream, opaque-id edges.
        let mut facts = a(Some("b2"));
        facts.extend(b());
        facts.extend(c("b1"));
        let mut records = vec![cs()];
        records.extend(facts.clone());
        let (full, _) = ingest(records, &opts, None);
        assert_eq!(
            full.nodes.get(&foo).map(|n| n.kind),
            Some(NodeKind::Struct),
            "{:?}",
            nodes(&full)
        );
        assert!(
            full.contains
                .contains(&("cs/B.cs".to_string(), foo.clone())),
            "contains-in from B: {:?}",
            full.contains
        );
        assert!(
            full.uses
                .contains(&("csharp.User.Run".to_string(), foo.clone())),
            "User's uses-in: {:?}",
            full.uses
        );
        let full_edges = edges(&full);
        for (kind, a, b) in &full_edges {
            assert!(
                !(*kind == "contains" && *b == foo && a != "cs/B.cs"),
                "shadowed method's contains-in {a} -> {b}"
            );
            assert!(
                !(a == &foo && *kind != "contains"),
                "shadowed method's own {kind} {a} -> {b}"
            );
            assert!(
                !(*kind == "calls" && b == &foo),
                "a call into the shadowed method {a} -> {b}"
            );
        }

        // (b) The same stream facts read back from the fact store assemble to
        // the same graph and edges: the stored Struct Foo still beats the
        // Function Foo.
        let dir = scratch_dir("struct-beats-fn");
        let store = apg::cache::FactStore::at(dir.join("facts"));
        write_stream(&store, "csharp", &facts);
        let (assembled, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();
        assert_eq!(nodes(&assembled), nodes(&full), "store-assembled");
        assert_eq!(edges(&assembled), full_edges, "store-assembled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A COBOL `kind=copy` uses target is an absolute copybook path. Pass A must
    /// leave it unrooted. The fixture makes the root module `""` known for
    /// `cobol`, which arms the root-level fallback (`cobol..` + path) that would
    /// otherwise rewrite the target to `cobol../abs/...` and drop the edge.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn cobol_copy_uses_target_survives_root_module_fallback() {
        let base = std::env::temp_dir().join(format!("apg-cobol-copy-{}", std::process::id()));
        let prog = base.join("PROG.cbl").to_string_lossy().into_owned();
        let copy = base
            .join("copy")
            .join("CPY.cpy")
            .to_string_lossy()
            .into_owned();
        let kind_copy: NodeProperties = [("kind".to_string(), "copy".to_string())]
            .into_iter()
            .collect();
        let records = vec![
            Record::LangSwitch {
                language: "cobol".to_string(),
            },
            Record::Module { fqn: String::new() },
            file_rec(&prog, "", 10),
            file_rec(&copy, "", 5),
            srec("cb1", "", "PROG", &prog),
            Record::Uses {
                from: "cb1".to_string(),
                to: copy,
                properties: kind_copy.clone(),
            },
        ];
        let (graph, report) = ingest(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "cobol",
                config: None,
                base: Some(base.as_path()),
                ignore: None,
                stamps: None,
            },
            None,
        );
        assert_eq!(report.skipped, 0);
        // The root-level program is rooted by the empty root module (`cobol.`).
        assert_eq!(
            graph.nodes.get("cobol..PROG").map(|n| n.kind),
            Some(NodeKind::Struct)
        );
        // The copybook target is the repo-relative File identity, never rewritten
        // into the fallback's `cobol../abs/...` form.
        assert!(
            !graph.nodes.keys().any(|k| k.starts_with("cobol../")),
            "no fallback-rooted path may leak: {:?}",
            graph.nodes.keys().collect::<Vec<_>>()
        );
        assert!(
            graph
                .uses
                .contains(&("cobol..PROG".to_string(), "copy/CPY.cpy".to_string())),
            "the kind=copy uses must survive as Struct->File: {:?}",
            graph.uses
        );
        assert_eq!(
            graph.edge_properties.get(&(
                "uses",
                "cobol..PROG".to_string(),
                "copy/CPY.cpy".to_string()
            )),
            Some(&kind_copy),
            "the surviving copy edge keeps kind=copy"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A Struct→File
    /// `Uses` without `kind=copy` (absent, or any other kind) is dropped, while
    /// an ordinary Struct→Struct `Uses` is kept.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn non_copy_struct_to_file_uses_is_dropped_and_ordinary_uses_kept() {
        let base = std::env::temp_dir().join(format!("apg-cobol-noncopy-{}", std::process::id()));
        let prog = base.join("PROG.cbl").to_string_lossy().into_owned();
        let copy = base
            .join("copy")
            .join("CPY.cpy")
            .to_string_lossy()
            .into_owned();
        for kind in [None, Some("other")] {
            let properties: NodeProperties = kind
                .map(|k| ("kind".to_string(), k.to_string()))
                .into_iter()
                .collect();
            let records = vec![
                Record::LangSwitch {
                    language: "cobol".to_string(),
                },
                Record::Module { fqn: String::new() },
                file_rec(&prog, "", 40),
                file_rec(&copy, "", 12),
                srec("cb1", "", "PROG", &prog),
                srec("cb2", "", "HELPER", &prog),
                Record::Uses {
                    from: "cb1".to_string(),
                    to: copy.clone(),
                    properties,
                },
                Record::Uses {
                    from: "cb1".to_string(),
                    to: "cb2".to_string(),
                    properties: Default::default(),
                },
            ];
            let (graph, _) = ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "cobol",
                    config: None,
                    base: Some(base.as_path()),
                    ignore: None,
                    stamps: None,
                },
                None,
            );
            assert!(
                graph.uses.iter().all(|(_, b)| b != "copy/CPY.cpy"),
                "a Struct→File Uses without kind=copy ({kind:?}) must be dropped: {:?}",
                graph.uses
            );
            assert!(
                graph
                    .uses
                    .contains(&("cobol..PROG".to_string(), "cobol..HELPER".to_string())),
                "an ordinary Struct→Struct Uses must be unchanged ({kind:?}): {:?}",
                graph.uses
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// PowerShell `dot-source` / `import-module` uses targets are absolute
    /// script/module paths that must land as unrooted repo-relative File
    /// identities (never `ps.`-rooted), keeping their properties, whatever the
    /// opaque id prefix.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn ps_file_edge_uses_targets_survive_unrooted() {
        let base = std::env::temp_dir().join(format!("apg-ps-file-edge-{}", std::process::id()));
        let base_str = base.to_string_lossy().into_owned();
        let main = base.join("main.ps1").to_string_lossy().into_owned();
        let util = base
            .join("lib")
            .join("util.ps1")
            .to_string_lossy()
            .into_owned();
        let foo = base
            .join("mods")
            .join("Foo")
            .join("Foo.psm1")
            .to_string_lossy()
            .into_owned();
        let kind = |k: &str| -> NodeProperties {
            [("kind".to_string(), k.to_string())].into_iter().collect()
        };
        let run = |id: &str| {
            let records = vec![
                Record::LangSwitch {
                    language: "ps".to_string(),
                },
                Record::Module { fqn: String::new() },
                file_rec(&main, "", 10),
                file_rec(&util, "", 5),
                file_rec(&foo, "", 7),
                srec(id, "", "main.ps1", &main),
                Record::Uses {
                    from: id.to_string(),
                    to: util.clone(),
                    properties: kind("dot-source"),
                },
                Record::Uses {
                    from: id.to_string(),
                    to: foo.clone(),
                    properties: kind("import-module"),
                },
            ];
            ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "ps",
                    config: None,
                    base: Some(base.as_path()),
                    ignore: None,
                    stamps: None,
                },
                None,
            )
        };
        let (graph, report) = run("ps1");
        assert_eq!(report.skipped, 0);
        let script = "ps..main.ps1".to_string();
        for (target, k) in [
            ("lib/util.ps1", "dot-source"),
            ("mods/Foo/Foo.psm1", "import-module"),
        ] {
            let edge = (script.clone(), target.to_string());
            assert!(
                graph.uses.contains(&edge),
                "the kind={k} uses must survive as Struct->File: {:?}",
                graph.uses
            );
            assert_eq!(
                graph
                    .edge_properties
                    .get(&("uses", edge.0.clone(), edge.1.clone())),
                Some(&kind(k)),
                "the surviving {k} edge keeps its properties"
            );
        }
        let leaked = |s: &str| {
            ["ps.lib/", "ps..lib/", "ps.mods/"]
                .iter()
                .any(|p| s.starts_with(p))
                || s.contains(&base_str)
        };
        let endpoints: Vec<&String> = graph
            .nodes
            .keys()
            .chain(
                graph
                    .contains
                    .iter()
                    .chain(&graph.uses)
                    .chain(&graph.calls)
                    .flat_map(|(a, b)| [a, b]),
            )
            .collect();
        assert!(
            !endpoints.iter().any(|s| leaked(s)),
            "no File target may be ps-rooted or absolute: {endpoints:?}"
        );
        // The single-language default opaque prefix (`n1`) yields the same graph.
        let (again, again_report) = run("n1");
        assert_eq!(again_report.skipped, 0);
        let shape = |g: &apg::graph::Graph| {
            let mut nodes: Vec<(String, NodeKind)> =
                g.nodes.iter().map(|(k, n)| (k.clone(), n.kind)).collect();
            nodes.sort_by(|a, b| a.0.cmp(&b.0));
            let mut props: Vec<_> = g
                .edge_properties
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            props.sort_by(|a, b| a.0.cmp(&b.0));
            (nodes, g.contains.clone(), g.uses.clone(), props)
        };
        assert_eq!(shape(&again), shape(&graph));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A ps Struct→File `Uses` whose kind is absent, unknown, or not the exact
    /// lowercase file-edge kind is dropped; an ordinary Struct→Struct `Uses` stays.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn ps_non_file_edge_struct_to_file_uses_is_dropped() {
        let base = std::env::temp_dir().join(format!("apg-ps-nonfile-{}", std::process::id()));
        let main = base.join("main.ps1").to_string_lossy().into_owned();
        let other = base.join("other.ps1").to_string_lossy().into_owned();
        let util = base
            .join("lib")
            .join("util.ps1")
            .to_string_lossy()
            .into_owned();
        for kind in [None, Some("other"), Some("Dot-Source")] {
            let properties: NodeProperties = kind
                .map(|k| ("kind".to_string(), k.to_string()))
                .into_iter()
                .collect();
            let records = vec![
                Record::LangSwitch {
                    language: "ps".to_string(),
                },
                Record::Module { fqn: String::new() },
                file_rec(&main, "", 10),
                file_rec(&other, "", 8),
                file_rec(&util, "", 5),
                srec("ps1", "", "main.ps1", &main),
                srec("ps2", "", "other.ps1", &other),
                Record::Uses {
                    from: "ps1".to_string(),
                    to: util.clone(),
                    properties,
                },
                Record::Uses {
                    from: "ps1".to_string(),
                    to: "ps2".to_string(),
                    properties: Default::default(),
                },
            ];
            let (graph, _) = ingest(
                records,
                &IngestOptions {
                    blacklist: &[],
                    language: "ps",
                    config: None,
                    base: Some(base.as_path()),
                    ignore: None,
                    stamps: None,
                },
                None,
            );
            assert!(
                graph.uses.iter().all(|(_, b)| b != "lib/util.ps1"),
                "a ps Struct→File Uses with kind {kind:?} must be dropped: {:?}",
                graph.uses
            );
            assert!(
                graph
                    .uses
                    .contains(&("ps..main.ps1".to_string(), "ps..other.ps1".to_string())),
                "an ordinary ps Struct→Struct Uses must be kept ({kind:?}): {:?}",
                graph.uses
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Stored ps `dot-source`/`import-module` Struct→File uses (and the COBOL
    /// `copy` neighbour) keep their kind through the store-backed assembly and
    /// survive `finalize_graph`; a property-less Struct→File uses is still
    /// dropped.
    #[test]
    #[ignore = "e2e tier: real I/O (temp fact store); run via cargo test-e2e"]
    fn stored_ps_file_dependency_edges_keep_their_kind_through_store_assembly() {
        let kind = |k: &str| -> NodeProperties {
            [("kind".to_string(), k.to_string())].into_iter().collect()
        };
        let dir = scratch_dir("store-ps-kind");
        let store = apg::cache::FactStore::at(dir.join("facts"));

        write_stream(
            &store,
            "ps",
            &[
                Record::Module {
                    fqn: "scripts".to_string(),
                },
                file_rec("main.ps1", "scripts", 10),
                srec("m1", "scripts", "main.ps1", "main.ps1"),
                file_rec("other.ps1", "scripts", 10),
                srec("o1", "scripts", "other.ps1", "other.ps1"),
                file_rec("lib/util.ps1", "scripts", 5),
                file_rec("mods/Foo/Foo.psm1", "scripts", 7),
                Record::Uses {
                    from: "m1".to_string(),
                    to: "lib/util.ps1".to_string(),
                    properties: kind("dot-source"),
                },
                Record::Uses {
                    from: "m1".to_string(),
                    to: "mods/Foo/Foo.psm1".to_string(),
                    properties: kind("import-module"),
                },
                Record::Uses {
                    from: "o1".to_string(),
                    to: "lib/util.ps1".to_string(),
                    properties: NodeProperties::default(),
                },
            ],
        );
        write_stream(
            &store,
            "cobol",
            &[
                Record::Module {
                    fqn: "prog".to_string(),
                },
                file_rec("PROG.cbl", "prog", 10),
                srec("p1", "prog", "PROG", "PROG.cbl"),
                file_rec("copy/CPY.cpy", "prog", 5),
                Record::Uses {
                    from: "p1".to_string(),
                    to: "copy/CPY.cpy".to_string(),
                    properties: kind("copy"),
                },
            ],
        );
        let (graph, _) = ingest_with_tail(
            Vec::<Record>::new(),
            &IngestOptions {
                blacklist: &[],
                language: "ps",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            Some(&store),
            None,
            None,
        )
        .unwrap();

        let kinded = [
            ("ps.scripts.main.ps1", "lib/util.ps1", "dot-source"),
            ("ps.scripts.main.ps1", "mods/Foo/Foo.psm1", "import-module"),
            ("cobol.prog.PROG", "copy/CPY.cpy", "copy"),
        ];
        for (from, to, k) in kinded {
            let edge = (from.to_string(), to.to_string());
            assert!(
                graph.uses.contains(&edge),
                "the stored kind={k} Struct->File uses must survive: {:?}",
                graph.uses
            );
            assert_eq!(
                graph
                    .edge_properties
                    .get(&("uses", edge.0.clone(), edge.1.clone())),
                Some(&kind(k)),
                "the stored {k} edge keeps exactly its properties"
            );
        }
        assert!(
            !graph.uses.iter().any(|(a, _)| a == "ps.scripts.other.ps1"),
            "a property-less stored Struct->File uses is still dropped: {:?}",
            graph.uses
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir); run via cargo test-e2e"]
    fn namespace_less_csharp_file_is_contained_by_its_language() {
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let in_edges = |graph: &apg::graph::Graph, file: &str| -> BTreeSet<String> {
            graph
                .contains
                .iter()
                .filter(|(_, b)| b == file)
                .map(|(a, _)| a.clone())
                .collect()
        };
        // (a) Mixed stream: only the csharp empty parent roots under its
        // Language; go's stays uncontained, md's lands under the `md.` root.
        let records = vec![
            Record::LangSwitch {
                language: "csharp".to_string(),
            },
            Record::Module {
                fqn: "Acme.App".to_string(),
            },
            file_rec("cs/Top.cs", "", 10),
            file_rec("cs/Named.cs", "Acme.App", 20),
            Record::LangSwitch {
                language: "go".to_string(),
            },
            file_rec("go/orphan.go", "", 5),
            Record::LangSwitch {
                language: "md".to_string(),
            },
            Record::Module { fqn: String::new() },
            file_rec("README.md", "", 3),
        ];
        let (graph, _) = ingest(records, &opts, None);
        assert_eq!(
            graph.nodes.get("csharp").map(|n| n.kind),
            Some(NodeKind::Language)
        );
        assert_eq!(
            in_edges(&graph, "cs/Top.cs"),
            BTreeSet::from(["csharp".to_string()]),
            "the namespace-less C# file hangs off the csharp Language"
        );
        assert_eq!(
            in_edges(&graph, "cs/Named.cs"),
            BTreeSet::from(["csharp.Acme.App".to_string()]),
            "the namespaced C# file sits under its rooted module only"
        );
        assert!(graph.nodes.contains_key("go/orphan.go"));
        assert!(
            in_edges(&graph, "go/orphan.go").is_empty(),
            "a go empty parent stays uncontained"
        );
        assert_eq!(
            in_edges(&graph, "README.md"),
            BTreeSet::from(["md.".to_string()]),
            "the md repo-root file sits under the `md.` root module"
        );

        // (b) All-namespace-less csharp stream: no Module record at all.
        let records = vec![
            Record::LangSwitch {
                language: "csharp".to_string(),
            },
            file_rec("Program.cs", "", 4),
        ];
        let (graph, _) = ingest(records, &opts, None);
        let languages: Vec<&str> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.kind == NodeKind::Language)
            .map(|(fqn, _)| fqn.as_str())
            .collect();
        assert_eq!(
            languages,
            vec!["csharp"],
            "exactly one csharp Language node"
        );
        assert!(
            graph
                .contains
                .contains(&("csharp".to_string(), "Program.cs".to_string())),
            "Program.cs is contained by its Language, not left uncontained"
        );
    }

    /// Global-namespace C# types (empty parent) root
    /// at the bare `csharp` Language id — in a direct stream, through a stored
    /// stream's canonical-FQN edges, and beside collision-qualified project
    /// modules.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool/fact store dir); run via cargo test-e2e"]
    fn global_namespace_csharp_types_root_under_csharp() {
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let cs = || Record::LangSwitch {
            language: "csharp".to_string(),
        };
        let a_records = || {
            vec![
                file_rec("cs/A.cs", "", 10),
                srec("a0", "", "Alpha", "cs/A.cs"),
                srec("a1", "Alpha", "Inner", "cs/A.cs"),
                srec("a2", "", "Alpha`1", "cs/A.cs"),
                frec("a3", "Alpha", "M", "cs/A.cs"),
            ]
        };
        let b_records = |call_to: &str, use_to: &str| {
            vec![
                file_rec("cs/B.cs", "", 10),
                srec("b0", "", "Beta", "cs/B.cs"),
                frec("b1", "Beta", "Run", "cs/B.cs"),
                Record::Calls {
                    from: "b1".to_string(),
                    to: call_to.to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Uses {
                    from: "b1".to_string(),
                    to: use_to.to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        };

        // (a) Full stream with opaque-id edges.
        let mut records = vec![cs()];
        records.extend(a_records());
        records.extend(b_records("a3", "a0"));
        let (full, _) = ingest(records, &opts, None);
        for (fqn, kind) in [
            ("csharp.Alpha", NodeKind::Struct),
            ("csharp.Alpha.Inner", NodeKind::Struct),
            ("csharp.Alpha`1", NodeKind::Struct),
            ("csharp.Beta", NodeKind::Struct),
            ("csharp.Alpha.M", NodeKind::Function),
        ] {
            assert_eq!(
                full.nodes.get(fqn).map(|n| n.kind),
                Some(kind),
                "{fqn}: {:?}",
                full.nodes.keys().collect::<Vec<_>>()
            );
        }
        for fqn in full.nodes.keys() {
            assert!(!fqn.starts_with('.'), "unrooted FQN `{fqn}`");
            assert!(
                !fqn.starts_with("csharp..") && !fqn.starts_with("csharp.csharp"),
                "malformed or twice-rooted FQN `{fqn}`"
            );
        }
        for file in ["cs/A.cs", "cs/B.cs"] {
            assert!(
                full.contains
                    .contains(&("csharp".to_string(), file.to_string())),
                "csharp -> {file}: {:?}",
                full.contains
            );
        }
        let call = ("csharp.Beta.Run".to_string(), "csharp.Alpha.M".to_string());
        let used = ("csharp.Beta.Run".to_string(), "csharp.Alpha".to_string());
        assert!(full.calls.contains(&call), "{:?}", full.calls);
        assert!(full.uses.contains(&used), "{:?}", full.uses);

        // (b) Store-backed: the same stream facts read back from the fact store
        // — with cs/B.cs's cross-stream edges carrying the UNROOTED canonical
        // FQNs — assemble to the same calls/uses/containment as the direct
        // ingest.
        let dir = scratch_dir("global-cs");
        let store = apg::cache::FactStore::at(dir.join("facts"));
        let mut stored = a_records();
        stored.extend(b_records("Alpha.M", "Alpha"));
        write_stream(&store, "csharp", &stored);
        let (assembled, _) =
            ingest_with_tail(Vec::<Record>::new(), &opts, Some(&store), None, None).unwrap();
        assert!(assembled.calls.contains(&call), "{:?}", assembled.calls);
        assert!(assembled.uses.contains(&used), "{:?}", assembled.uses);
        assert_eq!(assembled.calls, full.calls);
        assert_eq!(assembled.uses, full.uses);
        assert_eq!(assembled.contains, full.contains);
        let _ = std::fs::remove_dir_all(&dir);

        // (c) Collision-qualified global pair: one Alpha under each project.
        let base = Path::new("/r");
        let records = vec![
            cs(),
            Record::Module {
                fqn: "/r/P1/P1.csproj".to_string(),
            },
            Record::Module {
                fqn: "/r/P2/P2.csproj".to_string(),
            },
            file_rec("/r/P1/A.cs", "/r/P1/P1.csproj", 10),
            file_rec("/r/P2/A.cs", "/r/P2/P2.csproj", 10),
            srec("p1", "/r/P1/P1.csproj", "Alpha", "/r/P1/A.cs"),
            srec("p2", "/r/P2/P2.csproj", "Alpha", "/r/P2/A.cs"),
        ];
        let (graph, _) = ingest(
            records,
            &IngestOptions {
                base: Some(base),
                ..opts
            },
            None,
        );
        let of_kind = |kind: NodeKind| -> BTreeSet<&str> {
            graph
                .nodes
                .iter()
                .filter(|(_, n)| n.kind == kind)
                .map(|(fqn, _)| fqn.as_str())
                .collect()
        };
        assert_eq!(
            of_kind(NodeKind::Module),
            BTreeSet::from(["csharp.P1/P1.csproj", "csharp.P2/P2.csproj"]),
            "no trailing-dot module"
        );
        assert_eq!(
            of_kind(NodeKind::Struct),
            BTreeSet::from(["csharp.P1/P1.csproj.Alpha", "csharp.P2/P2.csproj.Alpha"]),
            "two distinct collision-qualified Alphas"
        );
    }

    /// The shared fact store holds one record and standard fact set per
    /// language, replaced wholesale by the scanner run that last emitted that
    /// language. A changed-tree scan assembles every language from that store —
    /// whether or not its scanner ran — targeting only the streams whose stored
    /// file map or record differs from the current filtered snapshot. Its
    /// database must equal a FORCED full scan of the same tree on every table.
    /// A second worktree of the same checkout shares the store: its cold scan
    /// observes a different yaml file set, so it targets only yaml (a file-map
    /// difference) and stores its replacement wholesale. Main's md-only edit
    /// then targets md (changed) plus yaml (its stored file map holds the other
    /// worktree's extra path), re-emits both, and restores main's yaml record
    /// and fact set wholesale; sh and misc stay skipped with their stored facts
    /// assembled as-is. Once main's yaml is restored, the later committed
    /// md-only edit targets only md; the forced rebuild targets the present-file
    /// streams and full-loads.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/two worktrees/spawned apg/db.lbug); run via cargo test-e2e"]
    fn incremental_scan_equals_a_forced_full_scan_across_a_shared_store() {
        use apg::testutil::{ApgCommand, Repo};

        let repo = Repo::new("p3-shared-store-parity");
        let scratch = repo
            .root
            .parent()
            .expect("the repo has a parent scratch dir");
        let tag = format!(
            "{}-{}",
            repo.root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            std::process::id()
        );
        let home = scratch.join(format!("{tag}-home"));
        std::fs::create_dir_all(&home).unwrap();

        // Three structural languages plus the fixture's `.gitignore` (misc): a
        // cold scan spawns the present-file languages (md, sh, yaml and misc).
        repo.write("docs/a.md", "# A\n\nfirst\n");
        repo.write("scripts/run.sh", "#!/bin/sh\necho hi\n");
        repo.write("conf/app.yaml", "app: one\n");
        repo.commit_all("source");

        let run = |dir: &Path, args: &[&str]| {
            ApgCommand::new(args)
                .cwd(dir)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let scan = |dir: &Path, args: &[&str]| -> String {
            let out = run(dir, args);
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(
                out.status.success(),
                "scan {args:?} in {}: {err}",
                dir.display()
            );
            err
        };
        let db_of = |dir: &Path| {
            dir.join(apg::specs::LAYOUT)
                .join(apg::specs::TRANS)
                .join("db.lbug")
        };
        let spawns_of = |log: &str| -> Vec<String> {
            log.lines()
                .filter_map(|l| {
                    l.strip_prefix("[scan] running ")
                        .and_then(|r| r.strip_suffix(" frontend..."))
                        .map(str::to_string)
                })
                .collect()
        };
        let stored_records = |dir: &Path| -> BTreeMap<String, apg::cache::LanguageRecord> {
            let store = apg::cache::FactStore::resolve(&dir.join(apg::specs::LAYOUT)).unwrap();
            store
                .language_records()
                .unwrap()
                .into_iter()
                .map(|(language, record, _facts)| (language, record))
                .collect()
        };

        // (1) The main checkout's cold scan spawns the present-file streams and
        // records one record plus standard fact set per language in the shared
        // store.
        let cold = scan(&repo.root, &["scan", "."]);
        assert!(
            cold.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold}"
        );
        let after_cold = stored_records(&repo.root);

        // (2) A second worktree of the SAME checkout shares the store
        // (`<git-common-dir>/apg`) and observes a DIFFERENT yaml file set
        // (`other/extra.yaml` added). Its scan targets only the stream whose
        // stored file map differs — yaml — and writes its record and fact set
        // wholesale, replacing main's yaml; md, sh and misc have identical file
        // maps and stay skipped with their stored facts assembled as-is.
        let wt = repo.start_project("other");
        std::fs::create_dir_all(wt.join("other")).unwrap();
        std::fs::write(wt.join("other/extra.yaml"), "app: two\n").unwrap();
        let other = scan(&wt, &["scan", "."]);
        assert!(
            other.contains("[load] writing parquet load files"),
            "the second worktree's scan must full-load: {other}"
        );
        assert!(
            db_of(&wt).exists(),
            "the second worktree must land its own database"
        );
        let other_spawns = spawns_of(&other);
        assert_eq!(
            other_spawns,
            vec!["yaml"],
            "the second worktree must target only yaml (its added file is a file-map difference): {other}"
        );
        let after_other = stored_records(&repo.root);
        assert_eq!(
            after_other["yaml"]
                .file_map
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["conf/app.yaml".to_string(), "other/extra.yaml".to_string()],
            "the second worktree's yaml record must be stored wholesale with both observed files"
        );
        for lang in ["md", "sh", "misc"] {
            assert_eq!(
                after_other[lang], after_cold[lang],
                "the second worktree must not rewrite {lang}'s stored record: its file map matches"
            );
        }

        // (3) A localized md body edit in main. Main's filtered snapshot no
        // longer holds the other worktree's extra yaml path, so the stored yaml
        // file map differs from main's current one (a removed path) and yaml is
        // targeted beside md (modified). Both streams re-emit their record and
        // fact set wholesale — restoring main's yaml record and fact set and
        // dropping the other worktree's — while sh and misc stay skipped with
        // their stored facts used as-is. Every language is still assembled from
        // the store, publishing through the one full bulk load; nothing from
        // the other worktree's yaml replacement can reach the database.
        repo.write("docs/a.md", "# A\n\nsecond\n");
        let incremental = scan(&repo.root, &["scan", "."]);
        let incremental_spawns = spawns_of(&incremental);
        assert_eq!(
            incremental_spawns,
            vec!["md", "yaml"],
            "the md edit must target md (changed) plus yaml (its file map differs by the other worktree's added file): {incremental}"
        );
        assert!(
            !incremental.contains("[scan] WARNING: language"),
            "after md and yaml are rewritten no stream may be left stale: {incremental}"
        );
        assert!(
            incremental.contains("[load] writing parquet load files"),
            "the localized md rescan must full-load: {incremental}"
        );
        let after_md = stored_records(&repo.root);
        assert_eq!(
            after_md["yaml"].file_map, after_cold["yaml"].file_map,
            "the yaml stream must be replaced wholesale, restoring main's file map"
        );
        assert_ne!(
            after_md["yaml"].file_map, after_other["yaml"].file_map,
            "the other worktree's yaml file map must not survive the restore"
        );
        assert_ne!(
            after_md["md"].file_map, after_cold["md"].file_map,
            "the md record must pick up the edited file's OID"
        );
        for lang in ["sh", "misc"] {
            assert_eq!(
                after_md[lang], after_cold[lang],
                "the md edit must not rewrite {lang}'s stored record"
            );
        }

        let snapshot = scratch.join(format!("{tag}-snapshot"));
        std::fs::create_dir_all(&snapshot).unwrap();
        let incremental_db = snapshot.join("incremental.lbug");
        std::fs::copy(db_of(&repo.root), &incremental_db).unwrap();

        // (4) FORCE a full rebuild of the SAME tree without clearing the store,
        // so the per-stream records and fact sets stay in place. The forced
        // rebuild targets every stream in play and full-loads.
        let forced = scan(&repo.root, &["scan", ".", "--force"]);
        assert!(
            forced.contains("[load] writing parquet load files"),
            "the forced rebuild must full-load: {forced}"
        );
        assert_eq!(
            spawns_of(&forced),
            vec!["md", "sh", "yaml", "misc"],
            "the forced rebuild must target every stream in play: {forced}"
        );
        let after_forced = stored_records(&repo.root);

        // (5) The oracle: identical code-node rows (identity, location,
        // code_type, status), identical table counts and unresolved rows,
        // identical Language roots and identical containment — every language
        // assembled from the store, with main's yaml record and fact set
        // restored wholesale and nothing from the other worktree in the db.
        let code = db_code_rows(&incremental_db);
        for label in ["Module", "File", "Struct"] {
            assert!(
                !code[label].is_empty(),
                "the code-table oracle must see {label} rows: {code:?}"
            );
        }
        assert_eq!(
            code,
            db_code_rows(&db_of(&repo.root)),
            "every Module/File/Struct/Function row must equal the forced full rebuild's"
        );
        assert_eq!(
            db_table_counts(&incremental_db),
            db_table_counts(&db_of(&repo.root)),
            "every table's row count must equal the forced full rebuild's"
        );
        assert_eq!(
            db_unresolved_rows(&incremental_db),
            db_unresolved_rows(&db_of(&repo.root)),
            "every UnresolvedTarget row must equal the forced full rebuild's"
        );
        let languages = db_language_rows(&incremental_db);
        assert_eq!(
            languages,
            db_language_rows(&db_of(&repo.root)),
            "every Language root must equal the forced full rebuild's"
        );
        for lang in ["md", "yaml", "sh"] {
            assert!(
                languages.contains(&vec![lang.to_string()]),
                "the {lang} root must be present: {languages:?}"
            );
        }
        let containment = db_containment_rows(&incremental_db);
        assert!(
            !containment.is_empty(),
            "the containment oracle must see edges"
        );
        assert_eq!(
            containment,
            db_containment_rows(&db_of(&repo.root)),
            "every containment edge must equal the forced full rebuild's"
        );
        assert!(
            code["File"].iter().any(|r| r[0] == "conf/app.yaml"),
            "the re-emitted yaml stream must restore main's own yaml file: {:?}",
            code["File"]
        );
        assert!(
            !code["Module"].iter().any(|r| r[0] == "yaml.other"),
            "the other worktree's yaml module must not appear: {:?}",
            code["Module"]
        );
        assert!(
            !code["File"].iter().any(|r| r[0] == "other/extra.yaml"),
            "the other worktree's yaml file must not appear: {:?}",
            code["File"]
        );

        // (6) POST-COMMIT ARM: commit a second localized md edit so the tree is
        // CLEAN at a new committed HEAD. The committed file's OID differs in
        // main's snapshot, so only md's file map differs from the store — sh,
        // yaml and misc match — and only the md stream is targeted. The scan
        // still assembles every language from the store and publishes through
        // the one full bulk load.
        repo.write("docs/a.md", "# A\n\nthird\n");
        repo.commit_all("third");
        assert!(
            repo.is_clean(),
            "the post-commit arm must start from a clean committed tree"
        );
        let committed = scan(&repo.root, &["scan", "."]);
        let committed_spawns = spawns_of(&committed);
        assert_eq!(
            committed_spawns,
            vec!["md"],
            "the committed md-only edit must target only md: {committed}"
        );
        assert!(
            !committed.contains("[scan] WARNING: language"),
            "after the md rewrite no stream may be left stale: {committed}"
        );
        assert!(
            committed.contains("[load] writing parquet load files"),
            "the committed md scan must full-load: {committed}"
        );
        let after_committed = stored_records(&repo.root);
        assert_ne!(
            after_committed["md"].file_map, after_forced["md"].file_map,
            "the committed md edit must update md's stored file map"
        );
        for lang in ["sh", "yaml", "misc"] {
            assert_eq!(
                after_committed[lang], after_forced[lang],
                "the committed md-only edit must not rewrite {lang}'s stored record"
            );
        }
        let committed_db = snapshot.join("committed-incremental.lbug");
        std::fs::copy(db_of(&repo.root), &committed_db).unwrap();

        // The correctness reference: a --force full rebuild of the SAME
        // committed tree, with the per-stream records and fact sets in place.
        let committed_forced = scan(&repo.root, &["scan", ".", "--force"]);
        assert!(
            committed_forced.contains("[load] writing parquet load files"),
            "the committed forced rebuild must full-load: {committed_forced}"
        );

        // The post-commit oracle: identical code-node rows (identity, location,
        // code_type, status), identical table counts and unresolved rows,
        // identical Language roots and identical containment — with nothing
        // replayed from the other worktree's yaml set.
        let committed_code = db_code_rows(&committed_db);
        for label in ["Module", "File", "Struct"] {
            assert!(
                !committed_code[label].is_empty(),
                "the committed code-table oracle must see {label} rows: {committed_code:?}"
            );
        }
        assert_eq!(
            committed_code,
            db_code_rows(&db_of(&repo.root)),
            "the committed delta's every Module/File/Struct/Function row must equal the forced full rebuild's"
        );
        assert_eq!(
            db_table_counts(&committed_db),
            db_table_counts(&db_of(&repo.root)),
            "the committed delta's every table row count must equal the forced full rebuild's"
        );
        assert_eq!(
            db_unresolved_rows(&committed_db),
            db_unresolved_rows(&db_of(&repo.root)),
            "the committed delta's every UnresolvedTarget row must equal the forced full rebuild's"
        );
        let committed_languages = db_language_rows(&committed_db);
        assert_eq!(
            committed_languages,
            db_language_rows(&db_of(&repo.root)),
            "the committed delta's every Language root must equal the forced full rebuild's"
        );
        for lang in ["md", "yaml", "sh"] {
            assert!(
                committed_languages.contains(&vec![lang.to_string()]),
                "the {lang} root must be present after the committed delta: {committed_languages:?}"
            );
        }
        let committed_containment = db_containment_rows(&committed_db);
        assert!(
            !committed_containment.is_empty(),
            "the committed containment oracle must see edges"
        );
        assert_eq!(
            committed_containment,
            db_containment_rows(&db_of(&repo.root)),
            "the committed delta's every containment edge must equal the forced full rebuild's"
        );
        assert!(
            !committed_code["Module"]
                .iter()
                .any(|r| r[0] == "yaml.other"),
            "the other worktree's yaml module must not appear post-commit: {:?}",
            committed_code["Module"]
        );
        assert!(
            !committed_code["File"]
                .iter()
                .any(|r| r[0] == "other/extra.yaml"),
            "the other worktree's yaml file must not appear post-commit: {:?}",
            committed_code["File"]
        );

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&snapshot);
        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// The in-ingest tail: the deferred spec/plan batch appended after the
    /// scanner stream's graph is built yields exactly the graph a plain ingest
    /// of the concatenated scanner+spec+plan stream builds; the tail provider
    /// receives the universe of every REAL scanned code FQN and no planned
    /// placeholder; and the scanner stream is consumed exactly once.
    #[test]
    #[ignore = "e2e tier: real I/O (temp spool dir/fixture spec tree); run via cargo test-e2e"]
    fn tail_batch_equals_the_concatenated_stream_with_exact_universe_and_single_consumption() {
        // The scanner stream: one Go stream with a module, a file, a struct and
        // a function — the real code FQNs the tail's universe must carry.
        let scanner_records = vec![
            Record::LangSwitch {
                language: "go".to_string(),
            },
            Record::Module {
                fqn: "fixture.mod".to_string(),
            },
            srec("g1", "fixture.mod", "Store", "/abs/store.go"),
            frec("g2", "fixture.mod", "Save", "/abs/store.go"),
            file_rec("/abs/store.go", "fixture.mod", 10),
        ];
        let expected_universe: ScannedUniverse = apg::testutil::code_universe(&[
            "go.fixture.mod",
            "/abs/store.go",
            "go.fixture.mod.Store",
            "go.fixture.mod.Save",
        ]);

        // The fixture spec tree (read by `layers::ingest_tree` in the tail) and
        // the planned transient batch the tail also carries.
        let root = std::env::temp_dir().join(format!(
            "apg-ingest-tail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_fixture_spec_tree(&root);
        let planned: BTreeSet<String> =
            ["go.fixture.mod.Planned".to_string()].into_iter().collect();
        let transient_records = vec![Record::PlannedNode {
            fqn: "go.fixture.mod.Planned".to_string(),
            kind: "struct".to_string(),
            name: "Planned".to_string(),
            parent: "go.fixture.mod".to_string(),
        }];

        let opts = IngestOptions {
            blacklist: &[],
            language: "go",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };

        // (1) The tail-carrying ingest. The provider records the universe it was
        // handed and the exact record batch it returned, so the concatenated
        // arm below replays the SAME spec/plan records.
        let seen: std::rc::Rc<std::cell::RefCell<Option<ScannedUniverse>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let batch_seen: std::rc::Rc<std::cell::RefCell<Option<Vec<Record>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let tail: TailProvider<'_> = {
            let seen = seen.clone();
            let batch_seen = batch_seen.clone();
            let root = root.clone();
            let planned = planned.clone();
            Box::new(move |emitted: &ScannedUniverse| {
                *seen.borrow_mut() = Some(emitted.clone());
                let layers = apg::layers::ingest_tree(&root, emitted, &planned)?;
                let batch: Vec<Record> = layers.into_iter().chain(transient_records).collect();
                *batch_seen.borrow_mut() = Some(batch.clone());
                Ok(batch)
            })
        };

        let yields = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let claimed = std::rc::Rc::new(std::cell::Cell::new(false));
        let counting = CountingRecords {
            records: scanner_records.clone(),
            yields: yields.clone(),
            claimed: claimed.clone(),
        };
        let (tail_graph, _) = ingest_with_tail(counting, &opts, None, None, Some(tail))
            .expect("the tail ingest must succeed");

        // (3) Consumed exactly once: every record yielded exactly once and the
        // one-shot stream was claimed exactly once.
        assert!(claimed.get(), "the scanner stream must be claimed once");
        assert_eq!(
            yields.get(),
            scanner_records.len(),
            "the scanner stream must be consumed exactly once"
        );

        // (2) Universe exact: every real code FQN, set-equal, and no planned
        // placeholder (nor the Language root, which is scaffolding).
        let universe = seen.borrow().clone().expect("the tail provider ran");
        assert_eq!(
            universe, expected_universe,
            "the tail universe must be exactly the scanned Module/File/Struct/Function FQNs"
        );
        assert!(
            !universe.contains("go.fixture.mod.Planned"),
            "a planned placeholder is never part of the scanned universe"
        );
        assert!(
            !universe.contains("go"),
            "the Language root is scaffolding, not scanned code"
        );

        // The tail batch really landed: the authored nodes, the spine edges and
        // the implemented-by claim are in the tail-built graph.
        assert!(
            tail_graph
                .nodes
                .contains_key("requirements.requirement.place-order")
        );
        assert!(tail_graph.nodes.contains_key("domain.service.checkout"));
        assert!(tail_graph.nodes.contains_key("solution.component.payments"));
        assert!(tail_graph.driven_by.contains(&(
            "domain.service.checkout".to_string(),
            "requirements.requirement.place-order".to_string()
        )));
        assert!(tail_graph.realises.contains(&(
            "solution.component.payments".to_string(),
            "domain.service.checkout".to_string()
        )));
        assert!(tail_graph.spec_implemented_by.contains(&(
            "solution.component.payments".to_string(),
            "go.fixture.mod.Store".to_string()
        )));
        assert_eq!(
            tail_graph.nodes["go.fixture.mod.Planned"].status.as_deref(),
            Some("planned"),
            "the planned placeholder rides the tail as before"
        );

        // (1) The concatenated arm: the identical scanner stream followed by the
        // identical spec/plan batch, in one ingest with no tail.
        let batch = batch_seen.borrow().clone().expect("the tail provider ran");
        let mut flat_records = scanner_records;
        flat_records.extend(batch);
        let (flat_graph, _) = ingest(flat_records, &opts, None);

        let tail_snapshot = code_snapshot(&tail_graph);
        let flat_snapshot = code_snapshot(&flat_graph);
        assert!(
            tail_snapshot.matches(&flat_snapshot),
            "the tail graph must equal the concatenated-stream graph: {}",
            tail_snapshot
                .first_difference(&flat_snapshot)
                .unwrap_or_else(|| "<no difference>".to_string())
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
